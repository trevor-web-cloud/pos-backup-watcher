//! pos-backup-watcher: watch a database backup file and sync
//! timestamped ZIP copies to a NAS folder, keeping the latest 10.
//!
//! Behaviour matches the earlier PowerShell version
//! (Watch-POS2000-Backup-To-NAS-r4.ps1): pick the backup file and
//! the NAS folder in native dialogs on first run (or --configure),
//! save the choice next to the executable, sync once at startup,
//! then poll for changes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local};
use sha2::{Digest, Sha256};

const ZIP_PREFIX: &str = "Backup";
const KEEP_LATEST: usize = 10;
const QUIET_SECONDS: u64 = 15;
const MAX_WAIT_SECONDS: u64 = 600;
const POLL_SECONDS: u64 = 5;
const CONFIG_FILE_NAME: &str = "pos-backup-watcher.config.txt";
const LOG_FILE_NAME: &str = "pos-backup-watcher.log";

fn release_version() -> &'static str {
    let v = env!("CARGO_PKG_VERSION");
    v.strip_suffix(".0").unwrap_or(v)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pair {
    source_file: PathBuf,
    nas_folder: PathBuf,
}

/// Configuration is a list of independent (source file, its own
/// destination folder) pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    pairs: Vec<Pair>,
}

/// Parse the config file. Preferred format is one section per pair:
///
/// ```text
/// [BackupA]
/// SourceFile=D:\Backup\BackupA.fdb
/// NasFolder=\\\\NAS\\Share\\POS2000-A
/// ```
///
/// Also loads the old formats with no sections: one SourceFile= +
/// one NasFolder=, or repeated SourceFile= lines sharing one
/// NasFolder=. Split at the first '=' so paths containing '='
/// survive; UNC backslashes are preserved verbatim. Blank lines
/// and comments starting with # or ; are tolerated. A pair missing
/// either value is reported in the returned errors and skipped.
fn parse_config(text: &str) -> (Config, Vec<String>) {
    let mut pairs: Vec<Pair> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut section: Option<String> = None;
    let mut section_source: Option<PathBuf> = None;
    let mut section_nas: Option<PathBuf> = None;
    let mut loose_sources: Vec<PathBuf> = Vec::new();
    let mut loose_nas: Option<PathBuf> = None;
    let mut saw_section = false;

    fn flush_section(
        section: &Option<String>,
        source: &mut Option<PathBuf>,
        nas: &mut Option<PathBuf>,
        pairs: &mut Vec<Pair>,
        errors: &mut Vec<String>,
    ) {
        match (source.take(), nas.take()) {
            (Some(source_file), Some(nas_folder)) => pairs.push(Pair {
                source_file,
                nas_folder,
            }),
            (None, None) => {}
            (Some(_), None) => errors.push(format!(
                "Config section [{}] is missing NasFolder, skipping this pair.",
                section.as_deref().unwrap_or("")
            )),
            (None, Some(_)) => errors.push(format!(
                "Config section [{}] is missing SourceFile, skipping this pair.",
                section.as_deref().unwrap_or("")
            )),
        }
    }

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_section(
                &section,
                &mut section_source,
                &mut section_nas,
                &mut pairs,
                &mut errors,
            );
            saw_section = true;
            section = Some(line[1..line.len() - 1].trim().to_string());
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "SourceFile" => {
                if saw_section {
                    section_source = Some(PathBuf::from(value));
                } else {
                    let path = PathBuf::from(value);
                    if !loose_sources.contains(&path) {
                        loose_sources.push(path);
                    }
                }
            }
            "NasFolder" => {
                if saw_section {
                    section_nas = Some(PathBuf::from(value));
                } else {
                    loose_nas = Some(PathBuf::from(value));
                }
            }
            _ => {}
        }
    }
    flush_section(
        &section,
        &mut section_source,
        &mut section_nas,
        &mut pairs,
        &mut errors,
    );

    // Old format without sections: every SourceFile shares the
    // single NasFolder.
    if !loose_sources.is_empty() {
        match loose_nas {
            Some(nas_folder) => {
                for source_file in loose_sources {
                    pairs.push(Pair {
                        source_file,
                        nas_folder: nas_folder.clone(),
                    });
                }
            }
            None => errors.push(
                "Config has SourceFile but no NasFolder, skipping those pairs.".to_string(),
            ),
        }
    }

    (Config { pairs }, errors)
}

fn format_config(config: &Config) -> String {
    let sources: Vec<PathBuf> = config.pairs.iter().map(|p| p.source_file.clone()).collect();
    let prefixes = assign_prefixes(&sources);
    let mut out = String::new();
    for (pair, prefix) in config.pairs.iter().zip(prefixes.iter()) {
        out.push_str(&format!(
            "[{}]\nSourceFile={}\nNasFolder={}\n\n",
            prefix,
            pair.source_file.display(),
            pair.nas_folder.display()
        ));
    }
    out
}

/// ZIP filename prefix for each source file: the file stem
/// (BackupA.fdb -> BackupA). Duplicate stems (same name in
/// different folders) are disambiguated deterministically in
/// config order: stem, stem-2, stem-3, ... skipping any name
/// already taken, so zips and retention never collide.
/// File stem, splitting on both '/' and '\\' so Windows paths are
/// handled the same on every platform (BackupA.fdb -> BackupA).
fn file_stem_str(source: &Path) -> String {
    let s = source.to_string_lossy();
    let name = s.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = match name.rfind('.') {
        Some(pos) if pos > 0 => &name[..pos],
        _ => name,
    };
    if stem.is_empty() {
        ZIP_PREFIX.to_string()
    } else {
        stem.to_string()
    }
}

fn assign_prefixes(source_files: &[PathBuf]) -> Vec<String> {
    let mut used: Vec<String> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    for source in source_files {
        let stem = file_stem_str(source);
        let mut candidate = stem.clone();
        let mut n = 2;
        while used.contains(&candidate) {
            candidate = format!("{}-{}", stem, n);
            n += 1;
        }
        used.push(candidate.clone());
        prefixes.push(candidate);
    }
    prefixes
}

/// ZIP filename for one source file: its prefix plus the source
/// file's local modification time, e.g. BackupA-20261212-161530.zip.
fn zip_name_for(prefix: &str, mtime: DateTime<Local>) -> String {
    format!("{}-{}.zip", prefix, mtime.format("%Y%m%d-%H%M%S"))
}

/// True only for `<prefix>-YYYYMMDD-HHMMSS.zip` exactly, so one
/// prefix's retention never matches another prefix's zips
/// (e.g. Backup vs Backup-2, or BackupA vs BackupAB).
fn is_backup_zip_name(prefix: &str, name: &str) -> bool {
    let rest = match name
        .strip_prefix(prefix)
        .and_then(|r| r.strip_prefix('-'))
        .and_then(|r| r.strip_suffix(".zip"))
    {
        Some(rest) => rest,
        None => return false,
    };
    let bytes = rest.as_bytes();
    bytes.len() == 15
        && bytes[8] == b'-'
        && bytes[..8].iter().all(|b| b.is_ascii_digit())
        && bytes[9..].iter().all(|b| b.is_ascii_digit())
}

/// Given backup ZIP names, return the ones to delete so only the
/// newest `keep` remain. Names sort chronologically because the
/// timestamp is YYYYMMDD-HHMMSS.
fn retention_to_delete(names: &[String], keep: usize) -> Vec<String> {
    let mut sorted: Vec<String> = names.to_vec();
    sorted.sort_by(|a, b| b.cmp(a)); // newest first
    sorted.into_iter().skip(keep).collect()
}

struct Logger {
    log_file: PathBuf,
}

impl Logger {
    fn log(&self, message: &str) {
        let line = format!("[{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S"), message);
        println!("{}", line);
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
            .and_then(|mut f| writeln!(f, "{}", line));
    }
}

type Signature = (u64, SystemTime);

fn signature(path: &Path) -> io::Result<Signature> {
    let meta = fs::metadata(path)?;
    Ok((meta.len(), meta.modified()?))
}

/// Wait until size + mtime are unchanged for QUIET_SECONDS.
/// Returns false on timeout.
fn wait_stable(logger: &Logger, path: &Path, label: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(MAX_WAIT_SECONDS);
    loop {
        if Instant::now() >= deadline {
            return false;
        }
        let before = match signature(path) {
            Ok(sig) => sig,
            Err(_) => {
                logger.log(&format!(
                    "[{}] Source file temporarily missing, waiting: {}",
                    label,
                    path.display()
                ));
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        std::thread::sleep(Duration::from_secs(QUIET_SECONDS));
        match signature(path) {
            Ok(after) if after == before => return true,
            Ok(_) => logger.log(&format!("[{}] File is still changing, waiting for it to settle...", label)),
            Err(_) => continue,
        }
    }
}

/// Streaming SHA-256 (uppercase hex, like PowerShell Get-FileHash).
fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{:02X}", b)).collect())
}

/// Stream `source` into a new ZIP at `zip_path` containing only the
/// source file (original name, at the root), Deflate compressed.
fn write_zip(source: &Path, zip_path: &Path) -> io::Result<()> {
    let entry_name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "source has no file name"))?;
    let mut input = File::open(source)?;
    let output = File::create(zip_path)?;
    let mut writer = zip::ZipWriter::new(output);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer
        .start_file(entry_name, options)
        .map_err(io::Error::other)?;
    io::copy(&mut input, &mut writer)?;
    writer.finish().map_err(io::Error::other)?;
    Ok(())
}

fn remove_old_backups(logger: &Logger, nas_folder: &Path, prefix: &str) {
    let entries = match fs::read_dir(nas_folder) {
        Ok(entries) => entries,
        Err(e) => {
            logger.log(&format!("Cleanup of old backups failed: {}", e));
            return;
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_backup_zip_name(prefix, &name) && entry.path().is_file() {
            names.push(name);
        }
    }
    for name in retention_to_delete(&names, KEEP_LATEST) {
        match fs::remove_file(nas_folder.join(&name)) {
            Ok(()) => logger.log(&format!(
                "[{}] Deleted old backup (keeping latest {} for this file): {}",
                prefix, KEEP_LATEST, name
            )),
            Err(e) => logger.log(&format!(
                "[{}] Failed to delete old backup {}: {}",
                prefix, name, e
            )),
        }
    }
}

/// True for a UNC share root like \\NAS\Share (server + share only).
/// The program must never try to create the share itself.
fn is_unc_share_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let rest = match s.strip_prefix(r"\\") {
        Some(rest) => rest,
        None => return false,
    };
    let parts: Vec<&str> = rest.split('\\').filter(|p| !p.is_empty()).collect();
    parts.len() <= 2
}

/// Make sure the NAS (SMB) destination folder exists. Only subfolders
/// below an existing share are created; the share root itself is not.
/// The program does not handle SMB credentials: Windows must already
/// be authenticated to the share (saved credentials or mapped drive).
fn ensure_nas_folder(logger: &Logger, nas_folder: &Path) -> io::Result<()> {
    if nas_folder.is_dir() {
        return Ok(());
    }
    if is_unc_share_root(nas_folder) {
        let msg = format!(
            "NAS SMB share does not exist or is not reachable: {} (check the share name and that Windows is already signed in to the NAS)",
            nas_folder.display()
        );
        logger.log(&msg);
        return Err(io::Error::new(io::ErrorKind::NotFound, msg));
    }
    fs::create_dir_all(nas_folder).map_err(|e| {
        let msg = format!(
            "Cannot create NAS folder {} over SMB: {} (possible authentication or permission problem; make sure Windows is already signed in to the share)",
            nas_folder.display(),
            e
        );
        logger.log(&msg);
        io::Error::new(e.kind(), msg)
    })
}

/// Sync one source file independently: its own wait-stable, zip,
/// NAS write and retention. Returns true on success. Never panics;
/// failures are logged and do not affect the other files.
fn sync_one_file(logger: &Logger, source_file: &Path, prefix: &str, nas_folder: &Path) -> bool {
    let label = source_file.display().to_string();
    if !source_file.is_file() {
        logger.log(&format!(
            "[{}] Source file not found, skipping.",
            label
        ));
        return false;
    }
    if !wait_stable(logger, source_file, &label) {
        logger.log(&format!(
            "[{}] Timed out waiting for the file to settle ({}s), giving up this round.",
            label, MAX_WAIT_SECONDS
        ));
        return false;
    }

    // Zip locally first (streaming), retrying if the source changes
    // while it is being read.
    let mut local_zip: Option<PathBuf> = None;
    let mut zip_name = String::new();
    for attempt in 1..=3 {
        let meta = match fs::metadata(source_file) {
            Ok(meta) => meta,
            Err(e) => {
                logger.log(&format!("[{}] Failed: {}", label, e));
                return false;
            }
        };
        let mtime: DateTime<Local> = match meta.modified() {
            Ok(t) => t.into(),
            Err(e) => {
                logger.log(&format!("[{}] Failed: {}", label, e));
                return false;
            }
        };
        zip_name = zip_name_for(prefix, mtime);
        let sig_before = signature(source_file).ok();
        let candidate = std::env::temp_dir().join(format!(
            "pos-backup-watcher-{}-{}.zip",
            std::process::id(),
            zip_name
        ));
        match write_zip(source_file, &candidate) {
            Ok(()) => {
                let sig_after = signature(source_file).ok();
                if sig_before == sig_after {
                    local_zip = Some(candidate);
                    break;
                }
                let _ = fs::remove_file(&candidate);
                logger.log(&format!("[{}] Source changed while zipping, retrying...", label));
                if attempt < 3 && !wait_stable(logger, source_file, &label) {
                    logger.log(&format!("[{}] Timed out waiting for the file to settle, giving up this round.", label));
                    return false;
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&candidate);
                logger.log(&format!("[{}] Failed: {}", label, e));
                return false;
            }
        }
    }
    let local_zip = match local_zip {
        Some(p) => p,
        None => {
            logger.log(&format!("[{}] Source kept changing while zipping, giving up this round.", label));
            return false;
        }
    };

    // Copy to a temp name in the SAME NAS (SMB) folder, then rename
    // within that folder, so the NAS never holds a half-written ZIP
    // and the rename stays inside one share. Retry a few times for
    // transient SMB disconnects/locks. Retention cleanup runs only
    // after a successful sync (below), never after a failure here.
    let mut result: io::Result<PathBuf> = Err(io::Error::other("not attempted"));
    for attempt in 1..=3 {
        result = (|| -> io::Result<PathBuf> {
            ensure_nas_folder(logger, nas_folder)?;
            let nas_temp = nas_folder
                .join(format!("{}.tmp-{}", zip_name, std::process::id()));
            let nas_final = nas_folder.join(&zip_name);
            {
                let mut input = File::open(&local_zip)?;
                let mut output = File::create(&nas_temp)?;
                io::copy(&mut input, &mut output)?;
                output.flush()?;
            }
            // Same-timestamp re-sync: Windows rename does not
            // overwrite an existing file, so remove it first.
            if nas_final.exists() {
                fs::remove_file(&nas_final)?;
            }
            fs::rename(&nas_temp, &nas_final)?;
            Ok(nas_final)
        })();
        match &result {
            Ok(_) => break,
            Err(e) => {
                logger.log(&format!(
                    "[{}] NAS sync attempt {}/3 failed: {}",
                    label, attempt, e
                ));
                if attempt < 3 {
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        }
    }
    let _ = fs::remove_file(&local_zip);

    match result {
        Ok(nas_final) => {
            let size = fs::metadata(&nas_final).map(|m| m.len()).unwrap_or(0);
            match sha256_file(&nas_final) {
                Ok(hash) => logger.log(&format!(
                    "[{}] Done: {} ({} bytes) SHA-256 {}",
                    label,
                    nas_final.display(),
                    size,
                    hash
                )),
                Err(e) => logger.log(&format!(
                    "[{}] Done: {} ({} bytes), SHA-256 failed: {}",
                    label,
                    nas_final.display(),
                    size,
                    e
                )),
            }
            remove_old_backups(logger, nas_folder, prefix);
            true
        }
        Err(e) => {
            logger.log(&format!("[{}] Failed: {}", label, e));
            false
        }
    }
}

#[cfg(windows)]
fn select_paths(current: Option<&Config>) -> Option<Config> {
    let mut file_dialog = rfd::FileDialog::new()
        .set_title("Select database backup file(s) (.fdb) - Ctrl/Shift click for multiple")
        .add_filter("Firebird backup (*.fdb)", &["fdb"])
        .add_filter("All files", &["*"]);
    if let Some(dir) = current
        .and_then(|c| c.pairs.first())
        .and_then(|p| p.source_file.parent())
        .filter(|d| d.is_dir())
    {
        file_dialog = file_dialog.set_directory(dir);
    }
    let source_files = file_dialog.pick_files()?;
    if source_files.is_empty() {
        return None;
    }

    // One destination-folder dialog per selected file. Cancelling
    // any dialog aborts without writing a partial config.
    let mut pairs: Vec<Pair> = Vec::new();
    let mut last_chosen: Option<PathBuf> = None;
    for source_file in source_files {
        let file_name = source_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| source_file.display().to_string());
        let mut folder_dialog = rfd::FileDialog::new().set_title(&format!(
            "Select the NAS folder for {}",
            file_name
        ));
        // Pre-fill: this file's previously configured folder if it
        // was already configured, else the folder chosen just now
        // in this session.
        let prefill = current
            .and_then(|c| {
                c.pairs
                    .iter()
                    .find(|p| p.source_file == source_file)
                    .map(|p| p.nas_folder.clone())
            })
            .or_else(|| last_chosen.clone());
        if let Some(dir) = prefill.as_deref().filter(|d| d.is_dir()) {
            folder_dialog = folder_dialog.set_directory(dir);
        }
        let nas_folder = folder_dialog.pick_folder()?;
        last_chosen = Some(nas_folder.clone());
        pairs.push(Pair {
            source_file,
            nas_folder,
        });
    }

    Some(Config { pairs })
}

#[cfg(not(windows))]
fn select_paths(_current: Option<&Config>) -> Option<Config> {
    None
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn print_help() {
    println!(
        "pos-backup-watcher {}\n\
         \n\
         Watch one or more database backup files; when a file changes,\n\
         zip it (one .fdb per ZIP) to that file's own NAS folder as\n\
         <FileStem>-YYYYMMDD-HHMMSS.zip (source file local mtime),\n\
         keeping only the latest {} versions per file.\n\
         \n\
         On first run (or with --configure) native dialogs ask for the\n\
         backup file(s) (multi-select), then one NAS folder dialog per\n         file; the choice\n\
         is saved to\n\
         {} next to the executable.\n\
         \n\
         Usage:\n\
         \x20 pos-backup-watcher [--once] [--configure]\n\
         \x20 pos-backup-watcher --help\n\
         \x20 pos-backup-watcher --version\n\
         \n\
         Options:\n\
         \x20 --once       Sync every file once and exit (0 only if all succeed)\n\
         \x20 --configure  Re-open the selection dialogs\n\
         \x20 --help       Show this help\n\
         \x20 --version    Show version",
        release_version(),
        KEEP_LATEST,
        CONFIG_FILE_NAME
    );
}

fn main() {
    let mut once = false;
    let mut configure = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--once" => once = true,
            "--configure" => configure = true,
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--version" | "-V" => {
                println!("pos-backup-watcher {}", release_version());
                return;
            }
            other => {
                eprintln!("Unknown argument: {}\n", other);
                print_help();
                std::process::exit(2);
            }
        }
    }

    let dir = exe_dir();
    let config_path = dir.join(CONFIG_FILE_NAME);
    let logger = Logger {
        log_file: dir.join(LOG_FILE_NAME),
    };

    let (saved, config_errors) = match fs::read_to_string(&config_path) {
        Ok(text) => {
            let (config, errors) = parse_config(&text);
            (Some(config), errors)
        }
        Err(_) => (None, Vec::new()),
    };
    for error in &config_errors {
        logger.log(&format!("Config error: {}", error));
    }
    let saved = saved.filter(|c| !c.pairs.is_empty());
    let need_select = configure || saved.is_none();

    let config = if need_select {
        match select_paths(saved.as_ref()) {
            Some(selected) => {
                if let Err(e) = fs::write(&config_path, format_config(&selected)) {
                    logger.log(&format!("Failed to save config {}: {}", config_path.display(), e));
                } else {
                    for pair in &selected.pairs {
                        logger.log(&format!(
                            "Saved config: {} -> {}",
                            pair.source_file.display(),
                            pair.nas_folder.display()
                        ));
                    }
                }
                selected
            }
            None => {
                #[cfg(windows)]
                {
                    logger.log("Selection cancelled, exiting.");
                    return;
                }
                #[cfg(not(windows))]
                {
                    eprintln!(
                        "No saved config found and selection dialogs are only available on Windows.\n\
                         Create {} next to the executable with:\n\
                         \n\
                         [BackupA]\n\
                         SourceFile=/path/to/BackupA.fdb\n\
                         NasFolder=/path/to/NAS/folder-A\n\
                         \n\
                         [BackupB]\n\
                         SourceFile=/path/to/BackupB.fdb\n\
                         NasFolder=/path/to/NAS/folder-B",
                        config_path.display()
                    );
                    std::process::exit(1);
                }
            }
        }
    } else {
        let config = saved.unwrap_or_else(|| unreachable!());
        for pair in &config.pairs {
            logger.log(&format!(
                "Using saved config: {} -> {} (re-select with --configure)",
                pair.source_file.display(),
                pair.nas_folder.display()
            ));
        }
        config
    };

    let sources: Vec<PathBuf> = config.pairs.iter().map(|p| p.source_file.clone()).collect();
    let prefixes = assign_prefixes(&sources);
    for (source, prefix) in sources.iter().zip(prefixes.iter()) {
        let stem = file_stem_str(source);
        if *prefix != stem {
            logger.log(&format!(
                "Warning: duplicate file stem for {}; its ZIP prefix is {} to avoid collisions.",
                source.display(),
                prefix
            ));
        }
    }

    if once {
        let mut all_ok = true;
        for (pair, prefix) in config.pairs.iter().zip(prefixes.iter()) {
            if !sync_one_file(&logger, &pair.source_file, prefix, &pair.nas_folder) {
                all_ok = false;
            }
        }
        std::process::exit(if all_ok { 0 } else { 1 });
    }

    for pair in &config.pairs {
        logger.log(&format!(
            "Watching: {} -> {}",
            pair.source_file.display(),
            pair.nas_folder.display()
        ));
    }
    logger.log(&format!(
        "Each file syncs to its own folder as <FileStem>-YYYYMMDD-HHMMSS.zip, keeping latest {} versions per file (Ctrl+C to stop)",
        KEEP_LATEST
    ));

    // Sync every pair once at startup, then poll each pair
    // independently. One pair failing never blocks the others.
    let mut last_seen: Vec<Option<Signature>> = config
        .pairs
        .iter()
        .map(|p| signature(&p.source_file).ok())
        .collect();
    for (pair, prefix) in config.pairs.iter().zip(prefixes.iter()) {
        sync_one_file(&logger, &pair.source_file, prefix, &pair.nas_folder);
    }
    let mut missing_reported = vec![false; config.pairs.len()];

    loop {
        std::thread::sleep(Duration::from_secs(POLL_SECONDS));
        for i in 0..config.pairs.len() {
            let pair = &config.pairs[i];
            match signature(&pair.source_file) {
                Ok(sig) => {
                    missing_reported[i] = false;
                    if Some(sig) != last_seen[i] {
                        logger.log(&format!(
                            "[{}] Change detected, syncing...",
                            pair.source_file.display()
                        ));
                        last_seen[i] = Some(sig);
                        sync_one_file(
                            &logger,
                            &pair.source_file,
                            &prefixes[i],
                            &pair.nas_folder,
                        );
                    }
                }
                Err(_) => {
                    // SMB metadata can lag or error transiently:
                    // treat as not stable / retry, never panic and
                    // never trigger a partial sync.
                    if !missing_reported[i] {
                        logger.log(&format!(
                            "[{}] Source file missing or unreadable, waiting for it to reappear.",
                            pair.source_file.display()
                        ));
                        missing_reported[i] = true;
                    }
                    last_seen[i] = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn zip_name_uses_prefix_and_local_mtime() {
        let mtime = Local
            .with_ymd_and_hms(2026, 12, 12, 16, 15, 30)
            .single()
            .expect("valid local time");
        assert_eq!(
            zip_name_for("BackupA", mtime),
            "BackupA-20261212-161530.zip"
        );
        assert_eq!(
            zip_name_for("BackupB", mtime),
            "BackupB-20261212-161530.zip"
        );
    }

    #[test]
    fn retention_keeps_latest_ten() {
        let names: Vec<String> = (1..=12)
            .map(|d| format!("Backup-202612{:02}-120000.zip", d))
            .collect();
        let delete = retention_to_delete(&names, 10);
        assert_eq!(
            delete,
            vec![
                "Backup-20261202-120000.zip".to_string(),
                "Backup-20261201-120000.zip".to_string()
            ]
        );
        assert!(retention_to_delete(&names[..5], 10).is_empty());
        assert!(retention_to_delete(&[], 10).is_empty());
    }

    #[test]
    fn retention_filter_is_per_prefix() {
        // Backup's cleanup must never match Backup-2's or BackupA's zips.
        assert!(is_backup_zip_name("Backup", "Backup-20261212-161530.zip"));
        assert!(!is_backup_zip_name("Backup", "Backup-2-20261212-161530.zip"));
        assert!(!is_backup_zip_name("Backup", "BackupA-20261212-161530.zip"));
        assert!(is_backup_zip_name("Backup-2", "Backup-2-20261212-161530.zip"));
        assert!(is_backup_zip_name("BackupA", "BackupA-20261212-161530.zip"));
        assert!(!is_backup_zip_name("BackupA", "BackupAB-20261212-161530.zip"));
        assert!(!is_backup_zip_name("Backup", "Backup.zip"));
        assert!(!is_backup_zip_name(
            "Backup",
            "Backup-20261212-161530.zip.tmp-123"
        ));
    }

    #[test]
    fn duplicate_stems_are_disambiguated_in_order() {
        let sources = vec![
            PathBuf::from(r"D:\A\Backup.fdb"),
            PathBuf::from(r"E:\B\Backup.fdb"),
            PathBuf::from(r"F:\C\Backup-2.fdb"),
            PathBuf::from(r"G:\D\Backup.fdb"),
            PathBuf::from(r"H:\E\Other.fdb"),
        ];
        assert_eq!(
            assign_prefixes(&sources),
            vec!["Backup", "Backup-2", "Backup-2-2", "Backup-3", "Other"]
        );
    }

    #[test]
    fn config_sections_two_pairs() {
        let text = "[BackupA]\n\
                    SourceFile=D:\\Backup\\BackupA.fdb\n\
                    NasFolder=\\\\NAS\\Share\\POS2000-A\n\
                    \n\
                    # comment\n\
                    [BackupB]\n\
                    SourceFile=D:\\Backup\\BackupB.fdb\n\
                    NasFolder=\\\\NAS\\Share\\POS2000-B\n";
        let (config, errors) = parse_config(text);
        assert!(errors.is_empty(), "{:?}", errors);
        assert_eq!(config.pairs.len(), 2);
        assert_eq!(
            config.pairs[0].source_file,
            PathBuf::from(r"D:\Backup\BackupA.fdb")
        );
        assert_eq!(
            config.pairs[0].nas_folder,
            PathBuf::from(r"\\NAS\Share\POS2000-A")
        );
        assert_eq!(
            config.pairs[1].nas_folder,
            PathBuf::from(r"\\NAS\Share\POS2000-B")
        );
        // Round-trip through the section format.
        let (again, errors) = parse_config(&format_config(&config));
        assert!(errors.is_empty());
        assert_eq!(again, config);
    }

    #[test]
    fn config_old_single_pair_still_loads() {
        let (config, errors) =
            parse_config("SourceFile=D:\\Backup.fdb\nNasFolder=\\\\NAS\\Share\\POS2000\n");
        assert!(errors.is_empty());
        assert_eq!(config.pairs.len(), 1);
        assert_eq!(
            config.pairs[0].nas_folder,
            PathBuf::from(r"\\NAS\Share\POS2000")
        );
    }

    #[test]
    fn config_repeated_sourcefile_shares_folder() {
        let text = "SourceFile=D:\\BackupA.fdb\n\
                    SourceFile=D:\\BackupB.fdb\n\
                    NasFolder=\\\\NAS\\Share\\POS2000\n";
        let (config, errors) = parse_config(text);
        assert!(errors.is_empty());
        assert_eq!(config.pairs.len(), 2);
        assert_eq!(config.pairs[0].nas_folder, config.pairs[1].nas_folder);
    }

    #[test]
    fn config_incomplete_pair_is_an_error_not_a_sync() {
        let text = "[BackupA]\n\
                    SourceFile=D:\\BackupA.fdb\n\
                    \n\
                    [BackupB]\n\
                    SourceFile=D:\\BackupB.fdb\n\
                    NasFolder=\\\\NAS\\Share\\POS2000-B\n";
        let (config, errors) = parse_config(text);
        assert_eq!(config.pairs.len(), 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("BackupA"));
        let (config, _) = parse_config("");
        assert!(config.pairs.is_empty());
    }

    #[test]
    fn config_preserves_unc_path_verbatim() {
        let text = "[Backup]\nSourceFile=\\\\NAS\\Share\\Backup.fdb\nNasFolder=\\\\NAS\\Share\\POS2000\n";
        let (config, errors) = parse_config(text);
        assert!(errors.is_empty());
        assert_eq!(
            config.pairs[0].source_file,
            PathBuf::from(r"\\NAS\Share\Backup.fdb")
        );
        assert_eq!(
            config.pairs[0].nas_folder,
            PathBuf::from(r"\\NAS\Share\POS2000")
        );
        // Formatted output keeps the leading double backslash.
        assert!(format_config(&config).contains(r"NasFolder=\\NAS\Share\POS2000"));
    }

    #[test]
    fn config_round_trip_with_equals_in_path() {
        let config = Config {
            pairs: vec![Pair {
                source_file: PathBuf::from(r"D:\Backup=old\Backup.fdb"),
                nas_folder: PathBuf::from(r"\\NAS\Share\POS2000"),
            }],
        };
        let (parsed, errors) = parse_config(&format_config(&config));
        assert!(errors.is_empty());
        assert_eq!(parsed, config);
    }

    #[test]
    fn unc_share_root_detection() {
        assert!(is_unc_share_root(Path::new(r"\\NAS\Share")));
        assert!(is_unc_share_root(Path::new(r"\\NAS\Share\")));
        assert!(!is_unc_share_root(Path::new(r"\\NAS\Share\POS2000")));
        assert!(!is_unc_share_root(Path::new(r"D:\Backup")));
        assert!(!is_unc_share_root(Path::new("/mnt/nas/share")));
    }

    #[test]
    fn release_version_is_short() {
        assert_eq!(release_version(), "0.1");
    }
}
