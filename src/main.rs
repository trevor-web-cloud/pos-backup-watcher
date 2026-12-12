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
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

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
    /// Minimum interval between syncs of the same file.
    /// Default 15 minutes; zero means no throttle.
    min_sync_interval: Duration,
    /// Enter Idle after this long with no detected change.
    /// Default 60 minutes; zero means never enter Idle.
    idle_after: Duration,
    /// In Idle, check the file only this often. Default 5 minutes:
    /// metadata polling is cheap, and 5 minutes caps idle change
    /// detection delay at 5 minutes (vs up to 1 hour at 60).
    idle_check_interval: Duration,
    /// Rotate the log into a timestamped ZIP above this size.
    /// Default 10 MB (LogRotateMB; LogRotateBytes test override).
    log_rotate_bytes: u64,
    /// NAS copy bandwidth cap in Mbit/s; 0 = unlimited.
    max_bandwidth_mbps: u64,
    /// Re-read the ZIP from the NAS to verify its hash (doubles
    /// read traffic). Default false: size check only.
    verify_nas_hash: bool,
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
    let mut interval_minutes: Option<u64> = None;
    let mut interval_seconds: Option<u64> = None;
    let mut idle_after_minutes: Option<u64> = None;
    let mut idle_after_seconds: Option<u64> = None;
    let mut idle_check_minutes: Option<u64> = None;
    let mut idle_check_seconds: Option<u64> = None;
    let mut log_rotate_mb: Option<u64> = None;
    let mut log_rotate_bytes: Option<u64> = None;
    let mut max_bandwidth_mbps: u64 = 0;
    let mut verify_nas_hash: bool = false;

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
            // Global throttle keys (outside the per-pair sections;
            // accepted anywhere, seconds override minutes).
            "MinSyncIntervalMinutes" => match value.parse::<u64>() {
                Ok(v) => interval_minutes = Some(v),
                Err(_) => errors.push(format!(
                    "Invalid MinSyncIntervalMinutes value: {}",
                    value
                )),
            },
            "MinSyncIntervalSeconds" => match value.parse::<u64>() {
                Ok(v) => interval_seconds = Some(v),
                Err(_) => errors.push(format!(
                    "Invalid MinSyncIntervalSeconds value: {}",
                    value
                )),
            },
            "IdleAfterMinutes" => match value.parse::<u64>() {
                Ok(v) => idle_after_minutes = Some(v),
                Err(_) => errors.push(format!("Invalid IdleAfterMinutes value: {}", value)),
            },
            "IdleAfterSeconds" => match value.parse::<u64>() {
                Ok(v) => idle_after_seconds = Some(v),
                Err(_) => errors.push(format!("Invalid IdleAfterSeconds value: {}", value)),
            },
            "IdleCheckIntervalMinutes" => match value.parse::<u64>() {
                Ok(v) => idle_check_minutes = Some(v),
                Err(_) => errors.push(format!(
                    "Invalid IdleCheckIntervalMinutes value: {}",
                    value
                )),
            },
            "IdleCheckIntervalSeconds" => match value.parse::<u64>() {
                Ok(v) => idle_check_seconds = Some(v),
                Err(_) => errors.push(format!(
                    "Invalid IdleCheckIntervalSeconds value: {}",
                    value
                )),
            },
            "LogRotateMB" => match value.parse::<u64>() {
                Ok(v) => log_rotate_mb = Some(v),
                Err(_) => errors.push(format!("Invalid LogRotateMB value: {}", value)),
            },
            "LogRotateBytes" => match value.parse::<u64>() {
                Ok(v) => log_rotate_bytes = Some(v),
                Err(_) => errors.push(format!("Invalid LogRotateBytes value: {}", value)),
            },
            "MaxBandwidthMbps" => match value.parse::<u64>() {
                Ok(v) => max_bandwidth_mbps = v,
                Err(_) => errors.push(format!("Invalid MaxBandwidthMbps value: {}", value)),
            },
            "VerifyNasHash" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => verify_nas_hash = true,
                "false" | "0" | "no" => verify_nas_hash = false,
                _ => errors.push(format!("Invalid VerifyNasHash value: {}", value)),
            },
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

    fn pick(seconds: Option<u64>, minutes: Option<u64>, default_secs: u64) -> Duration {
        match (seconds, minutes) {
            (Some(s), _) => Duration::from_secs(s),
            (None, Some(m)) => Duration::from_secs(m.saturating_mul(60)),
            (None, None) => Duration::from_secs(default_secs),
        }
    }
    (
        Config {
            pairs,
            min_sync_interval: pick(interval_seconds, interval_minutes, 15 * 60),
            idle_after: pick(idle_after_seconds, idle_after_minutes, 60 * 60),
            // Default 5 minutes, not 60: see Config field docs.
            idle_check_interval: pick(idle_check_seconds, idle_check_minutes, 5 * 60),
            log_rotate_bytes: match (log_rotate_bytes, log_rotate_mb) {
                (Some(b), _) => b,
                (None, Some(mb)) => mb.saturating_mul(1024 * 1024),
                (None, None) => LOG_MAX_BYTES,
            },
            max_bandwidth_mbps,
            verify_nas_hash,
        },
        errors,
    )
}

fn format_config(config: &Config) -> String {
    let sources: Vec<PathBuf> = config.pairs.iter().map(|p| p.source_file.clone()).collect();
    let prefixes = assign_prefixes(&sources);
    let mut out = String::new();
    fn write_interval(out: &mut String, name: &str, value: Duration) {
        let secs = value.as_secs();
        if secs % 60 == 0 {
            out.push_str(&format!("{}Minutes={}\n", name, secs / 60));
        } else {
            out.push_str(&format!("{}Seconds={}\n", name, secs));
        }
    }
    write_interval(&mut out, "MinSyncInterval", config.min_sync_interval);
    write_interval(&mut out, "IdleAfter", config.idle_after);
    write_interval(&mut out, "IdleCheckInterval", config.idle_check_interval);
    if config.log_rotate_bytes % (1024 * 1024) == 0 {
        out.push_str(&format!(
            "LogRotateMB={}\n",
            config.log_rotate_bytes / (1024 * 1024)
        ));
    } else {
        out.push_str(&format!("LogRotateBytes={}\n", config.log_rotate_bytes));
    }
    out.push_str(&format!(
        "MaxBandwidthMbps={}\nVerifyNasHash={}\n\n",
        config.max_bandwidth_mbps, config.verify_nas_hash
    ));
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

/// Throttle decision for one file. Pure function for unit tests:
/// given the last successful sync, now, the minimum interval and
/// whether a change is pending, decide sync now / schedule / wait.
/// A failed sync never updates last_sync, so it cannot reset the
/// window; the caller schedules the retry separately.
#[derive(Debug, PartialEq, Eq)]
enum ThrottleDecision {
    SyncNow,
    ScheduleAt(Instant),
    Wait,
}

fn throttle_decision(
    last_sync: Option<Instant>,
    now: Instant,
    interval: Duration,
    pending: bool,
) -> ThrottleDecision {
    if !pending {
        return ThrottleDecision::Wait;
    }
    if interval.is_zero() {
        return ThrottleDecision::SyncNow;
    }
    match last_sync {
        None => ThrottleDecision::SyncNow,
        Some(last) => {
            let due = last + interval;
            if now >= due {
                ThrottleDecision::SyncNow
            } else {
                ThrottleDecision::ScheduleAt(due)
            }
        }
    }
}

/// Backoff before retrying a failed sync: 60s, or the configured
/// interval if that is shorter (and non-zero). Never hammers SMB.
fn retry_delay(interval: Duration) -> Duration {
    if interval.is_zero() || interval > Duration::from_secs(60) {
        Duration::from_secs(60)
    } else {
        interval
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Active,
    Idle,
}

/// Per-file adaptive check interval state machine (pure, injected
/// time for unit tests). Active: poll every POLL_SECONDS. Idle:
/// check every idle_check_interval. A detected change always
/// returns to Active and resets the no-change timer.
#[derive(Debug, Clone)]
struct AdaptiveState {
    mode: Mode,
    last_change: Instant,
    next_check: Instant,
}

impl AdaptiveState {
    fn new(now: Instant) -> Self {
        AdaptiveState {
            mode: Mode::Active,
            last_change: now,
            next_check: now + Duration::from_secs(POLL_SECONDS),
        }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.next_check
    }

    /// A poll found no change. Returns true exactly once, on the
    /// Active -> Idle transition.
    fn on_no_change(
        &mut self,
        now: Instant,
        idle_after: Duration,
        idle_check_interval: Duration,
    ) -> bool {
        match self.mode {
            Mode::Active => {
                if !idle_after.is_zero()
                    && now.saturating_duration_since(self.last_change) >= idle_after
                {
                    self.mode = Mode::Idle;
                    self.next_check = now + idle_check_interval;
                    true
                } else {
                    self.next_check = now + Duration::from_secs(POLL_SECONDS);
                    false
                }
            }
            Mode::Idle => {
                self.next_check = now + idle_check_interval;
                false
            }
        }
    }

    /// A change was detected. Returns true if this woke the file
    /// from Idle (its sync must not be throttled).
    fn on_change(&mut self, now: Instant) -> bool {
        let woke = self.mode == Mode::Idle;
        self.mode = Mode::Active;
        self.last_change = now;
        self.next_check = now + Duration::from_secs(POLL_SECONDS);
        woke
    }

    /// Schedule the next check after an error/missing file,
    /// keeping the current mode.
    fn on_error(&mut self, now: Instant, idle_check_interval: Duration) {
        self.next_check = now
            + match self.mode {
                Mode::Active => Duration::from_secs(POLL_SECONDS),
                Mode::Idle => idle_check_interval,
            };
    }
}

/// True when the log file should rotate (exceeds the threshold,
/// default 10 MB).
fn should_rotate_log(size_bytes: u64, max_bytes: u64) -> bool {
    size_bytes > max_bytes
}

/// Rotated log ZIP filename, e.g.
/// pos-backup-watcher-20261212-161530.log.zip (sortable).
fn rotated_log_zip_name(when: DateTime<Local>) -> String {
    format!(
        "pos-backup-watcher-{}.log.zip",
        when.format("%Y%m%d-%H%M%S")
    )
}

fn is_rotated_log_zip_name(name: &str) -> bool {
    let rest = match name
        .strip_prefix("pos-backup-watcher-")
        .and_then(|r| r.strip_suffix(".log.zip"))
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

/// Append-mode UTF-8 log next to the exe, mirrored to the console,
/// flushed after every write. Log failures never crash syncing.
/// Rotation (checked at startup and after sync events, not on
/// every line): above the threshold the log is compressed into a
/// timestamped ZIP, verified, and only then replaced with a fresh
/// log. The latest 10 rotated log ZIPs are kept.
struct Logger {
    log_file: PathBuf,
    max_bytes: u64,
    rotation_failed: std::cell::Cell<bool>,
}

impl Logger {
    fn new(log_file: PathBuf, max_bytes: u64) -> Self {
        let logger = Logger {
            log_file,
            max_bytes,
            rotation_failed: std::cell::Cell::new(false),
        };
        logger.check_rotation();
        logger
    }

    fn check_rotation(&self) {
        if self.rotation_failed.get() {
            return;
        }
        let size = fs::metadata(&self.log_file).map(|m| m.len()).unwrap_or(0);
        if !should_rotate_log(size, self.max_bytes) {
            return;
        }
        let dir = self
            .log_file
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let mut zip_name = rotated_log_zip_name(Local::now());
        let mut zip_path = dir.join(&zip_name);
        let mut n = 2;
        while zip_path.exists() {
            zip_name = format!(
                "pos-backup-watcher-{}-{}.log.zip",
                Local::now().format("%Y%m%d-%H%M%S"),
                n
            );
            zip_path = dir.join(&zip_name);
            n += 1;
        }
        // Compress (streamed) and verify before touching the
        // original log: zip exists, non-zero, one entry with the
        // original name and size.
        let verified = write_zip(&self.log_file, &zip_path).and_then(|(_size, _hash)| {
            let zip_size = fs::metadata(&zip_path)?.len();
            if zip_size == 0 {
                return Err(io::Error::other("rotated log zip is empty"));
            }
            let file = File::open(&zip_path)?;
            let mut archive = zip::ZipArchive::new(file).map_err(io::Error::other)?;
            if archive.len() != 1 {
                return Err(io::Error::other("rotated log zip entry count != 1"));
            }
            let entry = archive.by_index(0).map_err(io::Error::other)?;
            if entry.name() != LOG_FILE_NAME || entry.size() != size {
                return Err(io::Error::other("rotated log zip entry mismatch"));
            }
            Ok(zip_size)
        });
        match verified {
            Ok(zip_size) => {
                if let Err(e) = fs::remove_file(&self.log_file) {
                    eprintln!("(log rotation: cannot remove old log: {})", e);
                    self.rotation_failed.set(true);
                    return;
                }
                self.write_line(&format!(
                    "Log rotated: previous log {} bytes compressed to {} ({} bytes)",
                    size, zip_name, zip_size
                ));
                self.retain_rotated_logs(&dir);
            }
            Err(e) => {
                // Keep the original log untouched; do not retry on
                // every subsequent line.
                eprintln!("(log rotation failed, keeping original log: {})", e);
                let _ = fs::remove_file(&zip_path);
                self.rotation_failed.set(true);
            }
        }
    }

    fn retain_rotated_logs(&self, dir: &Path) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                self.write_line(&format!("Rotated log cleanup failed: {}", e));
                return;
            }
        };
        let mut names: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_rotated_log_zip_name(&name) && entry.path().is_file() {
                names.push(name);
            }
        }
        names.sort_by(|a, b| b.cmp(a));
        for name in names.into_iter().skip(10) {
            match fs::remove_file(dir.join(&name)) {
                Ok(()) => self.write_line(&format!(
                    "Deleted old rotated log (keeping latest 10): {}",
                    name
                )),
                Err(e) => self.write_line(&format!(
                    "Failed to delete old rotated log {}: {}",
                    name, e
                )),
            }
        }
    }

    fn write_line(&self, message: &str) {
        let line = format!("[{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S"), message);
        println!("{}", line);
        let _ = io::stdout().flush();
        let result = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
            .and_then(|mut f| {
                writeln!(f, "{}", line)?;
                f.flush()
            });
        if let Err(e) = result {
            eprintln!("(log file write failed: {})", e);
        }
    }

    fn log(&self, message: &str) {
        self.write_line(message);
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

const STREAM_BUFFER_BYTES: usize = 1024 * 1024; // 1 MiB

/// How long to sleep to keep the average rate at or below the cap.
/// Pure function for unit tests. Cap 0 = unlimited = no sleep.
fn pacing_sleep(bytes_copied: u64, elapsed: Duration, cap_mbps: u64) -> Duration {
    if cap_mbps == 0 || bytes_copied == 0 {
        return Duration::ZERO;
    }
    let expected_secs = (bytes_copied as f64 * 8.0) / (cap_mbps as f64 * 1_000_000.0);
    let expected = Duration::from_secs_f64(expected_secs);
    expected.saturating_sub(elapsed)
}

/// Stream copy with a 1 MiB buffer and optional bandwidth pacing.
/// Never loads the whole file into memory.
fn copy_streaming(
    input: &mut impl Read,
    output: &mut impl Write,
    cap_mbps: u64,
) -> io::Result<u64> {
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total: u64 = 0;
    let started = Instant::now();
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        total += n as u64;
        let sleep = pacing_sleep(total, started.elapsed(), cap_mbps);
        if !sleep.is_zero() {
            std::thread::sleep(sleep);
        }
    }
    output.flush()?;
    Ok(total)
}

/// Streaming SHA-256 (uppercase hex). Only used for the optional
/// VerifyNasHash re-read; normal syncs hash while writing.
fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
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
/// source file (original name, at the root), Deflate at the
/// default/balanced level. Returns (zip size, SHA-256 hex) computed
/// from one streaming read of the staged local ZIP. Always build
/// the ZIP locally first, then transfer
/// it to the NAS in one copy: zipping directly onto SMB would mean
/// many small compressed writes over the network and partial files.
fn write_zip(source: &Path, zip_path: &Path) -> io::Result<(u64, String)> {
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
    copy_streaming(&mut input, &mut writer, 0)?;
    writer.finish().map_err(io::Error::other)?;
    // Hash the staged local ZIP in one streaming read (local disk
    // only; the ZIP is never re-read from the NAS by default).
    let size = fs::metadata(zip_path)?.len();
    let hash = sha256_file(zip_path)?;
    Ok((size, hash))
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
                "[{}] Deleted old backup (keeping latest {} for this file): {} in {}",
                prefix,
                KEEP_LATEST,
                name,
                nas_folder.display()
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
fn sync_one_file(
    logger: &Logger,
    source_file: &Path,
    prefix: &str,
    nas_folder: &Path,
    already_stable: bool,
    max_bandwidth_mbps: u64,
    verify_nas_hash: bool,
) -> bool {
    let ok = sync_one_file_inner(
        logger,
        source_file,
        prefix,
        nas_folder,
        already_stable,
        max_bandwidth_mbps,
        verify_nas_hash,
    );
    logger.check_rotation();
    ok
}

fn sync_one_file_inner(
    logger: &Logger,
    source_file: &Path,
    prefix: &str,
    nas_folder: &Path,
    already_stable: bool,
    max_bandwidth_mbps: u64,
    verify_nas_hash: bool,
) -> bool {
    let started = Instant::now();
    let label = source_file.display().to_string();
    logger.log(&format!(
        "[{}] Sync start: {} -> {}",
        label,
        label,
        nas_folder.display()
    ));
    if !source_file.is_file() {
        logger.log(&format!(
            "[{}] Source file not found, skipping.",
            label
        ));
        return false;
    }
    // Re-check stability at sync time unless the caller just did
    // (change detection). A throttled sync firing later always
    // re-checks, so a mid-write file is never synced partially.
    if !already_stable && !wait_stable(logger, source_file, &label) {
        logger.log(&format!(
            "[{}] Timed out waiting for the file to settle ({}s), giving up this round.",
            label, MAX_WAIT_SECONDS
        ));
        return false;
    }

    // Zip locally first (streaming), retrying if the source changes
    // while it is being read.
    let mut local_zip: Option<(PathBuf, u64, String)> = None;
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
            Ok((zip_size, zip_hash)) => {
                let sig_after = signature(source_file).ok();
                if sig_before == sig_after {
                    local_zip = Some((candidate, zip_size, zip_hash));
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
    let (local_zip, local_zip_size, local_zip_hash) = match local_zip {
        Some(v) => v,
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
    // Skip redundant transfer: same final name already on the NAS
    // with the same size (typical on program startup). Size
    // mismatch falls through to the temp-then-rename overwrite.
    let nas_final_path = nas_folder.join(&zip_name);
    if let Ok(meta) = fs::metadata(&nas_final_path) {
        if meta.is_file() && meta.len() == local_zip_size {
            logger.log(&format!(
                "[{}] Already on NAS, skipped transfer: {} ({} bytes, SHA-256 {})",
                label,
                nas_final_path.display(),
                local_zip_size,
                local_zip_hash
            ));
            let _ = fs::remove_file(&local_zip);
            remove_old_backups(logger, nas_folder, prefix);
            return true;
        }
    }

    let mut result: io::Result<PathBuf> = Err(io::Error::other("not attempted"));
    for attempt in 1..=3 {
        let nas_temp = nas_folder.join(format!("{}.tmp-{}", zip_name, std::process::id()));
        result = (|| -> io::Result<PathBuf> {
            ensure_nas_folder(logger, nas_folder)?;
            let nas_final = nas_folder.join(&zip_name);
            {
                // One network transfer, 1 MiB streaming buffer,
                // optional bandwidth pacing.
                let mut input = File::open(&local_zip)?;
                let mut output = File::create(&nas_temp)?;
                copy_streaming(&mut input, &mut output, max_bandwidth_mbps)?;
            }
            // Same-timestamp re-sync: Windows rename does not
            // overwrite an existing file, so remove it first.
            if nas_final.exists() {
                fs::remove_file(&nas_final)?;
            }
            fs::rename(&nas_temp, &nas_final)?;
            // Verify by size (cheap metadata), not by re-reading
            // the ZIP over SMB, unless VerifyNasHash is set.
            let dest_size = fs::metadata(&nas_final)?.len();
            if dest_size != local_zip_size {
                return Err(io::Error::other(format!(
                    "NAS size mismatch: local {} bytes, destination {} bytes",
                    local_zip_size, dest_size
                )));
            }
            if verify_nas_hash {
                let nas_hash = sha256_file(&nas_final)?;
                if nas_hash != local_zip_hash {
                    return Err(io::Error::other(format!(
                        "NAS hash mismatch: local {}, destination {}",
                        local_zip_hash, nas_hash
                    )));
                }
            }
            Ok(nas_final)
        })();
        match &result {
            Ok(_) => break,
            Err(e) => {
                // Delete the partial temp file where possible; a
                // failed transfer restarts the copy next attempt
                // (no resumable protocol, by design).
                let _ = fs::remove_file(&nas_temp);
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
            let source_size = fs::metadata(source_file).map(|m| m.len()).unwrap_or(0);
            let elapsed = started.elapsed().as_secs_f64();
            logger.log(&format!(
                "[{}] Sync success: {} -> {} (source {} bytes, zip {} bytes, SHA-256 {}, elapsed {:.1}s)",
                label,
                label,
                nas_final.display(),
                source_size,
                local_zip_size,
                local_zip_hash,
                elapsed
            ));
            remove_old_backups(logger, nas_folder, prefix);
            true
        }
        Err(e) => {
            logger.log(&format!(
                "[{}] Sync failed after retries: {} -> {}: {}",
                label,
                label,
                nas_folder.display(),
                e
            ));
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

    Some(Config {
        pairs,
        min_sync_interval: current
            .map(|c| c.min_sync_interval)
            .unwrap_or_else(|| Duration::from_secs(15 * 60)),
        idle_after: current
            .map(|c| c.idle_after)
            .unwrap_or_else(|| Duration::from_secs(60 * 60)),
        idle_check_interval: current
            .map(|c| c.idle_check_interval)
            .unwrap_or_else(|| Duration::from_secs(5 * 60)),
        log_rotate_bytes: current
            .map(|c| c.log_rotate_bytes)
            .unwrap_or(LOG_MAX_BYTES),
        max_bandwidth_mbps: current.map(|c| c.max_bandwidth_mbps).unwrap_or(0),
        verify_nas_hash: current.map(|c| c.verify_nas_hash).unwrap_or(false),
    })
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
         keeping only the latest {} versions per file. Syncs of the\n         same file are throttled to at most one per 15 minutes\n         (MinSyncIntervalMinutes in the config; 0 = immediate),\n         with changes inside the window coalesced into a trailing\n         sync at the scheduled time.\n\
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
    let (saved, config_errors) = match fs::read_to_string(&config_path) {
        Ok(text) => {
            let (config, errors) = parse_config(&text);
            (Some(config), errors)
        }
        Err(_) => (None, Vec::new()),
    };
    let log_max_bytes = saved
        .as_ref()
        .map(|c| c.log_rotate_bytes)
        .unwrap_or(LOG_MAX_BYTES);
    let logger = Logger::new(dir.join(LOG_FILE_NAME), log_max_bytes);
    logger.log(&format!(
        "pos-backup-watcher {} starting; config file: {}; log file: {}",
        release_version(),
        config_path.display(),
        dir.join(LOG_FILE_NAME).display()
    ));
    for error in &config_errors {
        logger.log(&format!("Config error: {}", error));
    }
    let saved = saved.filter(|c| !c.pairs.is_empty());
    let need_select = configure || saved.is_none();

    let config = if need_select {
        logger.log("Opening selection dialogs (backup file(s), then one NAS folder per file)...");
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

    if config.max_bandwidth_mbps > 0 {
        logger.log(&format!(
            "Bandwidth cap active: {} Mbit/s for NAS copies",
            config.max_bandwidth_mbps
        ));
    }
    logger.log(&format!(
        "Timing: active poll {}s, min sync interval {}s, idle after {}s unchanged, idle check every {}s, keep latest {} versions per file",
        POLL_SECONDS,
        config.min_sync_interval.as_secs(),
        config.idle_after.as_secs(),
        config.idle_check_interval.as_secs(),
        KEEP_LATEST
    ));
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

    let interval = config.min_sync_interval;

    if once {
        // --once bypasses the throttle entirely.
        let mut all_ok = true;
        for (pair, prefix) in config.pairs.iter().zip(prefixes.iter()) {
            if !sync_one_file(&logger, &pair.source_file, prefix, &pair.nas_folder, false, config.max_bandwidth_mbps, config.verify_nas_hash) {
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
        "Each file syncs to its own folder as <FileStem>-YYYYMMDD-HHMMSS.zip, keeping latest {} versions per file; minimum sync interval per file: {}s; idle after {}s unchanged, idle check every {}s (Ctrl+C to stop)",
        KEEP_LATEST,
        interval.as_secs(),
        config.idle_after.as_secs(),
        config.idle_check_interval.as_secs()
    ));

    // Graceful Ctrl+C: set a flag, warn about pending changes, exit
    // without hanging. Pending changes are NOT synced on exit.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }

    struct PairState {
        last_seen: Option<Signature>,
        last_sync: Option<Instant>,
        pending: bool,
        pending_logged: bool,
        due_at: Option<Instant>,
        missing_reported: bool,
        adaptive: AdaptiveState,
    }
    let mut states: Vec<PairState> = config
        .pairs
        .iter()
        .map(|p| PairState {
            last_seen: signature(&p.source_file).ok(),
            last_sync: None,
            pending: false,
            pending_logged: false,
            due_at: None,
            missing_reported: false,
            adaptive: AdaptiveState::new(Instant::now()),
        })
        .collect();

    // Startup sync: every pair immediately, regardless of throttle;
    // sets each file's throttle clock on success.
    for i in 0..config.pairs.len() {
        let pair = &config.pairs[i];
        if sync_one_file(&logger, &pair.source_file, &prefixes[i], &pair.nas_folder, false, config.max_bandwidth_mbps, config.verify_nas_hash) {
            states[i].last_sync = Some(Instant::now());
        } else {
            states[i].pending = true;
            states[i].due_at = Some(Instant::now() + retry_delay(interval));
            logger.log(&format!(
                "[{}] Startup sync failed; will retry after {}s.",
                pair.source_file.display(),
                retry_delay(interval).as_secs()
            ));
        }
        states[i].last_seen = signature(&pair.source_file).ok();
        states[i].adaptive = AdaptiveState::new(Instant::now());
    }

    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        // Sleep until the nearest deadline among all files (next
        // poll, next pending sync, next idle check), in 1s slices
        // so Ctrl+C stays responsive. No metadata is polled while
        // sleeping; an Idle file never delays Active files.
        let now = Instant::now();
        let mut nearest: Option<Instant> = None;
        for state in states.iter() {
            for deadline in [Some(state.adaptive.next_check), state.due_at]
                .into_iter()
                .flatten()
            {
                nearest = Some(match nearest {
                    None => deadline,
                    Some(current) => current.min(deadline),
                });
            }
        }
        let sleep_for = match nearest {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => Duration::from_secs(POLL_SECONDS),
        };
        let slices = sleep_for.as_secs().max(1);
        for _ in 0..slices {
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        for i in 0..config.pairs.len() {
            let pair = &config.pairs[i];
            let label = pair.source_file.display().to_string();

            // Trailing / retry sync due? Fire it even with no new
            // change. sync_one_file re-checks stability first.
            if states[i].pending {
                if let Some(due) = states[i].due_at {
                    if now >= due {
                        logger.log(&format!(
                            "[{}] Throttled/coalesced sync firing now.",
                            label
                        ));
                        if sync_one_file(
                            &logger,
                            &pair.source_file,
                            &prefixes[i],
                            &pair.nas_folder,
                            false,
                            config.max_bandwidth_mbps,
                            config.verify_nas_hash,
                        ) {
                            states[i].last_sync = Some(Instant::now());
                            states[i].pending = false;
                            states[i].pending_logged = false;
                            states[i].due_at = None;
                        } else {
                            // Failure does not reset the throttle
                            // window; retry after backoff.
                            states[i].due_at =
                                Some(Instant::now() + retry_delay(interval));
                            logger.log(&format!(
                                "[{}] Sync failed; retry in {}s.",
                                label,
                                retry_delay(interval).as_secs()
                            ));
                        }
                        states[i].last_seen = signature(&pair.source_file).ok();
                        continue;
                    }
                }
            }

            if !states[i].adaptive.due(Instant::now()) {
                continue;
            }
            match signature(&pair.source_file) {
                Ok(sig) => {
                    states[i].missing_reported = false;
                    if Some(sig) == states[i].last_seen {
                        if !states[i].pending
                            && states[i].adaptive.on_no_change(
                                Instant::now(),
                                config.idle_after,
                                config.idle_check_interval,
                            )
                        {
                            logger.log(&format!(
                                "[{}] No change for {}s; entering Idle (checking every {}s; worst-case change-detection delay in Idle is {}s).",
                                label,
                                config.idle_after.as_secs(),
                                config.idle_check_interval.as_secs(),
                                config.idle_check_interval.as_secs()
                            ));
                        } else if states[i].pending {
                            // Keep polling while a sync is pending.
                            states[i].adaptive.next_check =
                                Instant::now() + Duration::from_secs(POLL_SECONDS);
                        }
                    } else {
                        // Change detected: wake to Active (resetting
                        // the no-change timer), first wait for stability.
                        let woke = states[i].adaptive.on_change(Instant::now());
                        if woke {
                            logger.log(&format!(
                                "[{}] Change detected in Idle; waking to Active and syncing immediately after stability (throttle does not delay this sync).",
                                label
                            ));
                        } else {
                            logger.log(&format!("[{}] Change detected, waiting for stability...", label));
                        }
                        if wait_stable(&logger, &pair.source_file, &label) {
                            states[i].last_seen = signature(&pair.source_file).ok();
                            // First sync after Idle bypasses throttle.
                            let decision = if woke {
                                ThrottleDecision::SyncNow
                            } else {
                                throttle_decision(
                                    states[i].last_sync,
                                    Instant::now(),
                                    interval,
                                    true,
                                )
                            };
                            match decision {
                                ThrottleDecision::SyncNow => {
                                    if sync_one_file(
                                        &logger,
                                        &pair.source_file,
                                        &prefixes[i],
                                        &pair.nas_folder,
                                        true,
                                        config.max_bandwidth_mbps,
                                        config.verify_nas_hash,
                                    ) {
                                        states[i].last_sync = Some(Instant::now());
                                        states[i].pending = false;
                                        states[i].pending_logged = false;
                                        states[i].due_at = None;
                                    } else {
                                        states[i].pending = true;
                                        states[i].due_at = Some(
                                            Instant::now() + retry_delay(interval),
                                        );
                                        logger.log(&format!(
                                            "[{}] Sync failed; retry in {}s.",
                                            label,
                                            retry_delay(interval).as_secs()
                                        ));
                                    }
                                    states[i].last_seen =
                                        signature(&pair.source_file).ok();
                                }
                                ThrottleDecision::ScheduleAt(due) => {
                                    states[i].pending = true;
                                    states[i].due_at = Some(due);
                                    if !states[i].pending_logged {
                                        let wait_secs =
                                            due.saturating_duration_since(Instant::now()).as_secs();
                                        let when = Local::now()
                                            + chrono::Duration::seconds(wait_secs as i64);
                                        logger.log(&format!(
                                            "[{}] Change coalesced into pending sync scheduled at {} (in {}s).",
                                            label,
                                            when.format("%Y-%m-%d %H:%M:%S"),
                                            wait_secs
                                        ));
                                        states[i].pending_logged = true;
                                    }
                                }
                                ThrottleDecision::Wait => {}
                            }
                        } else {
                            states[i].pending = true;
                            states[i].due_at =
                                Some(Instant::now() + retry_delay(interval));
                            logger.log(&format!(
                                "[{}] File did not settle; pending sync will retry in {}s.",
                                label,
                                retry_delay(interval).as_secs()
                            ));
                            states[i].last_seen = signature(&pair.source_file).ok();
                        }
                    }
                }
                Err(_) => {
                    // SMB metadata can lag or error transiently:
                    // not stable / retry, never panic, never sync
                    // a partial file.
                    if !states[i].missing_reported {
                        logger.log(&format!(
                            "[{}] Source file missing or unreadable, waiting for it to reappear.",
                            label
                        ));
                        states[i].missing_reported = true;
                    }
                    states[i].last_seen = None;
                    states[i]
                        .adaptive
                        .on_error(Instant::now(), config.idle_check_interval);
                }
            }
        }
    }

    logger.log("Shutdown requested (Ctrl+C); stopping watcher.");
    for i in 0..config.pairs.len() {
        if states[i].pending {
            logger.log(&format!(
                "Warning: exiting with a pending unsynced change for {} (not synced on exit).",
                config.pairs[i].source_file.display()
            ));
        }
    }
    logger.log("Watching stopped.");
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
            min_sync_interval: Duration::from_secs(15 * 60),
            idle_after: Duration::from_secs(60 * 60),
            idle_check_interval: Duration::from_secs(5 * 60),
            log_rotate_bytes: LOG_MAX_BYTES,
            max_bandwidth_mbps: 0,
            verify_nas_hash: false,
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
    fn throttle_first_sync_is_immediate() {
        let now = Instant::now();
        let interval = Duration::from_secs(900);
        assert_eq!(
            throttle_decision(None, now, interval, true),
            ThrottleDecision::SyncNow
        );
        // No pending change: wait, even if never synced.
        assert_eq!(
            throttle_decision(None, now, interval, false),
            ThrottleDecision::Wait
        );
        // Zero interval: no throttle.
        assert_eq!(
            throttle_decision(Some(now), now, Duration::ZERO, true),
            ThrottleDecision::SyncNow
        );
    }

    #[test]
    fn throttle_change_inside_window_schedules_at_last_plus_15min() {
        let last = Instant::now();
        let interval = Duration::from_secs(900);
        // Change 1 minute after the last sync.
        assert_eq!(
            throttle_decision(
                Some(last),
                last + Duration::from_secs(60),
                interval,
                true
            ),
            ThrottleDecision::ScheduleAt(last + interval)
        );
        // Multiple changes inside the window coalesce to the same
        // scheduled time (same last_sync, still pending).
        for offset in [120, 300, 899] {
            assert_eq!(
                throttle_decision(
                    Some(last),
                    last + Duration::from_secs(offset),
                    interval,
                    true
                ),
                ThrottleDecision::ScheduleAt(last + interval)
            );
        }
    }

    #[test]
    fn throttle_pending_fires_with_no_further_changes() {
        let last = Instant::now();
        let interval = Duration::from_secs(900);
        // At and after the scheduled time, pending syncs now.
        assert_eq!(
            throttle_decision(Some(last), last + interval, interval, true),
            ThrottleDecision::SyncNow
        );
        assert_eq!(
            throttle_decision(
                Some(last),
                last + interval + Duration::from_secs(3600),
                interval,
                true
            ),
            ThrottleDecision::SyncNow
        );
    }

    #[test]
    fn throttle_failed_sync_does_not_reset_window() {
        // Caller keeps last_sync unchanged on failure, so the
        // decision is still based on the last SUCCESS: a pending
        // retry after the window syncs immediately, and one inside
        // the window still schedules from the original last sync,
        // not from the failure time.
        let last_success = Instant::now();
        let interval = Duration::from_secs(900);
        let failure_at = last_success + Duration::from_secs(800);
        assert_eq!(
            throttle_decision(Some(last_success), failure_at, interval, true),
            ThrottleDecision::ScheduleAt(last_success + interval)
        );
        assert_eq!(
            throttle_decision(
                Some(last_success),
                last_success + interval + Duration::from_secs(1),
                interval,
                true
            ),
            ThrottleDecision::SyncNow
        );
        assert_eq!(retry_delay(interval), Duration::from_secs(60));
        assert_eq!(
            retry_delay(Duration::from_secs(3)),
            Duration::from_secs(3)
        );
        assert_eq!(retry_delay(Duration::ZERO), Duration::from_secs(60));
    }

    #[test]
    fn config_interval_defaults_and_overrides() {
        let base = "[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n";
        let (config, errors) = parse_config(base);
        assert!(errors.is_empty());
        assert_eq!(config.min_sync_interval, Duration::from_secs(900));

        let (config, _) = parse_config(&format!("MinSyncIntervalMinutes=0\n\n{}", base));
        assert_eq!(config.min_sync_interval, Duration::ZERO);

        let (config, _) = parse_config(&format!("MinSyncIntervalMinutes=30\n\n{}", base));
        assert_eq!(config.min_sync_interval, Duration::from_secs(1800));

        // Seconds override wins over minutes (test/advanced key).
        let (config, _) = parse_config(&format!(
            "MinSyncIntervalMinutes=15\nMinSyncIntervalSeconds=3\n\n{}",
            base
        ));
        assert_eq!(config.min_sync_interval, Duration::from_secs(3));
        // Round-trip keeps a non-minute interval as seconds.
        let (again, errors) = parse_config(&format_config(&config));
        assert!(errors.is_empty());
        assert_eq!(again.min_sync_interval, Duration::from_secs(3));
        assert_eq!(again.pairs, config.pairs);
    }

    #[test]
    fn adaptive_active_to_idle_after_60min_no_change() {
        let start = Instant::now();
        let idle_after = Duration::from_secs(60 * 60);
        let idle_check = Duration::from_secs(5 * 60); // default 5 min
        let mut state = AdaptiveState::new(start);
        assert_eq!(state.mode, Mode::Active);
        // No transition before 60 minutes.
        assert!(!state.on_no_change(
            start + Duration::from_secs(59 * 60),
            idle_after,
            idle_check
        ));
        assert_eq!(state.mode, Mode::Active);
        // Transition at 60 minutes, exactly once.
        assert!(state.on_no_change(start + idle_after, idle_after, idle_check));
        assert_eq!(state.mode, Mode::Idle);
        assert_eq!(
            state.next_check,
            start + idle_after + Duration::from_secs(5 * 60)
        );
        assert!(!state.on_no_change(
            start + idle_after + idle_check,
            idle_after,
            idle_check
        ));
        assert_eq!(state.mode, Mode::Idle);
    }

    #[test]
    fn adaptive_wake_on_change_returns_to_active_immediately() {
        let start = Instant::now();
        let idle_after = Duration::from_secs(3600);
        let idle_check = Duration::from_secs(300);
        let mut state = AdaptiveState::new(start);
        assert!(state.on_no_change(start + idle_after, idle_after, idle_check));
        // Change detected at an idle check: wake, eligible to sync
        // immediately (caller bypasses the throttle for this sync).
        let wake_at = start + idle_after + idle_check;
        assert!(state.due(wake_at));
        assert!(state.on_change(wake_at));
        assert_eq!(state.mode, Mode::Active);
        assert_eq!(state.last_change, wake_at);
        assert_eq!(
            state.next_check,
            wake_at + Duration::from_secs(POLL_SECONDS)
        );
    }

    #[test]
    fn adaptive_change_in_active_resets_idle_timer() {
        let start = Instant::now();
        let idle_after = Duration::from_secs(3600);
        let idle_check = Duration::from_secs(300);
        let mut state = AdaptiveState::new(start);
        // Change at +50 min resets the timer; +100 min is only
        // 50 min after that change, so still Active.
        assert!(!state.on_change(start + Duration::from_secs(50 * 60)));
        assert!(!state.on_no_change(
            start + Duration::from_secs(100 * 60),
            idle_after,
            idle_check
        ));
        assert_eq!(state.mode, Mode::Active);
        // 60 min after the change: Idle.
        assert!(state.on_no_change(
            start + Duration::from_secs(110 * 60),
            idle_after,
            idle_check
        ));
    }

    #[test]
    fn adaptive_per_file_independence_and_defaults() {
        let start = Instant::now();
        let (config, errors) = parse_config(
            "[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n",
        );
        assert!(errors.is_empty());
        assert_eq!(config.min_sync_interval, Duration::from_secs(900));
        assert_eq!(config.idle_after, Duration::from_secs(3600));
        // Idle check default is 5 minutes, not 60.
        assert_eq!(config.idle_check_interval, Duration::from_secs(300));

        let mut a = AdaptiveState::new(start);
        let mut b = AdaptiveState::new(start);
        // A goes idle; B keeps changing and stays Active.
        assert!(a.on_no_change(
            start + Duration::from_secs(3600),
            config.idle_after,
            config.idle_check_interval
        ));
        assert!(!b.on_change(start + Duration::from_secs(3600)));
        assert_eq!(a.mode, Mode::Idle);
        assert_eq!(b.mode, Mode::Active);

        // Second-based overrides for testing.
        let (config, _) = parse_config(
            "IdleAfterSeconds=3\nIdleCheckIntervalSeconds=2\nMinSyncIntervalSeconds=3\n\n[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n",
        );
        assert_eq!(config.idle_after, Duration::from_secs(3));
        assert_eq!(config.idle_check_interval, Duration::from_secs(2));
        assert_eq!(config.min_sync_interval, Duration::from_secs(3));
        // User may still choose a 60-minute idle check.
        let (config, _) = parse_config(
            "IdleCheckIntervalMinutes=60\n\n[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n",
        );
        assert_eq!(config.idle_check_interval, Duration::from_secs(3600));
    }

    #[test]
    fn log_rotation_decision_and_filename() {
        assert!(!should_rotate_log(0, LOG_MAX_BYTES));
        assert!(!should_rotate_log(10 * 1024 * 1024, LOG_MAX_BYTES));
        assert!(should_rotate_log(10 * 1024 * 1024 + 1, LOG_MAX_BYTES));
        assert!(should_rotate_log(2001, 2000));
        let when = Local
            .with_ymd_and_hms(2026, 12, 12, 16, 15, 30)
            .single()
            .expect("valid local time");
        assert_eq!(
            rotated_log_zip_name(when),
            "pos-backup-watcher-20261212-161530.log.zip"
        );
        assert!(is_rotated_log_zip_name(
            "pos-backup-watcher-20261212-161530.log.zip"
        ));
        assert!(!is_rotated_log_zip_name("pos-backup-watcher.log.1"));
        assert!(!is_rotated_log_zip_name("BackupA-20261212-161530.zip"));
    }

    #[test]
    fn pacing_calculation() {
        // Unlimited: never sleep.
        assert_eq!(
            pacing_sleep(10_000_000, Duration::ZERO, 0),
            Duration::ZERO
        );
        // 1 MiB at 8 Mbit/s takes ~1.048576s; none elapsed yet.
        let sleep = pacing_sleep(1024 * 1024, Duration::ZERO, 8);
        assert!(sleep > Duration::from_secs(1) && sleep < Duration::from_millis(1100));
        // Already slower than the cap: no sleep.
        assert_eq!(
            pacing_sleep(1024 * 1024, Duration::from_secs(5), 8),
            Duration::ZERO
        );
        // Half the expected time elapsed: sleep about the other half.
        let sleep = pacing_sleep(
            1024 * 1024,
            Duration::from_millis(524),
            8,
        );
        assert!(sleep > Duration::from_millis(500) && sleep < Duration::from_millis(550));
    }

    #[test]
    fn release_version_is_short() {
        assert_eq!(release_version(), "0.1");
    }
}
