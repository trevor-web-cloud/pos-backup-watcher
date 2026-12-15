use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;

pub const DB_PREFIX: &str = "PROJECT1_EXVIS_TLG_F_";
pub const DEFAULT_SMB: &str = r"\\NAS\Share\WinCC\TagLogging-Fast";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn bad(msg: &str) -> Box<dyn std::error::Error> {
    io::Error::new(io::ErrorKind::InvalidData, msg).into()
}
fn unique() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}
// Prefix is a literal ASCII, segment-aligned filter, not a SQL pattern.
pub fn normalize_db_prefix(text:&str)->Result<String>{
    let t=text.trim();
    if t.is_empty(){return Ok(DB_PREFIX.to_owned());}
    let t=t.strip_suffix('_').unwrap_or(t);
    if t.is_empty() || t.len()>79 ||
       !t.split('_').all(|seg|!seg.is_empty()&&seg.bytes().all(|b|b.is_ascii_alphanumeric())){
        return Err(bad("自動選庫前綴只接受英數字與單底線，例如 PROJECT1_EXVIS_TLG_F_"));
    }
    Ok(format!("{}_",t.to_ascii_uppercase()))
}
fn archive_suffix(db:&str)->Option<&str>{
    if db.len()>105 || !db.bytes().all(|b| b.is_ascii_alphanumeric()||b==b'_'){return None;}
    let (prefix,s)=db.split_at_checked(db.len().checked_sub(25)?)?;
    let base=prefix.to_ascii_uppercase();
    let stem=base.strip_suffix("_TLG_F_")?;
    let p=s.as_bytes();
    (!stem.is_empty()&&stem.split('_').all(|seg|!seg.is_empty())&&p[12]==b'_'&&
     p.iter().enumerate().all(|(i,b)|i==12||b.is_ascii_digit())&&p[..12]<p[13..]).then_some(s)
}
fn valid_db(db:&str)->bool{archive_suffix(db).is_some()}
fn matches_db_prefix(db:&str,prefix:&str)->bool{
    valid_db(db)&&db.get(..prefix.len()).is_some_and(|s|s.eq_ignore_ascii_case(prefix))
}
fn select_visible_candidates(names:impl IntoIterator<Item=String>,prefix:&str)->Vec<String>{
    let mut valid=names.into_iter().filter(|name|matches_db_prefix(name,prefix)).collect::<Vec<_>>();
    let key=|name:&str| archive_suffix(name).map(|t|&t[13..]).unwrap_or_default().to_owned();
    valid.sort_unstable_by(|a,b|key(b).cmp(&key(a)).then_with(||b.cmp(a)));
    valid.dedup();
    valid
}
fn catalog_query(prefix:&str,readonly:bool,exclude_standby:bool)->Result<String>{
    let prefix=normalize_db_prefix(prefix)?;
    let filter=if readonly {" AND is_read_only = 1 AND is_in_standby = 0"}
        else if exclude_standby {" AND is_in_standby = 0"}else{""};
    Ok(format!("SELECT CONVERT(nvarchar(128),name) FROM sys.databases WHERE LEFT(UPPER(name),{}) = N'{}' AND state = 0 AND HAS_DBACCESS(name) = 1{filter} ORDER BY name DESC",prefix.len(),prefix))
}
struct ArchiveQuery {
    label: &'static str,
    count: String,
    rows: String,
}
fn validated_utc_millis(s: &str) -> bool {
    s.len() == 23
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b' ',
            13 | 16 => b == b':',
            19 => b == b'.',
            _ => b.is_ascii_digit(),
        })
}
fn archive_queries(db: &str, cutoff: Option<&str>) -> Result<[ArchiveQuery; 3]> {
    if !valid_db(db) {
        return Err(bad("Invalid database"));
    }
    if cutoff.is_some_and(|t| !validated_utc_millis(t)) {
        return Err(bad("Invalid server UTC cutoff"));
    }
    Ok(["Archive","ArchiveInfo","TagCompressed"].map(|label|{
        let source=format!("[{db}].[dbo].[{label}]");
        let where_part=match (label,cutoff) {
            ("TagCompressed",Some(s))=>format!(" WHERE [Timeend] <= CONVERT(datetime,N'{s}',121)"),
            _=>String::new()
        };
        let count=format!("SELECT COUNT_BIG(*) FROM {source}{where_part}");
        let rows=if label=="TagCompressed" {
            format!("SELECT ValueID,CONVERT(varchar(23),Timebegin,121) AS Timebegin,CONVERT(varchar(23),Timeend,121) AS Timeend,BinValues FROM {source}{where_part} ORDER BY ValueID,Timebegin,Timeend")
        }else{format!("SELECT * FROM {source}")};
        ArchiveQuery{label,count,rows}
    }))
}
#[derive(Debug,PartialEq,Eq)]
struct Checkpoint {
    at: i64,
    mark: String,
    name: String,
    size: u64,
}
impl Checkpoint {
    fn parse(text:&str,db:&str)->Option<Self>{
        let mut fields=text.trim_end().split('\t');
        let at=fields.next()?.parse::<i64>().ok()?;
        let mark=fields.next()?.to_owned();
        let name=fields.next()?.to_owned();
        let size=fields.next()?.parse::<u64>().ok()?;
        if fields.next().is_some() || queued_parts(&name)?.0!=db || size==0 || at<=0 || !lower_sha(&mark) {return None;}
        Some(Self{at,mark,name,size})
    }
    fn recent_and_unchanged(&self,mark:&str,now:i64)->bool {
        self.mark==mark && now.checked_sub(self.at).is_some_and(|age|(0..86400).contains(&age))
    }
}
fn lower_sha(s:&str)->bool {s.len()==64 && s.bytes().all(|c| c.is_ascii_hexdigit()&&!c.is_ascii_uppercase())}
fn probe_queries(db:&str,cutoff:Option<&str>)->Result<[String;3]>{
    Ok(archive_queries(db,cutoff)?.map(|q|if q.label=="TagCompressed"{
        q.count.replacen("SELECT COUNT_BIG(*)","SELECT CONVERT(varchar(20),COUNT_BIG(*))+':'+COALESCE(CONVERT(varchar(23),MAX([Timeend]),121),'empty')",1)
    }else{q.count}))
}
#[derive(Clone,Debug)]
struct Receipt { at:i64, name:String, size:u64 }
impl Receipt {
    fn parse(text:&str,db:&str)->Option<Self>{
        let mut fields=text.trim_end().split('\t');
        let at=fields.next()?.parse::<i64>().ok()?;
        let name=fields.next()?.to_owned();
        let size=fields.next()?.parse::<u64>().ok()?;
        if fields.next().is_some() || queued_parts(&name)?.0!=db || size==0 || at<=0 {return None;}
        Some(Self{at,name,size})
    }
}
fn managed_deletions(rows:&[Receipt],current:(i64,u32))->Vec<String>{
    let mut rows:Vec<_>=rows.iter().filter_map(|r|chrono::DateTime::from_timestamp(r.at,0).map(|t|(t.with_timezone(&chrono::Local),r))).collect();
    rows.sort_by(|a,b|b.0.cmp(&a.0).then_with(||a.1.name.cmp(&b.1.name)));
    let current=crate::month_index(current.0,current.1);
    let oldest=current-crate::DEFAULT_KEEP_MONTHLY_MONTHS as i64+1;
    let mut months=std::collections::BTreeSet::new();
    rows.into_iter().enumerate().filter_map(|(i,(t,r))|{
        use chrono::Datelike;
        let month=crate::month_index(i64::from(t.year()),t.month());
        let month_keep=(oldest..=current).contains(&month)&&months.insert(month);
        (i>=crate::KEEP_LATEST&&!month_keep).then(||r.name.clone())
    }).collect()
}
#[cfg(windows)]
fn checked_file(path:&Path,expected:u64)->bool{
    // Do not treat a substituted link as one of the retained backups.
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|m|m.is_file()&&m.file_attributes()&0x400==0&&m.len()==expected)
}
#[cfg(windows)]
fn write_local_record(path:&Path,text:&str)->Result<()>{
    let dir=path.parent().ok_or_else(||bad("Invalid local state path"))?;
    fs::create_dir_all(dir)?;
    let tmp=dir.join(format!(".record-{}.tmp",unique()));
    let result=(||{
        let mut out=new_file(&tmp)?;
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
        drop(out);
        fs::rename(&tmp,path)?;
        Ok(())
    })();
    if result.is_err(){let _=fs::remove_file(&tmp);}
    result
}
#[cfg(windows)]
fn path_scope(destination:&Path)->String{
    use sha2::{Digest,Sha256};
    // Use the declared target so a NAS outage never prevents local spooling.
    let path=destination.to_string_lossy().replace('\\',"/").trim_end_matches('/').to_lowercase();
    hex(&Sha256::digest(path.as_bytes()))
}
#[cfg(windows)]
fn scope_for(dir:&Path,dest_key:&str,server:&str,db:&str)->PathBuf{
    use sha2::{Digest,Sha256};
    let key=hex(&Sha256::digest(format!("{dest_key}\n{server}\n{db}").as_bytes()));
    dir.join("WinCC-Managed").join(key)
}
#[cfg(windows)]
fn cleanup_managed(scope:&Path,dest:&Path,db:&str,log:&mut impl FnMut(&str))->Result<()>{
    use chrono::Datelike;
    let now=chrono::Local::now();
    let mut receipts=Vec::new();
    let mut files=std::collections::BTreeMap::new();
    // Only dated receipts created by this version, never a NAS directory scan.
    for item in fs::read_dir(scope)? {
        let item=item?;
        let file_name=item.file_name();
        let Some(key)=file_name.to_str().and_then(|s|s.strip_suffix(".receipt"))else{continue};
        if !lower_sha(key)||!item.file_type()?.is_file()||item.metadata()?.len()>512 { continue; }
        let Some(r)=Receipt::parse(&fs::read_to_string(item.path())?,db)else{continue};
        if queued_parts(&r.name).map(|q|q.1)!=Some(key) || !checked_file(&dest.join(&r.name),r.size){
            continue;
        }
        files.insert(r.name.clone(),(item.path(),r.size));
        receipts.push(r);
    }
    for name in managed_deletions(&receipts,(i64::from(now.year()),now.month())){
        let Some((record,size))=files.get(&name)else{continue};
        let victim=dest.join(&name);
        let Some((_,hash))=queued_parts(&name)else{continue};
        if !checked_file(&victim,*size)||sha256(&victim).ok().as_deref()!=Some(hash){
            log(&format!("{db}：保留政策未刪除 {name}，檔案核對失敗"));
            continue;
        }
        fs::remove_file(&victim)?;
        fs::remove_file(record)?;
        log(&format!("{db}：依保留政策移除舊版 {name}"));
    }
    Ok(())
}
#[cfg(windows)]
fn register_managed(scope:&Path,dest:&Path,db:&str,name:&str,size:u64,log:&mut impl FnMut(&str))->Result<()>{
    let (_,hash)=queued_parts(name).filter(|p|p.0==db).ok_or_else(||bad("Invalid receipt name"))?;
    let path=scope.join(format!("{hash}.receipt"));
    if !path.exists(){
        write_local_record(&path,&format!("{}\t{name}\t{size}\n",chrono::Utc::now().timestamp()))?;
    }
    cleanup_managed(scope,dest,db,log)
}

#[derive(Debug, PartialEq, Eq)]
enum DestinationKind {
    Local,
    Unc,
}
fn destination_kind(path: &str) -> Option<DestinationKind> {
    if path.encode_utf16().count() > 140 {
        return None;
    }
    let (kind, relative, min) = if let Some(rest) = path.strip_prefix(r"\\") {
        (DestinationKind::Unc, rest, 3)
    } else {
        let p = path.as_bytes();
        if p.len() < 4 || !p[0].is_ascii_alphabetic() || &p[1..3] != b":\\" {
            return None;
        }
        (DestinationKind::Local, &path[3..], 1)
    };
    let parts = relative.split('\\').collect::<Vec<_>>();
    if parts.len() < min
        || parts.iter().any(|p| {
            p.is_empty()
                || p.ends_with('.')
                || p.ends_with(' ')
                || p.chars()
                    .any(|c| c.is_control() || r#"<>:"/|?*"#.contains(c))
        })
    {
        return None;
    }
    Some(kind)
}
fn target_label(path: &Path) -> &'static str {
    if path.as_os_str().to_string_lossy().starts_with(r"\\") {
        "SMB"
    } else {
        "本機"
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Config {
    pub databases: Vec<String>,
    pub destination: PathBuf,
    pub automatic: bool,
    pub auto_history: bool,
    pub auto_prefix:String,
}
impl Config {
    #[cfg(test)]
    pub fn parse(dbs: &str, smb: &str, automatic: bool) -> Result<Self> {
        Self::parse_with_prefix(dbs,smb,automatic,DB_PREFIX)
    }
    pub fn parse_with_prefix(dbs:&str,smb:&str,automatic:bool,prefix:&str)->Result<Self>{
        let auto_prefix=normalize_db_prefix(prefix)?;
        let mut databases = dbs
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if (!automatic && databases.is_empty())
            || databases.len() > 16
            || !databases.iter().all(|db| valid_db(db))
        {
            return Err(bad(
                "請填寫 1–16 個經確認已結段的 TagLogging Fast 資料庫完整名稱",
            ));
        }
        databases.sort();
        databases.dedup();
        let destination = smb.trim().trim_end_matches('\\');
        destination_kind(destination).ok_or_else(||bad("請指定現有的本機絕對資料夾（例 D:\\WinCC-備份），或 SMB UNC 資料夾（例 \\\\主機\\共享\\資料夾）"))?;
        Ok(Self {
            databases,
            destination: destination.into(),
            automatic,
            auto_history: automatic,
            auto_prefix,
        })
    }
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("WinCC-Backup.settings");
        let txt = fs::read_to_string(&path).map_err(|e| {
            bad(&format!(
                "無法讀取本機設定：{}；{e}。請先儲存設定",
                path.display()
            ))
        })?;
        let mut lines = txt.lines();
        let db = lines.next().ok_or_else(|| bad("WinCC 設定不完整"))?;
        let dest = lines.next().ok_or_else(|| bad("WinCC 設定不完整"))?;
        let (auto, history) = match lines.next() {
            None | Some("manual") => (false, false),
            Some("auto-readonly") => (true, false),
            Some("auto-readable-history") => (true, true),
            _ => return Err(bad("WinCC 選庫模式無效；未啟動備份")),
        };
        let prefix=match lines.next(){
            Some(line)=>line.strip_prefix("auto-prefix=").filter(|p|!p.is_empty()).ok_or_else(||bad("WinCC 自動選庫前綴設定無效"))?,
            None=>DB_PREFIX,
        };
        if lines.next().is_some(){return Err(bad("WinCC 設定含未預期的欄位"));}
        let mut cfg=Self::parse_with_prefix(db,dest,auto,prefix)?;
        cfg.auto_history = history;
        Ok(cfg)
    }
    pub fn verify_ui_mode(&self, checked_auto: bool, has_pending: bool) -> Result<()> {
        if self.automatic != checked_auto || (checked_auto && !self.auto_history && !has_pending) {
            return Err(bad(
                "選庫模式尚未用新版儲存；請先按「儲存設定」，再按「立即備份」",
            ));
        }
        Ok(())
    }
    pub fn verify_ui_prefix(&self,prefix:&str)->Result<()>{
        if self.automatic&&self.auto_prefix!=normalize_db_prefix(prefix)?{
            return Err(bad("自動選庫前綴尚未儲存；請先按「儲存設定」再備份"));
        }
        Ok(())
    }
    fn accepts_pending(&self,db:&str)->bool{
        if self.automatic{matches_db_prefix(db,&self.auto_prefix)}
        else{valid_db(db)&&self.databases.iter().any(|n|n==db)}
    }
    pub fn save(
        &self,
        dir: &Path,
        confirm_queue_move: bool,
        prepare: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let spool = dir.join("WinCC-Queue");
        let previous = Self::load(dir).ok();
        if previous.as_ref() != Some(self) && spool.is_dir() {
            for e in fs::read_dir(&spool)? {
                let e = e?;
                if !e.file_type()?.is_file() {
                    continue;
                }
                if let Some((db, _)) = e.file_name().to_str().and_then(queued_parts) {
                    let Some(old) = previous.as_ref() else {
                        return Err(bad("原設定無法讀取；保留待傳 ZIP，不變更目的地"));
                    };
                    if old.automatic != self.automatic
                        || old.auto_history != self.auto_history
                        || old.databases != self.databases
                        || old.auto_prefix != self.auto_prefix
                        || !self.accepts_pending(db)
                    {
                        return Err(bad("有待傳 ZIP，不可同時變更清單、選庫模式或前綴；先補傳"));
                    }
                    if !confirm_queue_move {
                        return Err(bad(
                            "有待傳 ZIP；若確定要改送新的目的資料夾，請勾選確認後再儲存",
                        ));
                    }
                }
            }
        }
        prepare()?;
        let dest = dir.join("WinCC-Backup.settings");
        let tmp = dir.join(format!(".settings-{}.tmp", unique()));
        let mut f = new_file(&tmp)?;
        let res = (|| {
            writeln!(f, "{}", self.databases.join(","))?;
            writeln!(f, "{}", self.destination.display())?;
            writeln!(
                f,
                "{}",
                if self.auto_history {
                    "auto-readable-history"
                } else if self.automatic {
                    "auto-readonly"
                } else {
                    "manual"
                }
            )?;
            if self.auto_prefix!=DB_PREFIX{writeln!(f,"auto-prefix={}",self.auto_prefix)?;}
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
}
fn prohibit_work_tree(state: &Path, path: &Path) -> Result<()> {
    let root = crate::normalized_path_key(state);
    let target = crate::normalized_path_key(path);
    if root == target || target.starts_with(&(root + "/")) {
        return Err(bad(
            "目的資料夾不能設在 WinCC-Backup 工作資料夾裡；保留 ZIP",
        ));
    }
    Ok(())
}
fn create_destination(state: &Path, destination: &Path) -> Result<bool> {
    prohibit_work_tree(state, destination)?;
    #[cfg(windows)]
    if target_label(destination) == "本機" {
        win::check_local_drive(destination)?;
    } else {
        let p = destination
            .to_str()
            .ok_or_else(|| bad("SMB 目的路徑無效"))?;
        let mut seg = p
            .strip_prefix(r"\\")
            .ok_or_else(|| bad("SMB 必須使用 UNC"))?
            .split('\\');
        let root = format!(
            r"\\{}\{}",
            seg.next().unwrap_or(""),
            seg.next().unwrap_or("")
        );
        if !fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false) {
            return Err(bad(&format!(
                "SMB 共享根目錄無法存取：{root}；程式只建立共享內的子資料夾"
            )));
        }
    }
    // Resolve each existing ancestor before making children. This also rejects
    // paths that cross a junction or symlink into the private work directory.
    let issue = |p: &Path, e: io::Error| {
        bad(&format!(
            "無法建立目的資料夾 {}；檢查磁碟、共享及寫入權限：{e}",
            p.display()
        ))
    };
    let mut missing = Vec::new();
    let mut cur = destination;
    loop {
        match fs::metadata(cur) {
            Ok(m) => {
                if !m.is_dir() {
                    return Err(bad(&format!("此路徑不是資料夾：{}", cur.display())));
                }
                prohibit_work_tree(state, cur)?;
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(cur);
                cur = cur
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| bad("找不到目的磁碟或共享根目錄"))?;
            }
            Err(e) => return Err(issue(cur, e)),
        }
    }
    for &p in missing.iter().rev() {
        prohibit_work_tree(state, p)?;
        match fs::create_dir(p) {
            Ok(()) => (),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::metadata(p).is_ok_and(|m| m.is_dir()) =>
            {
                ()
            }
            Err(e) => return Err(issue(p, e)),
        }
        prohibit_work_tree(state, p)?;
    }
    Ok(!missing.is_empty())
}
#[cfg(windows)]
pub fn prepare_destination(state: &Path, destination: &Path) -> Result<bool> {
    create_destination(state, destination)
}
fn sha256(path: &Path) -> io::Result<String> {
    crate::sha256_file(path).map(|s| s.to_ascii_lowercase())
}
fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}
struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
pub struct Lock(PathBuf);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub fn acquire(dir: &Path) -> Result<Lock> {
    let p = dir.join("WinCC-Backup.lock");
    let mut f = new_file(&p).map_err(|_| bad("已有 WinCC 備份，或上次異常中止留下鎖定檔"))?;
    let lock = Lock(p);
    writeln!(f, "pid={}", std::process::id())?;
    Ok(lock)
}

fn hex(data: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(data.len() * 2);
    for &b in data {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str(r"\\"),
            '\t' => out.push_str(r"\t"),
            '\r' => out.push_str(r"\r"),
            '\n' => out.push_str(r"\n"),
            '\0' => out.push_str(r"\0"),
            c => out.push(c),
        }
    }
    out
}
fn pack(src: &Path, dest: &Path, names: &[&str]) -> Result<String> {
    let f = new_file(dest)?;
    let mut z = zip::ZipWriter::new(f);
    for name in names {
        z.start_file(
            *name,
            SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .large_file(true)
                // Export files were just written; their mtime is
                // the export/sync time.
                .last_modified_time(crate::zip_entry_time(&src.join(name))),
        )?;
        io::copy(&mut File::open(src.join(name))?, &mut z)?;
    }
    z.finish()?.sync_all()?;
    let mut z = zip::ZipArchive::new(File::open(dest)?)?;
    if z.len() != names.len() {
        return Err(bad("ZIP entries mismatch"));
    }
    for name in names {
        let mut zipped = z.by_name(name)?;
        use sha2::{Digest, Sha256};
        let mut sha = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = zipped.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
        }
        if hex(&sha.finalize()) != sha256(&src.join(name))? {
            return Err(bad("ZIP decompression SHA-256 mismatch"));
        }
    }
    Ok(sha256(dest)?)
}
#[cfg(test)]
fn fingerprint_name(db: &str, hash: &str) -> String {
    format!("{}--{}.zip", db, hash)
}
/// Published name (0.8.3): identity (db + content hash) plus the
/// local export/pack completion time, so the filename itself
/// shows when the ZIP was produced:
/// `<db>--<sha256>-YYYYMMDD-HHMMSS.zip`.
fn fingerprint_name_at(db: &str, hash: &str, when: chrono::DateTime<chrono::Local>) -> String {
    format!("{}--{}-{}.zip", db, hash, when.format("%Y%m%d-%H%M%S"))
}
fn valid_name_stamp(stamp: &str) -> bool {
    let b = stamp.as_bytes();
    if b.len() != 15 || b[8] != b'-' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| {
        stamp.get(r).is_some_and(|v| v.bytes().all(|c| c.is_ascii_digit()))
    };
    if !(digits(0..8) && digits(9..15)) {
        return false;
    }
    let num = |r: std::ops::Range<usize>| stamp[r].parse::<u32>().unwrap_or(99);
    (1..=12).contains(&num(4..6))
        && (1..=31).contains(&num(6..8))
        && num(9..11) <= 23
        && num(11..13) <= 59
        && num(13..15) <= 60
}
/// Identity is db + content hash. Accepts both the old
/// `<db>--<hash>.zip` and the 0.8.3
/// `<db>--<hash>-YYYYMMDD-HHMMSS.zip`; the timestamp is display
/// metadata, never part of the identity.
fn queued_parts(name: &str) -> Option<(&str, &str)> {
    let (db, rest) = name.strip_suffix(".zip")?.split_once("--")?;
    let hash = if rest.len() == 64 {
        rest
    } else if rest.len() == 64 + 16 && rest.as_bytes()[64] == b'-' {
        if !valid_name_stamp(&rest[65..]) {
            return None;
        }
        &rest[..64]
    } else {
        return None;
    };
    (valid_db(db) && lower_sha(hash)).then_some((db, hash))
}
/// Existing file in `dir` with the same db+hash identity,
/// whatever its timestamp suffix (or none, old form).
fn find_identity(dir: &Path, db: &str, hash: &str) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name();
        let name = name.to_str()?;
        (queued_parts(name) == Some((db, hash)) && e.file_type().is_ok_and(|t| t.is_file()))
            .then(|| e.path())
    })
}
#[cfg(windows)]
pub fn has_pending(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir.join("WinCC-Queue")) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for e in entries {
        let e = e?;
        if e.file_type()?.is_file() && e.file_name().to_str().and_then(queued_parts).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}
fn commit(src: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        win::move_new(src, dest)
    }
    #[cfg(not(windows))]
    {
        fs::hard_link(src, dest)?;
        let _ = fs::remove_file(src);
        Ok(())
    }
}
// (created, final destination name). created is true only when
// this call created the destination file; identical content
// already published under any timestamp (or the old name form)
// dedupes to that existing name instead of a second copy.
fn publish(src: &Path, smb: &Path) -> Result<(bool, String)> {
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| bad("Invalid queue filename"))?;
    let (db, expected) = queued_parts(name).ok_or_else(|| bad("Invalid queue SHA-256 filename"))?;
    if sha256(src)? != expected {
        return Err(bad("Local ZIP SHA-256 mismatch; preserved"));
    }
    let label = target_label(smb);
    #[cfg(windows)]
    if label == "本機" {
        win::check_local_drive(smb)?;
    }
    let share = fs::metadata(smb).map_err(|e| {
        bad(&format!(
            "{label}目的資料夾無法存取：{}；{e}。本機 ZIP 保留",
            smb.display()
        ))
    })?;
    if !share.is_dir() {
        return Err(bad("目的路徑不是資料夾；待傳 ZIP 保留"));
    }
    // Publishing into the spool could trigger idempotence and then deletion of the only copy.
    if let Some(queue) = src
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "WinCC-Queue"))
    {
        let state = queue
            .parent()
            .ok_or_else(|| bad("Invalid WinCC state path"))?;
        prohibit_work_tree(state, smb)?;
    }
    if let Some(existing) = find_identity(smb, db, expected) {
        let existing_name = existing
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(name)
            .to_owned();
        return match sha256(&existing) {
            Ok(got) if got == expected => Ok((false, existing_name)),
            Ok(_) => Err(bad("目的地已存在同身分 ZIP，但雜湊不符；未覆蓋")),
            Err(e) => Err(e.into()),
        };
    }
    let final_path = smb.join(name);
    let partial = smb.join(format!("WINCC-{}.partial", unique()));
    let mut out = new_file(&partial).map_err(|e| {
        bad(&format!(
            "無法在{label}建立暫存檔：{}；{e}。本機 ZIP 保留",
            smb.display()
        ))
    })?;
    let res = (|| {
        io::copy(&mut File::open(src)?, &mut out)?;
        out.sync_all()?;
        drop(out);
        if sha256(&partial)? != expected {
            return Err(bad("暫存檔回讀 SHA-256 不符"));
        }
        let created=match commit(&partial,&final_path){
            Ok(())=>true,
            Err(e) if sha256(&final_path).ok().as_deref()!=Some(expected)=>return Err(bad(&format!("暫存檔無法改名：{e}。本機 ZIP 保留"))),
            Err(_)=>false
        };
        if sha256(&final_path)? != expected {
            return Err(bad("目的 ZIP SHA-256 不符"));
        }
        Ok((created, name.to_owned()))
    })();
    let _ = fs::remove_file(partial);
    res.map_err(|e| bad(&format!("{label}發佈未完成：{e}")))
}

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum JobStage { Starting, Checking, Exporting, Verifying, Retrying, Complete, Skipped, Failed }
impl JobStage {
    fn key(self)->&'static str {
        match self {
            Self::Starting=>"starting",Self::Checking=>"checking",Self::Exporting=>"exporting",
            Self::Verifying=>"verifying",Self::Retrying=>"retrying",Self::Complete=>"complete",
            Self::Skipped=>"skipped",Self::Failed=>"failed",
        }
    }
    pub fn terminal(self)->bool{matches!(self,Self::Complete|Self::Skipped|Self::Failed)}
}
#[derive(Clone,Debug,Eq,PartialEq)]
pub struct JobStatus { pub at:String, pub scheduled:bool, pub stage:JobStage }
impl JobStatus {
    fn parse(text:&str)->Option<Self>{
        let mut fields=text.trim_end().split('\t');
        let at=fields.next()?;
        chrono::NaiveDateTime::parse_from_str(at,"%Y-%m-%d %H:%M:%S").ok()?;
        let scheduled=match fields.next()?{"schedule"=>true,"manual"=>false,_=>return None};
        let key=fields.next()?;
        let stage=[JobStage::Starting,JobStage::Checking,JobStage::Exporting,JobStage::Verifying,JobStage::Retrying,JobStage::Complete,JobStage::Skipped,JobStage::Failed]
            .into_iter().find(|s|s.key()==key)?;
        if fields.next().is_some(){return None;}
        Some(Self{at:at.into(),scheduled,stage})
    }
    #[cfg(windows)]
    pub fn load(dir:&Path)->Option<Self>{
        let path=dir.join("WinCC-Run.status");
        if fs::metadata(&path).ok()?.len()>160 {return None;}
        Self::parse(&fs::read_to_string(path).ok()?)
    }
    #[cfg(windows)]
    pub fn save(stage:JobStage,scheduled:bool,dir:&Path)->Result<()>{
        let t=chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        write_local_record(&dir.join("WinCC-Run.status"),&format!("{t}\t{}\t{}\n",if scheduled{"schedule"}else{"manual"},stage.key()))
    }
}
#[cfg(test)]
#[test]
fn job_status_never_interprets_working_or_skipped_as_complete(){
    for (raw,stage,terminal) in [
        ("checking",JobStage::Checking,false),("exporting",JobStage::Exporting,false),("verifying",JobStage::Verifying,false),
        ("complete",JobStage::Complete,true),("skipped",JobStage::Skipped,true),("failed",JobStage::Failed,true),
    ] {
        let status=JobStatus::parse(&format!("2026-12-15 11:34:00\tschedule\t{raw}\n")).unwrap();
        assert_eq!(status.stage,stage);
        assert_eq!(status.stage.terminal(),terminal);
        assert!(status.scheduled);
    }
    assert!(JobStatus::parse("bad\tmanual\tcomplete").is_none());
    assert!(JobStatus::parse("2026-12-15 11:34:00\tmanual\tunknown").is_none());
}

#[cfg(windows)]
pub fn run_locked(dir: &Path, config: &Config, scheduled:bool, mut log: impl FnMut(&str),mut stage:impl FnMut(JobStage)) -> Result<bool> {
    if &Config::load(dir)? != config {
        return Err(bad("設定在啟動期間變更；請重新執行"));
    }
    let spool = dir.join("WinCC-Queue");
    fs::create_dir_all(&spool)?;
    // Retry local pending files first. Failed SMB does not require a second SQL export.
    let mut pending = Vec::new();
    for e in fs::read_dir(&spool)? {
        let e = e?;
        if !e.file_type()?.is_file() {
            continue;
        }
        if let Some((db, _)) = e.file_name().to_str().and_then(queued_parts) {
            if !config.accepts_pending(db) {
                return Err(bad("待傳 ZIP 的封存來源不在已儲存的清單內，停止發佈"));
            }
            pending.push(e.path());
        }
    }
    pending.sort();
    let retry_only = !pending.is_empty();
    for p in pending {
        stage(JobStage::Retrying);
        log(&format!(
            "補傳本機 ZIP（本輪不重抓 SQL）：{} → {}",
            p.display(),config.destination.display()
        ));
        let (created,final_name)=publish(&p,&config.destination)?;
        let name=p.file_name().and_then(|n|n.to_str()).ok_or_else(||bad("Invalid queue name"))?;
        log(&format!("{} 已核對：{name}",target_label(&config.destination)));
        let side=p.with_extension("owner");
        if created {
            if let (Some((db,_)),Ok(owner))=(queued_parts(name),fs::read_to_string(&side)) {
                let dest_key=path_scope(&config.destination);
                if let Some((origin,scope))=owner.trim_end().split_once('\t') {
                    if origin==dest_key && lower_sha(scope){
                        let state=dir.join("WinCC-Managed").join(scope);
                        let result=fs::metadata(&p).map_err(|e|Box::new(e) as Box<dyn std::error::Error>).and_then(|m|register_managed(&state,&config.destination,db,&final_name,m.len(),&mut log));
                        if let Err(e)=result{log(&format!("已發佈；未完成保留處理：{e}"));}
                    }
                }
            }
        }
        fs::remove_file(&p)?;
        let _=fs::remove_file(side);
    }
    if retry_only {
        return Ok(true);
    }
    let mut secret = win::load_secret(dir)?;
    let result = (|| {
        stage(JobStage::Checking);
        let (names, cutoff) = if config.automatic {
            log(&format!("自動選庫：正在查詢可存取的資料庫，前綴 {}",config.auto_prefix));
            let (mut candidates, cutoff) = win::list_automatic(&secret, config.auto_history,&config.auto_prefix)?;
            log(&format!(
                "自動選庫：已列出 {} 個符合條件的資料庫",
                candidates.len()
            ));
            if candidates.is_empty() {
                log("自動選庫結果：沒有選到資料庫");
                if config.auto_history {
                    log("自動模式略過：沒有在線且此帳號可存取的封存庫；未匯出");
                } else {
                    log("舊版唯讀自動條件略過：沒有 SQL 標為唯讀的封存。請用新版重新儲存以啟用可讀歷史模式");
                }
                return Ok(false);
            }
            if candidates.len() > 16 {
                log("自動模式本輪處理最近 16 個符合條件的封存庫；更早資料請使用手動模式");
                candidates.truncate(16);
            }
            log(&format!("自動選庫結果：{}", candidates.join(", ")));
            log("自動選庫：已選定清單，依序檢查並視需要備份");
            if let Some(t) = cutoff.as_deref() {
                log(&format!("自動模式：{} 個可存取候選；只匯出 SQL 伺服器 UTC {t}（含）前結束的歷史區塊，保留 15 分鐘緩衝",candidates.len()));
            } else {
                log(&format!(
                    "舊版唯讀自動條件：{} 個候選；重存設定可啟用可讀歷史模式",
                    candidates.len()
                ));
            }
            (candidates, cutoff)
        } else {
            log("手動模式：使用已儲存的封存清單");
            (config.databases.clone(), None)
        };
        let dest_key=path_scope(&config.destination);
        let mut published = false;
        let mut first_failure = None;
        for db in &names {
            let res = (|| {
                stage(JobStage::Checking);
                log(&format!("{db}：正在核對封存筆數與最新時間，尚未完成")); 
                let (server,mark)=win::archive_probe(db,&secret,config.automatic,cutoff.as_deref())?;
                let scope=scope_for(dir,&dest_key,&server,db);
                let checkpoint=scope.join("latest.checkpoint");
                let now=chrono::Utc::now().timestamp();
                if scheduled && fs::read_to_string(&checkpoint).ok().and_then(|v|Checkpoint::parse(&v,db))
                    .is_some_and(|last|last.recent_and_unchanged(&mark,now)&&checked_file(&config.destination.join(&last.name),last.size)) {
                    log(&format!("{db}：筆數及最新結束時間未變，略過匯出"));
                    return Ok(());
                }
                let path = spool.join(format!(".stage-{}", unique()));
                fs::create_dir(&path)?;
                let work = Workspace(path);
                stage(JobStage::Exporting);
                log(&format!("唯讀匯出：{db}"));
                if !win::export(db, &secret, &work.0, config.automatic, cutoff.as_deref())? {
                    log(&format!("{db}：尚無符合 UTC 截止時間的壓縮區塊；略過"));
                    return Ok(());
                }
                stage(JobStage::Verifying);
                log("SQL 匯出完成，正在核對本機 ZIP");
                let archive = work.0.join("payload.zip");
                let hash = pack(
                    &work.0,
                    &archive,
                    &[
                        "Archive.tsv",
                        "ArchiveInfo.tsv",
                        "TagCompressed.tsv",
                        "MANIFEST.txt",
                    ],
                )?;
                let ready = match find_identity(&spool, db, &hash) {
                    Some(existing) => existing,
                    None => {
                        let ready = spool.join(fingerprint_name_at(
                            db,
                            &hash,
                            chrono::Local::now(),
                        ));
                        commit(&archive, &ready).map_err(|e| {
                            bad(&format!("建立本機待傳 ZIP 失敗：{}；{e}", ready.display()))
                        })?;
                        ready
                    }
                };
                log(&format!(
                    "本機 ZIP 已核對：{} → {}",
                    ready.display(),
                    config.destination.display()
                ));
                ready.file_name().and_then(|n|n.to_str()).ok_or_else(||bad("Invalid queue name"))?;
                let size=fs::metadata(&ready)?.len();
                let side=ready.with_extension("owner");
                if let Some(scope_key)=scope.file_name().and_then(|s|s.to_str()){
                    if let Err(e)=write_local_record(&side,&format!("{dest_key}\t{scope_key}\n")){
                        log(&format!("{db}：無法記錄待傳歸屬；若需重試，該 ZIP 不自動清理：{e}"));
                    }
                }
                let (created,name)=publish(&ready,&config.destination)?;
                log(&format!("{} 已核對：{name}",target_label(&config.destination)));
                if created {
                    if let Err(e)=register_managed(&scope,&config.destination,db,&name,size,&mut log){
                        log(&format!("{db}：已發佈；未完成保留處理：{e}"));
                    }
                }
                if let Err(e)=write_local_record(&checkpoint,&format!("{now}\t{mark}\t{name}\t{size}\n")){
                    log(&format!("{db}：已驗證 ZIP，但無法儲存檢查點，下輪不略過：{e}"));
                }
                fs::remove_file(ready)?;
                let _=fs::remove_file(side);
                published = true;
                Ok(())
            })();
            if let Err(e) = res {
                log(&format!("{db}：{e}"));
                first_failure = Some(e);
                break;
            }
        }
        if let Some(e) = first_failure {
            Err(e)
        } else {
            Ok(published)
        }
    })();
    win::wipe(&mut secret);
    result
}
#[cfg(windows)]
pub use win::{list_databases, save_secret};
#[cfg(windows)]
#[path = "wincc_windows.rs"]
mod win;

#[cfg(test)]
mod tests {
    use super::*;
    const DB: &str = "PROJECT1_EXVIS_TLG_F_202611110123_202612040718";
    #[test]
    fn scheduled_probe_uses_eligible_end_not_blob_and_checkpoint_never_skips_old_or_foreign() {
        let db="PROJECT1_EXVIS_TLG_F_202611110123_202612040719";
        let cutoff="2026-12-15 02:30:00.000";
        let q=probe_queries(db,Some(cutoff)).unwrap();
        assert!(q[2].contains("MAX([Timeend])")&&q[2].contains(cutoff));
        assert!(q.iter().all(|v|!v.contains("BinValues")&&!v.contains("NOLOCK")));
        let mark="a".repeat(64);
        let name=fingerprint_name(db,&"b".repeat(64));
        let c=Checkpoint::parse(&format!("100000\t{mark}\t{name}\t123\n"),db).unwrap();
        assert!(c.recent_and_unchanged(&mark,100001));
        assert!(!c.recent_and_unchanged(&mark,186400));
        assert!(!c.recent_and_unchanged(&mark,99999));
        assert!(!c.recent_and_unchanged(&"c".repeat(64),100001));
        assert!(Checkpoint::parse(&format!("100000\t{mark}\t../{name}\t123\n"),db).is_none());
    }
    #[test]
    fn managed_retention_keeps_ten_and_latest_per_month_without_accepting_foreign_files() {
        let db="PROJECT1_EXVIS_TLG_F_202611110123_202612040719";
        let other="PROJECT1_EXVIS_TLG_F_202611110123_202612040720";
        let t=|y,m,d,h| chrono::NaiveDate::from_ymd_opt(y,m,d).unwrap().and_hms_opt(h,0,0).unwrap().and_utc().timestamp();
        let row=|t,n| Receipt::parse(&format!("{t}\t{}\t10",fingerprint_name(db,&format!("{n:064x}"))),db).unwrap();
        let mut rs:Vec<_>=(1..=12).map(|n|row(t(2026,12,15,n),n)).collect();
        rs.push(row(t(2026,11,12,12),101));
        rs.push(row(t(2026,11,13,12),102));
        rs.push(row(t(2025,12,15,12),103));
        let removed=managed_deletions(&rs,(2026,12));
        for n in [1,2,101,103]{assert!(removed.contains(&fingerprint_name(db,&format!("{n:064x}"))));}
        assert_eq!(removed.len(),4);
        let invalid=fingerprint_name(other,&"a".repeat(64));
        assert!(Receipt::parse(&format!("10000\t{invalid}\t1"),db).is_none());
    }

    #[test]
    fn auto_history_cutoff_limits_reads_and_counts_identically() {
        let cutoff = "2026-12-15 02:00:00.000";
        let q = archive_queries(DB, Some(cutoff)).unwrap();
        let filter = format!("WHERE [Timeend] <= CONVERT(datetime,N'{cutoff}',121)");
        assert!(q[2].count.ends_with(&filter));
        assert!(q[2].rows.contains(&filter));
        assert!(!q[0].count.contains("WHERE"));
        assert!(!q[1].rows.contains("WHERE"));
        assert!(archive_queries(DB, Some("2026-12-15 02:00:00.000'; DROP")).is_err());
    }
    #[test]
    fn manual_and_automatic_modes_default_and_roundtrip() {
        let p = std::env::temp_dir().join(format!("WinCC-modes-{}", unique()));
        fs::create_dir(&p).unwrap();
        let p = Workspace(p);
        fs::write(
            p.0.join("WinCC-Backup.settings"),
            format!("{DB}\n{DEFAULT_SMB}\n"),
        )
        .unwrap();
        let manual = Config::load(&p.0).unwrap();
        assert!(!manual.automatic);
        assert!(manual.verify_ui_mode(false, false).is_ok());
        assert!(manual.verify_ui_mode(true, false).is_err());
        assert!(manual.accepts_pending(DB));
        assert!(!manual.accepts_pending("PROJECT1_EXVIS_TLG_F_202611110123_202612040719"));
        assert!(Config::parse("", DEFAULT_SMB, false).is_err());
        let automatic = Config::parse("", DEFAULT_SMB, true).unwrap();
        automatic.save(&p.0, false, || Ok(())).unwrap();
        assert_eq!(Config::load(&p.0).unwrap(), automatic);
        assert!(automatic.auto_history);
        assert!(automatic.verify_ui_mode(true, false).is_ok());
        fs::write(
            p.0.join("WinCC-Backup.settings"),
            format!("{DB}\n{DEFAULT_SMB}\nauto-readonly\n"),
        )
        .unwrap();
        let legacy = Config::load(&p.0).unwrap();
        assert!(legacy.automatic && !legacy.auto_history);
        assert!(legacy.verify_ui_mode(true, false).is_err());
        assert!(legacy.verify_ui_mode(true, true).is_ok());
        assert!(automatic.accepts_pending("PROJECT1_EXVIS_TLG_F_202611110123_202612040719"));
        assert!(!automatic.accepts_pending("master"));
        fs::write(
            p.0.join("WinCC-Backup.settings"),
            format!("{DB}\n{DEFAULT_SMB}\nauto-anything\n"),
        )
        .unwrap();
        assert!(Config::load(&p.0).is_err());
    }
    #[test]
    fn create_destination_is_idempotent_and_rejects_conflicts() {
        let p = std::env::temp_dir().join(format!("WinCC-destination-{}", unique()));
        fs::create_dir(&p).unwrap();
        let p = Workspace(p);
        let state = p.0.join("WinCC-Backup");
        fs::create_dir(&state).unwrap();
        let dest = p.0.join("output").join("stage");
        assert!(create_destination(&state, &dest).unwrap());
        assert!(!create_destination(&state, &dest).unwrap());
        let bad_path = state.join("Queue").join("new");
        assert!(create_destination(&state, &bad_path).is_err());
        assert!(!bad_path.exists());
        let not_folder = dest.join("already-a-file");
        fs::write(&not_folder, b"keep").unwrap();
        assert!(create_destination(&state, &not_folder.join("child")).is_err());
        assert_eq!(fs::read(&not_folder).unwrap(), b"keep");
        #[cfg(unix)]
        {
            let alias = p.0.join("alias");
            std::os::unix::fs::symlink(&state, &alias).unwrap();
            assert!(create_destination(&state, &alias.join("new")).is_err());
            assert!(!state.join("new").exists());
        }
        let cfg = Config::parse(DB, DEFAULT_SMB, false).unwrap();
        assert!(cfg
            .save(&state, false, || Err(bad("Create failed")))
            .is_err());
        assert!(!state.join("WinCC-Backup.settings").exists());
    }
    #[test]
    fn visible_list_filters_dedupes_and_never_selects_a_database() {
        let recent = "PROJECT1_EXVIS_TLG_F_202611110123_202612040719";
        let input = [
            DB,
            "master",
            recent,
            DB,
            "PROJECT1_EXVIS_ALG_202611110123_202612040719",
        ];
        let result = select_visible_candidates(input.map(str::to_owned),DB_PREFIX);
        assert_eq!(result, vec![recent, DB]);
        assert!(select_visible_candidates(["master".to_owned()],DB_PREFIX).is_empty());
    }
    #[test]
    fn prefix_filter_is_literal_segment_aligned_and_fast_archives_only(){
        let one="PROJECT1_EXVIS_TLG_F_202611110123_202612040719";
        let two="PROJECT2_EXVIS_TLG_F_202611110123_202612040720";
        let ten="PROJECT10_EXVIS_TLG_F_202611110123_202612040720";
        for bad in ["PROJECT%","PROJECT*","PROJECT[1]","A'","_","A__B","A_B__","A;B","PROJECT,MAIN"] {
            assert!(normalize_db_prefix(bad).is_err(),"{bad}");
            assert!(catalog_query(bad,true,true).is_err(),"{bad}");
        }
        assert_eq!(normalize_db_prefix("").unwrap(),DB_PREFIX);
        let prefix=normalize_db_prefix(" project1 ").unwrap();
        assert_eq!(prefix,"PROJECT1_");
        assert_eq!(select_visible_candidates([one,ten,two,"PROJECT1_EXVIS_TLG_S_202611110123_202612040720"].map(str::to_owned),&prefix),vec![one]);
        assert!(matches_db_prefix(&two.to_ascii_lowercase(),"PROJECT2_"));
        assert!(archive_queries(two,None).is_ok());
        let query=catalog_query("PROJECT2_",true,true).unwrap();
        for v in ["LEFT(UPPER(name),9) = N'PROJECT2_'","HAS_DBACCESS(name) = 1","is_read_only = 1","is_in_standby = 0"]{assert!(query.contains(v),"{v}");}
        assert!(!query.contains(" LIKE "));
    }
    #[test]
    fn custom_prefix_roundtrips_and_is_locked_while_zip_is_pending(){
        let root=std::env::temp_dir().join(format!("wincc-prefix-{}",unique()));
        fs::create_dir(&root).unwrap();
        let work=Workspace(root);
        let first=Config::parse_with_prefix("",DEFAULT_SMB,true,"PROJECT1").unwrap();
        let next=Config::parse_with_prefix("",DEFAULT_SMB,true,"PROJECT2_EXVIS_TLG_F_").unwrap();
        first.save(&work.0,false,||Ok(())).unwrap();
        assert_eq!(Config::load(&work.0).unwrap(),first);
        assert!(first.verify_ui_prefix("project1_").is_ok());
        assert!(first.verify_ui_prefix("project2").is_err());
        let queue=work.0.join("WinCC-Queue");
        fs::create_dir(&queue).unwrap();
        let old=queue.join(fingerprint_name(DB,&"c".repeat(64)));
        fs::write(&old,b"pending").unwrap();
        assert!(next.save(&work.0,true,||Ok(())).is_err());
        assert_eq!(fs::read(&old).unwrap(),b"pending");
        fs::remove_file(old).unwrap();
        next.save(&work.0,false,||Ok(())).unwrap();
        assert_eq!(Config::load(&work.0).unwrap(),next);
    }

    #[test]
    fn every_archive_query_is_pinned_and_read_only() {
        let plans = archive_queries(DB, None).unwrap();
        assert_eq!(
            plans.map(|p| {
                let q = format!("[{DB}].[dbo].[{}]", p.label);
                assert_eq!(p.count, format!("SELECT COUNT_BIG(*) FROM {q}"));
                assert!(p.rows.starts_with("SELECT ") && p.rows.contains(&q));
                p.label
            }),
            ["Archive", "ArchiveInfo", "TagCompressed"]
        );
        assert!(archive_queries("master", None).is_err());
        assert!(archive_queries(&format!("{DB}]; USE [master"), None).is_err());
    }
    #[test]
    fn config_validation() {
        assert!(Config::parse(DB, DEFAULT_SMB, false).is_ok());
        assert!(Config::parse("master;SELECT", DEFAULT_SMB, false).is_err());
        assert!(Config::parse(DB, "D:\\WinCC備份", false).is_ok());
        assert!(Config::parse(DB, "D:WinCC備份", false).is_err());
        assert!(Config::parse(DB, r"D:\work\..\bad", false).is_err());
        assert!(Config::parse(DB, r"D:\work:stream", false).is_err());
        assert!(Config::parse(DB, r"\\host\share\..\bad", false).is_err());
        assert_eq!(escape("\t\r\n\\\0"), r"\t\r\n\\\0");
    }

    #[test]
    fn timestamped_name_parses_and_old_name_still_recognized() {
        let hash = "a".repeat(64);
        let when = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .unwrap()
            .and_hms_opt(15, 57, 13)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .unwrap();
        let new = fingerprint_name_at(DB, &hash, when);
        assert_eq!(new, format!("{DB}--{hash}-20261215-155713.zip"));
        assert_eq!(queued_parts(&new), Some((DB, hash.as_str())));
        let old = fingerprint_name(DB, &hash);
        assert_eq!(queued_parts(&old), Some((DB, hash.as_str())));
        // Malformed stamps are foreign files, never managed.
        assert!(queued_parts(&format!("{DB}--{hash}-20261315-155713.zip")).is_none());
        assert!(queued_parts(&format!("{DB}--{hash}-20261215.zip")).is_none());
        // Receipts (retention) accept both forms.
        assert!(Receipt::parse(&format!("10000\t{new}\t1"), DB).is_some());
        assert!(Receipt::parse(&format!("10000\t{old}\t1"), DB).is_some());
    }
    #[test]
    fn identical_reexport_dedupes_across_timestamps() {
        let root = std::env::temp_dir().join(format!("WinCC-dedupe-{}", unique()));
        fs::create_dir(&root).unwrap();
        let root = Workspace(root);
        let dest = root.0.join("nas");
        fs::create_dir(&dest).unwrap();
        fs::write(root.0.join("probe.tsv"), b"ValueID\tPayload\n1\t00ff\n").unwrap();
        let zip = root.0.join("work.zip");
        let hash = pack(&root.0, &zip, &["probe.tsv"]).unwrap();
        // First publish under the OLD name form.
        let old_source = root.0.join(fingerprint_name(DB, &hash));
        fs::copy(&zip, &old_source).unwrap();
        let (created, final_name) = publish(&old_source, &dest).unwrap();
        assert!(created);
        assert_eq!(final_name, fingerprint_name(DB, &hash));
        // Re-export identical content with a new timestamp: no
        // second copy, resolves to the existing old name.
        let when = chrono::Local::now();
        let new_source = root.0.join(fingerprint_name_at(DB, &hash, when));
        fs::copy(&zip, &new_source).unwrap();
        let (created, final_name) = publish(&new_source, &dest).unwrap();
        assert!(!created);
        assert_eq!(final_name, fingerprint_name(DB, &hash));
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
    }

    #[test]
    fn publish_verified_idempotent_and_refuses_overwrite() {
        let root = std::env::temp_dir().join(format!("WinCC-{}", unique()));
        fs::create_dir(&root).unwrap();
        let root = Workspace(root);
        let d = root.0.join("nas");
        fs::create_dir(&d).unwrap();
        fs::write(root.0.join("probe.tsv"), b"ValueID\tPayload\n301\t00ff\n").unwrap();
        let zip = root.0.join("work.zip");
        let hash = pack(&root.0, &zip, &["probe.tsv"]).unwrap();
        let name = fingerprint_name(DB, &hash);
        let source = root.0.join(&name);
        fs::rename(zip, &source).unwrap();
        assert!(publish(&source, &d).unwrap().0);
        assert!(!publish(&source, &d).unwrap().0);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        assert!(publish(&source, &root.0.join("unavailable")).is_err());
        assert_eq!(sha256(&source).unwrap(), hash);
        let state = root.0.join("WinCC-Backup");
        fs::create_dir(&state).unwrap();
        let c = Config::parse(DB, DEFAULT_SMB, false).unwrap();
        c.save(&state, false, || Ok(())).unwrap();
        assert_eq!(Config::load(&state).unwrap(), c);
        let spool = state.join("WinCC-Queue");
        fs::create_dir(&spool).unwrap();
        fs::copy(&source, spool.join(&name)).unwrap();
        assert!(Config::parse(DB, r"\\host\share\new", false)
            .unwrap()
            .save(&state, false, || Ok(()))
            .is_err());
        assert!(c.save(&state, false, || Ok(())).is_ok());
        let updated = Config::parse(DB, r"\\host\share\new", false).unwrap();
        assert!(updated.save(&state, true, || Ok(())).is_ok());
        assert_eq!(Config::load(&state).unwrap(), updated);
        let unrelated = Config::parse(
            "PROJECT1_EXVIS_TLG_F_202611110123_202612040719",
            r"\\host\share\new",
            false,
        )
        .unwrap();
        assert!(unrelated.save(&state, true, || Ok(())).is_err());
        let still_queued = spool.join(&name);
        assert_eq!(sha256(&still_queued).unwrap(), hash);
        assert!(publish(&still_queued, &spool).is_err());
        assert_eq!(sha256(&still_queued).unwrap(), hash);
        let same_verified_destination = root.0.join("replacement");
        fs::create_dir(&same_verified_destination).unwrap();
        publish(&still_queued, &same_verified_destination).unwrap();
        assert_eq!(
            sha256(&same_verified_destination.join(&name)).unwrap(),
            hash
        );

        fs::write(d.join(&name), b"corrupt").unwrap();
        assert!(publish(&source, &d).is_err());
        assert_eq!(fs::read(d.join(&name)).unwrap(), b"corrupt");
        let _lock = acquire(&root.0).unwrap();
        assert!(acquire(&root.0).is_err());
    }
}
