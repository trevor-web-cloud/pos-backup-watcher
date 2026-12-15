use super::*;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
type H = *mut c_void;
#[repr(C)]
struct Blob {
    n: u32,
    p: *mut u8,
}
#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        i: *const Blob,
        d: *const u16,
        e: *const Blob,
        r: H,
        p: H,
        f: u32,
        o: *mut Blob,
    ) -> i32;
    fn CryptUnprotectData(
        i: *const Blob,
        d: *mut *mut u16,
        e: *const Blob,
        r: H,
        p: H,
        f: u32,
        o: *mut Blob,
    ) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(p: H) -> H;
    fn GetDriveTypeW(path: *const u16) -> u32;
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
}
fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub(super) fn check_local_drive(path: &Path) -> Result<()> {
    let text = path.to_str().ok_or_else(|| bad("本機目的路徑無效"))?;
    let root = text.get(..3).ok_or_else(|| bad("本機目的路徑不完整"))?;
    match unsafe { GetDriveTypeW(wz(root).as_ptr()) } {
        2 | 3 | 6 => Ok(()),
        4 => Err(bad("此磁碟代號是映射網路磁碟；請改填 UNC")),
        _ => Err(bad("本機磁碟目前不可用或不可寫；待傳 ZIP 保留")),
    }
}
pub(super) fn move_new(src: &Path, dst: &Path) -> io::Result<()> {
    let a = src.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let b = dst.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 8) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
pub(super) fn wipe<T: Copy + Default>(buf: &mut [T]) {
    for b in buf {
        unsafe {
            std::ptr::write_volatile(b, T::default());
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}
fn crypt(input: &mut [u8], protect: bool) -> Result<Vec<u8>> {
    let i = Blob {
        n: input.len().try_into()?,
        p: input.as_mut_ptr(),
    };
    let mut o = Blob {
        n: 0,
        p: null_mut(),
    };
    let ok = unsafe {
        if protect {
            CryptProtectData(&i, null(), null(), null_mut(), null_mut(), 1, &mut o)
        } else {
            CryptUnprotectData(&i, null_mut(), null(), null_mut(), null_mut(), 1, &mut o)
        }
    };
    if ok == 0 {
        return Err(bad("無法使用目前 Windows 帳號加密或解密 SQL 連線設定"));
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(o.p, o.n as usize) };
    let ans = slice.to_vec();
    wipe(slice);
    unsafe {
        LocalFree(o.p.cast());
    }
    Ok(ans)
}
pub fn save_secret(dir: &Path, secret: &mut [u16]) -> Result<()> {
    if secret.is_empty() || secret.len() > 4096 || secret.contains(&0) {
        wipe(secret);
        return Err(bad("ODBC 連線設定長度無效"));
    }
    let mut bytes = secret
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect::<Vec<_>>();
    wipe(secret);
    let encrypted = crypt(&mut bytes, true);
    wipe(&mut bytes);
    let encrypted = encrypted?;
    let dest = dir.join("WinCC-Backup.dpapi");
    let tmp = dir.join(format!(".credential-{}.tmp", unique()));
    let mut f = new_file(&tmp)?;
    let res = (|| {
        f.write_all(&encrypted)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(tmp);
    }
    res
}
pub(super) fn load_secret(dir: &Path) -> Result<Vec<u16>> {
    let path = dir.join("WinCC-Backup.dpapi");
    let mut blob = fs::read(path).map_err(|_| bad("請先在 WinCC 分頁用排程帳號儲存 ODBC 連線"))?;
    let mut out = crypt(&mut blob, false)?;
    let n = out.len();
    let data = if n % 2 == 0 && n > 0 && n <= 8192 {
        Some(
            out.chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect(),
        )
    } else {
        None
    };
    wipe(&mut out);
    data.ok_or_else(|| bad("ODBC 加密設定內容無效"))
}

#[link(name = "odbc32")]
extern "system" {
    fn SQLAllocHandle(typ: i16, parent: H, out: *mut H) -> i16;
    fn SQLFreeHandle(typ: i16, h: H) -> i16;
    fn SQLSetEnvAttr(env: H, attr: i32, val: H, len: i32) -> i16;
    fn SQLSetConnectAttrW(h: H, attr: i32, val: H, len: i32) -> i16;
    fn SQLSetStmtAttrW(h: H, attr: i32, val: H, len: i32) -> i16;
    fn SQLDriverConnectW(
        h: H,
        window: H,
        input: *const u16,
        n: i16,
        out: *mut u16,
        c: i16,
        len: *mut i16,
        how: u16,
    ) -> i16;
    fn SQLDisconnect(h: H) -> i16;
    fn SQLExecDirectW(h: H, sql: *const u16, n: i32) -> i16;
    fn SQLNumResultCols(h: H, n: *mut i16) -> i16;
    fn SQLDescribeColW(
        h: H,
        c: u16,
        name: *mut u16,
        cap: i16,
        used: *mut i16,
        typ: *mut i16,
        size: *mut usize,
        scale: *mut i16,
        nullable: *mut i16,
    ) -> i16;
    fn SQLFetch(h: H) -> i16;
    fn SQLGetData(h: H, c: u16, typ: i16, buffer: H, cap: isize, n: *mut isize) -> i16;
    fn SQLGetDiagRecW(
        t: i16,
        h: H,
        n: i16,
        state: *mut u16,
        native: *mut i32,
        msg: *mut u16,
        cap: i16,
        len: *mut i16,
    ) -> i16;
    fn SQLMoreResults(h: H) -> i16;
}
struct Handle(H, i16);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            if self.1 == 2 {
                SQLDisconnect(self.0);
            }
            SQLFreeHandle(self.1, self.0);
        }
    }
}
fn diag(t: i16, h: H) -> (String, i32) {
    let (mut state, mut code, mut msg, mut len) = ([0u16; 6], 0, [0u16; 512], 0);
    let rc = unsafe {
        SQLGetDiagRecW(
            t,
            h,
            1,
            state.as_mut_ptr(),
            &mut code,
            msg.as_mut_ptr(),
            512,
            &mut len,
        )
    };
    let s = String::from_utf16_lossy(&state[..5]);
    if rc >= 0 && s.bytes().all(|c| c.is_ascii_alphanumeric()) {
        (s, code)
    } else {
        ("unknown".into(), 0)
    }
}
fn ck(rc: i16, t: i16, h: H, stage: &str) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        let (state, native) = diag(t, h);
        Err(bad(&format!(
            "ODBC {stage}: {state}, native={native} (rc={rc})"
        )))
    }
}
fn alloc(t: i16, parent: H) -> Result<Handle> {
    let mut h = null_mut();
    let rc = unsafe { SQLAllocHandle(t, parent, &mut h) };
    if rc >= 0 && !h.is_null() {
        Ok(Handle(h, t))
    } else {
        Err(bad(&format!("ODBC allocate handle {t} ({rc})")))
    }
}
fn statement(dbc: H, sql: &str) -> Result<Handle> {
    let h = alloc(3, dbc)?;
    unsafe {
        ck(
            SQLSetStmtAttrW(h.0, 0, 120usize as H, 0),
            3,
            h.0,
            "query timeout",
        )?;
        let rc = SQLExecDirectW(h.0, wz(sql).as_ptr(), -3);
        if rc != 100 {
            ck(rc, 3, h.0, "execute")?;
        }
    }
    Ok(h)
}
fn fetch(h: H) -> Result<bool> {
    let rc = unsafe { SQLFetch(h) };
    if rc == 100 {
        Ok(false)
    } else {
        ck(rc, 3, h, "fetch")?;
        Ok(true)
    }
}
fn col(h: H, i: u16, binary: bool) -> Result<Option<String>> {
    let mut wide = Vec::new();
    let mut bin = Vec::new();
    loop {
        let mut buf = [0u16; 4097];
        let mut indicated = 0;
        let cap = if binary { 8192 } else { 8194 };
        let typ = if binary { -2 } else { -8 };
        let rc = unsafe { SQLGetData(h, i, typ, buf.as_mut_ptr().cast(), cap, &mut indicated) };
        let more = rc == 1 && diag(3, h).0 == "01004";
        if !more {
            ck(rc, 3, h, "column read")?;
        }
        if indicated == -1 && !more && wide.is_empty() && bin.is_empty() {
            return Ok(None);
        }
        if indicated < 0 && !(more && indicated == -4) {
            return Err(bad("ODBC invalid or unknown final column length"));
        }
        let amount = if more {
            if !binary {
                return Err(bad("ODBC metadata field truncated; no backup published"));
            }
            8192
        } else {
            indicated as usize
        };
        if amount > 8192 || (!binary && amount % 2 != 0) {
            return Err(bad("ODBC invalid column length"));
        }
        if binary {
            let b = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), amount) };
            bin.extend_from_slice(b);
        } else {
            wide.extend_from_slice(&buf[..amount / 2]);
        }
        // Reject oversized values rather than running out of memory on 32-bit Windows.
        if bin.len() > 16 * 1024 * 1024 || wide.len() > 8 * 1024 * 1024 {
            return Err(bad(
                "ODBC column exceeds Win7 x86 safety limit; backup not published",
            ));
        }
        if !more {
            break;
        }
    }
    if binary {
        Ok(Some(hex(&bin)))
    } else {
        Ok(Some(String::from_utf16(&wide)?))
    }
}
fn scalar(dbc: H, sql: &str) -> Result<String> {
    let h = statement(dbc, sql)?;
    if !fetch(h.0)? {
        return Err(bad("ODBC scalar returned no row"));
    }
    let v = col(h.0, 1, false)?.ok_or_else(|| bad("ODBC scalar returned NULL"))?;
    if fetch(h.0)? {
        return Err(bad("ODBC scalar returned more than one row"));
    }
    ck_end(h.0)?;
    Ok(v)
}
fn ck_end(h: H) -> Result<()> {
    let rc = unsafe { SQLMoreResults(h) };
    if rc == 100 {
        Ok(())
    } else {
        Err(bad(&format!(
            "ODBC unexpected additional result or failure: {} ({rc})",
            diag(3, h).0
        )))
    }
}
fn quote_tsv(s: Option<String>) -> String {
    match s {
        None => r"\N".to_string(),
        Some(s) => escape(&s),
    }
}
fn save_table(dbc: H, q: &ArchiveQuery, root: &Path) -> Result<(u64, Vec<(String, i16)>)> {
    let label = q.label;
    let count = || -> Result<u64> { Ok(scalar(dbc, &q.count)?.parse()?) };
    let expected = count()?;
    let h = statement(dbc, &q.rows)?;
    let cols = unsafe {
        let mut n = 0;
        ck(SQLNumResultCols(h.0, &mut n), 3, h.0, "columns")?;
        n
    };
    if !(1..=512).contains(&cols) {
        return Err(bad("Unexpected number of columns"));
    }
    let mut schema = Vec::new();
    for i in 1..=cols as u16 {
        let (mut name, mut used, mut typ, mut size, mut scale, mut nullable) =
            ([0u16; 512], 0, 0, 0, 0, 0);
        unsafe {
            ck(
                SQLDescribeColW(
                    h.0,
                    i,
                    name.as_mut_ptr(),
                    512,
                    &mut used,
                    &mut typ,
                    &mut size,
                    &mut scale,
                    &mut nullable,
                ),
                3,
                h.0,
                "describe column",
            )?;
        }
        if !(1..512).contains(&used) {
            return Err(bad("Invalid column name"));
        }
        schema.push((String::from_utf16(&name[..used as usize])?, typ));
    }
    if label == "TagCompressed"
        && (schema.iter().map(|x| x.0.as_str()).collect::<Vec<_>>()
            != ["ValueID", "Timebegin", "Timeend", "BinValues"]
            || !matches!(schema[3].1, -4..=-2))
    {
        return Err(bad("TagCompressed schema mismatch"));
    }
    let mut f = BufWriter::new(new_file(&root.join(format!("{label}.tsv")))?);
    writeln!(
        f,
        "{}",
        schema
            .iter()
            .map(|(n, _)| escape(n))
            .collect::<Vec<_>>()
            .join("\t")
    )?;
    let mut rows = 0u64;
    while fetch(h.0)? {
        for (index, (_, typ)) in schema.iter().enumerate() {
            if index != 0 {
                f.write_all(b"\t")?;
            }
            let value = col(h.0, index as u16 + 1, matches!(*typ, -4..=-2))?;
            if label == "TagCompressed" && value.as_deref().map_or(true, str::is_empty) {
                return Err(bad(
                    "TagCompressed contains NULL/empty key or payload; backup blocked",
                ));
            }
            f.write_all(quote_tsv(value).as_bytes())?;
        }
        f.write_all(b"\n")?;
        rows += 1;
    }
    ck_end(h.0)?;
    drop(h);
    if rows == 0 || rows != expected || rows != count()? {
        return Err(bad(&format!(
            "{label}: empty or row count changed; backup not published"
        )));
    }
    f.flush()?;
    f.get_ref().sync_all()?;
    Ok((rows, schema))
}

struct Connection {
    dbc: Handle,
    _env: Handle,
}
fn connect(secret: &[u16]) -> Result<Connection> {
    let env = alloc(1, null_mut())?;
    unsafe {
        ck(SQLSetEnvAttr(env.0, 200, 3usize as H, 0), 1, env.0, "ODBC3")?;
    }
    let dbc = alloc(2, env.0)?;
    unsafe {
        ck(
            SQLSetConnectAttrW(dbc.0, 103, 12usize as H, 0),
            2,
            dbc.0,
            "login timeout",
        )?;
        ck(
            SQLSetConnectAttrW(dbc.0, 101, 1usize as H, 0),
            2,
            dbc.0,
            "read-only intent",
        )?;
        let rc = SQLDriverConnectW(
            dbc.0,
            null_mut(),
            secret.as_ptr(),
            secret.len().try_into()?,
            null_mut(),
            0,
            null_mut(),
            0,
        );
        if rc != 1 {
            ck(rc, 2, dbc.0, "connect")?;
        }
    }
    Ok(Connection { dbc, _env: env })
}
pub fn list_databases(dir: &Path, mut typed: Vec<u16>, prefix:&str) -> Result<Vec<String>> {
    if typed.is_empty() {
        typed = load_secret(dir)?;
    }
    if typed.len() > 4096 || typed.contains(&0) {
        wipe(&mut typed);
        return Err(bad("ODBC 連線字串長度或內容無效"));
    }
    let conn = connect(&typed);
    wipe(&mut typed);
    let conn = conn?;
    catalogs(&conn,false,true,prefix)
}
fn catalogs(conn:&Connection,readonly:bool,exclude_standby:bool,prefix:&str)->Result<Vec<String>>{
    let prefix=normalize_db_prefix(prefix)?;
    let h=statement(conn.dbc.0,&catalog_query(&prefix,readonly,exclude_standby)?)?;
    let mut names = Vec::new();
    while fetch(h.0)? {
        if names.len() >= 512 {
            return Err(bad("封存候選超過 512 筆；請手動填入經確認的完整名稱"));
        }
        if let Some(name) = col(h.0, 1, false)? {
            names.push(name);
        }
    }
    ck_end(h.0)?;
    Ok(select_visible_candidates(names,&prefix))
}
pub(super) fn list_automatic(
    secret: &[u16],
    history: bool,
    prefix:&str,
) -> Result<(Vec<String>, Option<String>)> {
    let conn = connect(secret)?;
    let names = catalogs(&conn, !history, true,prefix)?;
    let cutoff = if history && !names.is_empty() {
        let t = scalar(
            conn.dbc.0,
            "SELECT CONVERT(varchar(23),DATEADD(minute,-15,GETUTCDATE()),121)",
        )?;
        if !validated_utc_millis(&t) {
            return Err(bad("無法驗證 SQL 伺服器 UTC 截止時間"));
        }
        Some(t)
    } else {
        None
    };
    Ok((names, cutoff))
}
fn catalog_identity(dbc: H, db: &str, legacy_readonly: bool) -> Result<String> {
    let legacy = if legacy_readonly {
        " AND is_read_only=1"
    } else {
        ""
    };
    let v=scalar(dbc,&format!("SELECT COALESCE((SELECT CONVERT(varchar(10),database_id)+':'+CONVERT(varchar(23),create_date,121) FROM sys.databases WHERE name=N'{db}' AND state=0 AND is_in_standby=0 AND HAS_DBACCESS(name)=1{legacy}),'')"))?;
    if v.is_empty() {
        return Err(bad("自動模式：封存庫已不符合存取條件；未發佈 ZIP"));
    }
    Ok(v)
}
pub(super) fn archive_probe(db:&str,secret:&[u16],automatic:bool,cutoff:Option<&str>)->Result<(String,String)>{
    use sha2::{Digest,Sha256};
    let queries=probe_queries(db,cutoff)?;
    let conn=connect(secret)?;
    let dbc=conn.dbc.0;
    let server=scalar(dbc,"SELECT CONVERT(nvarchar(128),SERVERPROPERTY('ServerName'))")?;
    if server.is_empty(){return Err(bad("無法核對 SQL 伺服器識別"));}
    let identity=if automatic{catalog_identity(dbc,db,cutoff.is_none())?}else{
        scalar(dbc,&format!("SELECT COALESCE((SELECT CONVERT(varchar(10),database_id)+':'+CONVERT(varchar(23),create_date,121) FROM sys.databases WHERE name=N'{db}' AND state=0 AND HAS_DBACCESS(name)=1),'')"))?
    };
    if identity.is_empty(){return Err(bad("指定封存庫不存在或目前帳號無法存取。"));}
    drop(statement(dbc,"SET DEADLOCK_PRIORITY LOW; SET LOCK_TIMEOUT 5000; SET TRANSACTION ISOLATION LEVEL READ COMMITTED;")?);
    let mut source=Sha256::new();
    source.update(identity.as_bytes());
    for query in queries {
        source.update([0]);
        source.update(scalar(dbc,&query)?.as_bytes());
    }
    Ok((server,hex(&source.finalize())))
}

pub(super) fn export(
    db: &str,
    secret: &[u16],
    root: &Path,
    automatic: bool,
    cutoff: Option<&str>,
) -> Result<bool> {
    let queries = archive_queries(db, cutoff)?;
    let conn = connect(secret)?;
    let dbc = &conn.dbc;
    // DB_ID / HAS_DBACCESS distinguish a hidden or absent historical segment
    // from an existing catalog that this login cannot open.
    let check=format!("SELECT CASE WHEN DB_ID(N'{db}') IS NULL THEN 'not-visible' WHEN HAS_DBACCESS(N'{db}') = 1 THEN 'ok' ELSE 'unavailable' END");
    match scalar(dbc.0, &check)?.as_str() {
        "ok" => (),
        "not-visible" => {
            return Err(bad(
                "指定封存庫不存在，或目前 SQL 帳號看不到。請核對已結段的完整名稱及唯讀權限。",
            ))
        }
        _ => {
            return Err(bad(
                "指定封存庫目前不可讀。請核對資料庫是否在線及帳號 SELECT 權限。",
            ))
        }
    }
    drop(statement(dbc.0,"SET DEADLOCK_PRIORITY LOW; SET LOCK_TIMEOUT 5000; SET TRANSACTION ISOLATION LEVEL READ COMMITTED;")?);
    let identity = if automatic {
        Some(catalog_identity(dbc.0, db, cutoff.is_none())?)
    } else {
        None
    };
    if cutoff.is_some() {
        let exists_query =
            queries[2]
                .count
                .replacen("SELECT COUNT_BIG(*)", "SELECT TOP (1) 'yes'", 1);
        let h = statement(dbc.0, &exists_query)?;
        let found = fetch(h.0)?;
        drop(h);
        if !found {
            return Ok(false);
        }
    }
    let mut m = BufWriter::new(new_file(&root.join("MANIFEST.txt"))?);
    let consistency = if cutoff.is_some() {
        "historical cutoff and before/after row counts; not SQL snapshot"
    } else {
        "closed archive required; nonempty and before/after row counts; not SQL snapshot"
    };
    writeln!(m,"Format=WinCC-TagLogging-Logical-Export/1\nDatabase={db}\nArchiveTime=UTC (WinCC source convention; no conversion)\nEncoding=UTF-8 escaped TSV; NULL=\\N; Binary=lowercase hex; ODBC schema types below\nConsistency={consistency}")?;
    if cutoff.is_some() {
        writeln!(m, "TagCompressed.Window=SQL server UTC minus 15 minutes, inclusive; actual cutoff in run log")?;
    }
    for q in &queries {
        let label = q.label;
        let (n, schema) = save_table(dbc.0, q, root).map_err(|e| bad(&format!("{label}: {e}")))?;
        writeln!(
            m,
            "{label}.Rows={n}\n{label}.SHA256={}",
            crate::sha256_file(&root.join(format!("{label}.tsv")))?
        )?;
        for (name, typ) in schema {
            writeln!(m, "{label}.Column={}\t{typ}", escape(&name))?;
        }
    }
    if let Some(before) = identity {
        if catalog_identity(dbc.0, db, cutoff.is_none())? != before {
            return Err(bad("自動模式：匯出時封存識別有變動；未發佈 ZIP"));
        }
    }
    m.flush()?;
    m.get_ref().sync_all()?;
    Ok(true)
}
