#![cfg_attr(windows, windows_subsystem = "windows")]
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

#[cfg(any(windows, test))]
mod wincc;

use chrono::{DateTime, Local};
use sha2::{Digest, Sha256};

const ZIP_PREFIX: &str = "Backup";
const KEEP_LATEST: usize = 10;
/// Default monthly retention: also keep the last version of
/// each of the most recent 12 calendar months (0.6).
const DEFAULT_KEEP_MONTHLY_MONTHS: u64 = 12;
const QUIET_SECONDS: u64 = 15;
const MAX_WAIT_SECONDS: u64 = 600;
const CONFIG_POLL_SECONDS: u64 = 5;
const DEFAULT_CHECK_MINUTES: u64 = 15;
fn parse_check_minutes(text:&str)->Option<u64>{
    let t=text.trim();
    if t.is_empty() || !t.bytes().all(|b|b.is_ascii_digit()){return None}
    t.parse().ok().filter(|v|(1..=1440).contains(v))
}
const CONFIG_FILE_NAME: &str = "pos-backup-watcher.config.txt";
const LOG_FILE_NAME: &str = "pos-backup-watcher.log";
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

fn release_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pair {
    source_file: PathBuf,
    nas_folder: PathBuf,
}

/// Settings-window / picker-dialog language (0.3). Console and
/// log output stay in English so log parsing is stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Lang {
    #[default]
    ZhTw,
    En,
    De,
}

impl Lang {
    fn parse(value: &str) -> Option<Lang> {
        match value.trim() {
            "zh-TW" | "zh-tw" | "zh" => Some(Lang::ZhTw),
            "en" | "en-US" | "en-GB" => Some(Lang::En),
            "de" | "de-DE" => Some(Lang::De),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Lang::ZhTw => "zh-TW",
            Lang::En => "en",
            Lang::De => "de",
        }
    }
}

/// Every localized UI string key; completeness across the three
/// languages is unit-tested.
#[allow(dead_code)]
const UI_KEYS: &[&str] = &[
    "title", "status_querying", "status_installed_cmd", "status_installed",
    "status_not_installed", "btn_install", "btn_uninstall", "btn_verify",
    "btn_reselect", "btn_add", "btn_open_log", "btn_close", "result_initial",
    "installing", "install_ok", "install_fail", "removing", "remove_ok",
    "remove_fail", "verifying", "verify_ok", "verify_fail", "reselect_saved",
    "save_fail", "reselect_cancelled", "add_none", "add_skipped", "add_ok",
    "add_added", "add_cancelled", "add_save_fail", "open_log_ok",
    "open_log_fail", "lang_switched", "picker_files", "picker_add_files",
    "picker_folder_for", "own_skipped", "reselect_none_valid",
    "btn_add_folder", "picker_folders", "nested_skipped", "pairs_count",
    "pairs_list", "resident_running", "alert_title", "alert_sync_failed",
    "alert_config_invalid", "last_failure",
];

/// Localized settings-window / picker string. Templates use {}
/// placeholders filled by the caller.
#[cfg_attr(not(windows), allow(dead_code))]
fn ui_text(lang: Lang, key: &str) -> &'static str {
    match (key, lang) {
        ("title", Lang::ZhTw) => "POS 備份監控設定 {}",
        ("title", Lang::En) => "POS Backup Watcher Settings {}",
        ("title", Lang::De) => "POS Backup Watcher Einstellungen {}",
        ("status_querying", Lang::ZhTw) => "開機自動啟動狀態查詢中…",
        ("status_querying", Lang::En) => "Checking autostart status…",
        ("status_querying", Lang::De) => "Autostart-Status wird geprüft…",
        ("status_installed_cmd", Lang::ZhTw) => "開機自動啟動：已安裝\r\n排程工作：{}\r\n執行檔：{} --background",
        ("status_installed_cmd", Lang::En) => "Autostart at logon: installed\r\nScheduled task: {}\r\nExecutable: {} --background",
        ("status_installed_cmd", Lang::De) => "Autostart bei Anmeldung: installiert\r\nGeplante Aufgabe: {}\r\nProgramm: {} --background",
        ("status_installed", Lang::ZhTw) => "開機自動啟動：已安裝\r\n排程工作：{}",
        ("status_installed", Lang::En) => "Autostart at logon: installed\r\nScheduled task: {}",
        ("status_installed", Lang::De) => "Autostart bei Anmeldung: installiert\r\nGeplante Aufgabe: {}",
        ("status_not_installed", Lang::ZhTw) => "開機自動啟動：未安裝\r\n排程工作：{}（尚不存在）",
        ("status_not_installed", Lang::En) => "Autostart at logon: not installed\r\nScheduled task: {} (does not exist yet)",
        ("status_not_installed", Lang::De) => "Autostart bei Anmeldung: nicht installiert\r\nGeplante Aufgabe: {} (existiert noch nicht)",
        ("btn_install", Lang::ZhTw) => "安裝開機自動啟動",
        ("btn_install", Lang::En) => "Install POS task",
        ("btn_install", Lang::De) => "POS-Autostart",
        ("btn_uninstall", Lang::ZhTw) => "移除自動啟動",
        ("btn_uninstall", Lang::En) => "Remove POS autostart",
        ("btn_uninstall", Lang::De) => "Autostart löschen",
        ("btn_verify", Lang::ZhTw) => "測試 POS 排程",
        ("btn_verify", Lang::En) => "Test POS task",
        ("btn_verify", Lang::De) => "POS-Aufgabe testen",
        ("btn_reselect", Lang::ZhTw) => "重新選擇備份檔與資料夾",
        ("btn_reselect", Lang::En) => "Re-select backup files and folders",
        ("btn_reselect", Lang::De) => "Sicherungsdateien und Ordner neu auswählen",
        ("btn_add", Lang::ZhTw) => "新增一組備份檔與資料夾",
        ("btn_add", Lang::En) => "Add a backup file and folder",
        ("btn_add", Lang::De) => "Sicherungsdatei und Ordner hinzufügen",
        ("btn_open_log", Lang::ZhTw) => "開啟 log 資料夾",
        ("btn_open_log", Lang::En) => "Open log folder",
        ("btn_open_log", Lang::De) => "Log-Ordner öffnen",
        ("btn_close", Lang::ZhTw) => "關閉",
        ("btn_close", Lang::En) => "Close",
        ("btn_close", Lang::De) => "Schließen",
        ("result_initial", Lang::ZhTw) => "按「安裝開機自動啟動」後，登入 Windows 即自動常駐監控備份。\r\n按「測試排程」可立即驗證排程定義並試跑一次。\r\n不同資料夾的檔案可用「新增一組備份檔與資料夾」逐組加入，不會覆蓋既有設定。\r\n關閉此視窗即開始監控備份。",
        ("result_initial", Lang::En) => "After installing autostart, backup monitoring runs resident from Windows logon.\r\nUse \"Test schedule\" to verify the task definition and test-run it once.\r\nFiles in different folders can be added group by group with \"Add a backup file and folder\" without replacing existing settings.\r\nClose this window to start watching.",
        ("result_initial", Lang::De) => "Nach der Autostart-Installation läuft die Sicherungsüberwachung ab der Windows-Anmeldung resident.\r\nMit \"Zeitplan testen\" wird die Aufgabe geprüft und einmal testweise ausgeführt.\r\nDateien in verschiedenen Ordnern können mit \"Sicherungsdatei und Ordner hinzufügen\" gruppenweise ergänzt werden, ohne vorhandene Einstellungen zu ersetzen.\r\nFenster schließen, um die Überwachung zu starten.",
        ("installing", Lang::ZhTw) => "安裝中…",
        ("installing", Lang::En) => "Installing…",
        ("installing", Lang::De) => "Installation läuft…",
        ("install_ok", Lang::ZhTw) => "安裝完成：下次登入 Windows 時，備份監控會自動在背景常駐執行。\r\n建議按「測試排程」確認排程可運行。",
        ("install_ok", Lang::En) => "Installed: at the next Windows logon, backup monitoring will run resident in the background.\r\nUse \"Test schedule\" to confirm the schedule works.",
        ("install_ok", Lang::De) => "Installiert: Bei der nächsten Windows-Anmeldung läuft die Sicherungsüberwachung resident im Hintergrund.\r\nBitte mit \"Zeitplan testen\" prüfen.",
        ("install_fail", Lang::ZhTw) => "安裝失敗：詳細原因已寫入 log，請開啟 log 資料夾查看。",
        ("install_fail", Lang::En) => "Install failed: details were written to the log; open the log folder to check.",
        ("install_fail", Lang::De) => "Installation fehlgeschlagen: Details stehen im Log; bitte Log-Ordner öffnen.",
        ("removing", Lang::ZhTw) => "移除中…",
        ("removing", Lang::En) => "Removing…",
        ("removing", Lang::De) => "Entfernung läuft…",
        ("remove_ok", Lang::ZhTw) => "已移除開機自動啟動（或原本就未安裝）。設定、log 與備份皆未更動。",
        ("remove_ok", Lang::En) => "Autostart removed (or it was not installed). Settings, log, and backups were not changed.",
        ("remove_ok", Lang::De) => "Autostart entfernt (oder er war nicht installiert). Einstellungen, Log und Sicherungen wurden nicht verändert.",
        ("remove_fail", Lang::ZhTw) => "移除失敗：詳細原因已寫入 log，請開啟 log 資料夾查看。",
        ("remove_fail", Lang::En) => "Removal failed: details were written to the log; open the log folder to check.",
        ("remove_fail", Lang::De) => "Entfernung fehlgeschlagen: Details stehen im Log; bitte Log-Ordner öffnen.",
        ("verifying", Lang::ZhTw) => "測試排程中：檢查排程定義並試跑一次，可能需要數十秒…",
        ("verifying", Lang::En) => "Testing schedule: checking the task definition and test-running it once; this may take tens of seconds…",
        ("verifying", Lang::De) => "Zeitplan wird getestet: Aufgabe wird geprüft und einmal testweise ausgeführt; das kann einige zehn Sekunden dauern…",
        ("verify_ok", Lang::ZhTw) => "\r\n\r\n結論：排程可運行。",
        ("verify_ok", Lang::En) => "\r\n\r\nConclusion: the schedule works.",
        ("verify_ok", Lang::De) => "\r\n\r\nErgebnis: Der Zeitplan funktioniert.",
        ("verify_fail", Lang::ZhTw) => "\r\n\r\n結論：排程驗證未通過，請依上方 FAIL 項目處理。",
        ("verify_fail", Lang::En) => "\r\n\r\nConclusion: schedule verification failed; see the FAIL items above.",
        ("verify_fail", Lang::De) => "\r\n\r\nErgebnis: Zeitplanprüfung fehlgeschlagen; siehe FAIL-Punkte oben.",
        ("reselect_saved", Lang::ZhTw) => "設定已儲存。若監控程式正在背景常駐，數秒內即自動套用新設定，不需重新啟動。",
        ("reselect_saved", Lang::En) => "Settings saved. If the watcher is resident in the background, it picks up the new settings within a few seconds; no restart needed.",
        ("reselect_saved", Lang::De) => "Einstellungen gespeichert. Läuft die Überwachung resident im Hintergrund, übernimmt sie die neuen Einstellungen innerhalb weniger Sekunden; kein Neustart nötig.",
        ("save_fail", Lang::ZhTw) => "設定儲存失敗，詳細原因已寫入 log。",
        ("save_fail", Lang::En) => "Failed to save settings; details were written to the log.",
        ("save_fail", Lang::De) => "Einstellungen konnten nicht gespeichert werden; Details stehen im Log.",
        ("reselect_cancelled", Lang::ZhTw) => "已取消重新選擇，設定未更動。",
        ("reselect_cancelled", Lang::En) => "Re-selection cancelled; settings unchanged.",
        ("reselect_cancelled", Lang::De) => "Neuauswahl abgebrochen; Einstellungen unverändert.",
        ("reselect_none_valid", Lang::ZhTw) => "未儲存：所選檔案皆不可監控，設定未更動。",
        ("reselect_none_valid", Lang::En) => "Not saved: none of the selected files can be monitored; settings unchanged.",
        ("reselect_none_valid", Lang::De) => "Nicht gespeichert: Keine der ausgewählten Dateien kann überwacht werden; Einstellungen unverändert.",
        ("add_none", Lang::ZhTw) => "未新增任何一組，設定未更動。",
        ("add_none", Lang::En) => "Nothing added; settings unchanged.",
        ("add_none", Lang::De) => "Nichts hinzugefügt; Einstellungen unverändert.",
        ("add_skipped", Lang::ZhTw) => "已略過（已設定）：{}",
        ("add_skipped", Lang::En) => "Skipped (already configured): {}",
        ("add_skipped", Lang::De) => "Übersprungen (bereits konfiguriert): {}",
        ("add_ok", Lang::ZhTw) => "已新增 {} 組備份檔與資料夾，設定已儲存。若監控程式正在背景常駐，數秒內即自動套用並開始監控新組別，不需重新啟動。",
        ("add_ok", Lang::En) => "Added {} backup file/folder pair(s); settings saved. If the watcher is resident in the background, it picks up the new pairs within a few seconds and starts watching them; no restart needed.",
        ("add_ok", Lang::De) => "{} Sicherungsdatei/Ordner-Paar(e) hinzugefügt; Einstellungen gespeichert. Läuft die Überwachung resident im Hintergrund, übernimmt sie die neuen Paare innerhalb weniger Sekunden und überwacht sie; kein Neustart nötig.",
        ("add_added", Lang::ZhTw) => "新增：{} -> {}",
        ("add_added", Lang::En) => "Added: {} -> {}",
        ("add_added", Lang::De) => "Hinzugefügt: {} -> {}",
        ("add_cancelled", Lang::ZhTw) => "已取消新增，設定未更動。",
        ("add_cancelled", Lang::En) => "Add cancelled; settings unchanged.",
        ("add_cancelled", Lang::De) => "Hinzufügen abgebrochen; Einstellungen unverändert.",
        ("add_save_fail", Lang::ZhTw) => "設定儲存失敗，原設定未更動，詳細原因已寫入 log。",
        ("add_save_fail", Lang::En) => "Failed to save settings; original settings unchanged. Details were written to the log.",
        ("add_save_fail", Lang::De) => "Einstellungen konnten nicht gespeichert werden; ursprüngliche Einstellungen unverändert. Details stehen im Log.",
        ("open_log_ok", Lang::ZhTw) => "已開啟 log 資料夾。",
        ("open_log_ok", Lang::En) => "Log folder opened.",
        ("open_log_ok", Lang::De) => "Log-Ordner geöffnet.",
        ("open_log_fail", Lang::ZhTw) => "開啟 log 資料夾失敗，詳細原因已寫入 log。",
        ("open_log_fail", Lang::En) => "Failed to open the log folder; details were written to the log.",
        ("open_log_fail", Lang::De) => "Log-Ordner konnte nicht geöffnet werden; Details stehen im Log.",
        ("lang_switched", Lang::ZhTw) => "語言已切換為繁體中文，設定已儲存。",
        ("lang_switched", Lang::En) => "Language switched to English; settings saved.",
        ("lang_switched", Lang::De) => "Sprache auf Deutsch umgestellt; Einstellungen gespeichert.",
        ("picker_files", Lang::ZhTw) => "選擇備份檔（任何檔案類型，Ctrl/Shift 點選多個）",
        ("picker_files", Lang::En) => "Select backup file(s), any file type - Ctrl/Shift click for multiple",
        ("picker_files", Lang::De) => "Sicherungsdatei(en) auswählen, beliebiger Dateityp - Strg/Umschalt-Klick für mehrere",
        ("picker_add_files", Lang::ZhTw) => "選擇要新增的備份檔（任何檔案類型，Ctrl/Shift 點選多個）",
        ("picker_add_files", Lang::En) => "Select additional backup file(s) to add, any file type - Ctrl/Shift click for multiple",
        ("picker_add_files", Lang::De) => "Weitere Sicherungsdatei(en) zum Hinzufügen auswählen, beliebiger Dateityp - Strg/Umschalt-Klick für mehrere",
        ("picker_folder_for", Lang::ZhTw) => "選擇 {} 的 NAS 資料夾",
        ("picker_folder_for", Lang::En) => "Select the NAS folder for {}",
        ("picker_folder_for", Lang::De) => "NAS-Ordner für {} auswählen",
        ("own_skipped", Lang::ZhTw) => "已略過（不可監控本程式自己的 log／設定檔／執行檔，會造成備份迴圈）：{}",
        ("own_skipped", Lang::En) => "Skipped (the program's own log/config/executable cannot be monitored; it would cause a backup loop): {}",
        ("own_skipped", Lang::De) => "Übersprungen (eigenes Log/Konfiguration/Programm kann nicht überwacht werden; das würde eine Sicherungsschleife verursachen): {}",
        ("btn_add_folder", Lang::ZhTw) => "新增資料夾備份",
        ("btn_add_folder", Lang::En) => "Add a folder backup",
        ("btn_add_folder", Lang::De) => "Ordnersicherung hinzufügen",
        ("picker_folders", Lang::ZhTw) => "選擇要備份的資料夾（可多選）",
        ("picker_folders", Lang::En) => "Select folder(s) to back up",
        ("picker_folders", Lang::De) => "Zu sichernde Ordner auswählen",
        ("nested_skipped", Lang::ZhTw) => "已略過（目的地不可在來源資料夾內、來源也不可在目的地內，會備份到自己的輸出）：{} -> {}",
        ("nested_skipped", Lang::En) => "Skipped (destination must not be inside the source folder, nor the source inside the destination; it would back up its own output): {} -> {}",
        ("nested_skipped", Lang::De) => "Übersprungen (Ziel darf nicht im Quellordner liegen und Quelle nicht im Ziel; sonst würde die eigene Ausgabe gesichert): {} -> {}",
        ("pairs_count", Lang::ZhTw) => "已設定 {} 組備份",
        ("pairs_count", Lang::En) => "{} backup pair(s) configured",
        ("pairs_count", Lang::De) => "{} Sicherungspaar(e) konfiguriert",
        ("pairs_list", Lang::ZhTw) => "目前設定的備份（關閉此視窗即開始監控）：",
        ("pairs_list", Lang::En) => "Configured backups (close this window to start watching):",
        ("pairs_list", Lang::De) => "Konfigurierte Sicherungen (Fenster schließen, um die Überwachung zu starten):",
        ("alert_title", Lang::ZhTw) => "POS 備份監控：備份失敗警告",
        ("alert_title", Lang::En) => "POS Backup Watcher: backup failure",
        ("alert_title", Lang::De) => "POS Backup Watcher: Sicherungsfehler",
        ("alert_sync_failed", Lang::ZhTw) => "備份失敗（重試後仍失敗）：\n來源：{}\n目的地：{}\n錯誤：{}\n\n詳細紀錄見 log 檔。程式會繼續重試，成功後不再警告。",
        ("alert_sync_failed", Lang::En) => "Backup failed (still failing after retries):\nSource: {}\nDestination: {}\nError: {}\n\nSee the log file for details. The watcher keeps retrying and stops warning after a success.",
        ("alert_sync_failed", Lang::De) => "Sicherung fehlgeschlagen (auch nach Wiederholungen):\nQuelle: {}\nZiel: {}\nFehler: {}\n\nDetails stehen im Log. Die Überwachung versucht es weiter und warnt nach Erfolg nicht mehr.",
        ("alert_config_invalid", Lang::ZhTw) => "設定檔重載失敗，繼續使用先前設定：\n{}\n\n請修正設定檔；修正後會自動套用。",
        ("alert_config_invalid", Lang::En) => "Config reload failed; keeping the previous configuration:\n{}\n\nPlease fix the config file; it applies automatically once valid.",
        ("alert_config_invalid", Lang::De) => "Konfiguration konnte nicht neu geladen werden; vorherige Einstellungen bleiben aktiv:\n{}\n\nBitte Konfigurationsdatei korrigieren; sie wird dann automatisch übernommen.",
        ("last_failure", Lang::ZhTw) => "最近失敗：{}",
        ("last_failure", Lang::En) => "Last failure: {}",
        ("last_failure", Lang::De) => "Letzter Fehler: {}",
        ("resident_running", Lang::ZhTw) => "注意：監控程式已在背景常駐執行。此視窗可新增／修改設定，關閉後不會啟動第二份監控；常駐程式會在數秒內自動套用新設定，不需重新啟動。",
        ("resident_running", Lang::En) => "Note: the watcher is already resident in the background. You can add/change settings here; closing this window will not start a second watcher. The resident instance picks up new settings within a few seconds; no restart needed.",
        ("resident_running", Lang::De) => "Hinweis: Die Überwachung läuft bereits resident im Hintergrund. Einstellungen können hier ergänzt/geändert werden; beim Schließen wird keine zweite Überwachung gestartet. Die residente Instanz übernimmt neue Einstellungen innerhalb weniger Sekunden; kein Neustart nötig.",
        _ => "",
    }
}

/// Configuration is a list of independent (source file, its own
/// destination folder) pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    pairs: Vec<Pair>,
    pos_check_minutes: u64,
    /// Minimum interval between syncs of the same file.
    /// Default 15 minutes; zero means no throttle.
    min_sync_interval: Duration,
    /// Enter Idle after this long with no detected change.
    /// Legacy compatibility only; fixed source cadence ignores this key.
    idle_after: Duration,
    /// Legacy compatibility only; fixed source cadence ignores this key.
    idle_check_interval: Duration,
    /// Rotate the log into a timestamped ZIP above this size.
    /// Default 10 MB (LogRotateMB; LogRotateBytes test override).
    log_rotate_bytes: u64,
    /// NAS copy bandwidth cap in Mbit/s; 0 = unlimited.
    max_bandwidth_mbps: u64,
    /// Re-read the ZIP from the NAS to verify its hash (doubles
    /// read traffic). Default false: size check only.
    verify_nas_hash: bool,
    /// Settings-window / picker language. Default zh-TW.
    language: Lang,
    /// Monthly retention (0.6): in addition to the latest 10
    /// versions, keep the last (newest) version of each of the
    /// most recent this-many calendar months, by the timestamp
    /// embedded in the ZIP filename. Default 12; 0 disables.
    keep_monthly_months: u64,
    /// Visible failure alert popup (0.6). Default true.
    alert_on_failure: bool,
    /// Minimum minutes between repeat alerts for the same
    /// failing pair. Default 60; 0 = alert on every failure.
    alert_repeat_minutes: u64,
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
    let mut pos_check_minutes=DEFAULT_CHECK_MINUTES;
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
    let mut language: Lang = Lang::ZhTw;
    let mut keep_monthly_months: u64 = DEFAULT_KEEP_MONTHLY_MONTHS;
    let mut alert_on_failure: bool = true;
    let mut alert_repeat_minutes: u64 = 60;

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
            "PosCheckMinutes" => match parse_check_minutes(value) {
                Some(v)=>pos_check_minutes=v,
                None=>errors.push("Invalid PosCheckMinutes; enter 1–1440".into())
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
            "KeepMonthlyMonths" => match value.parse::<u64>() {
                Ok(v) => keep_monthly_months = v,
                Err(_) => errors.push(format!(
                    "Invalid KeepMonthlyMonths value: {} (using {})",
                    value, DEFAULT_KEEP_MONTHLY_MONTHS
                )),
            },
            "AlertOnFailure" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => alert_on_failure = true,
                "false" | "0" | "no" => alert_on_failure = false,
                _ => errors.push(format!("Invalid AlertOnFailure value: {}", value)),
            },
            "AlertRepeatMinutes" => match value.parse::<u64>() {
                Ok(v) => alert_repeat_minutes = v,
                Err(_) => errors.push(format!(
                    "Invalid AlertRepeatMinutes value: {} (using 60)",
                    value
                )),
            },
            "Language" => match Lang::parse(value) {
                Some(parsed) => language = parsed,
                None => errors.push(format!(
                    "Invalid Language value: {} (using zh-TW)",
                    value
                )),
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
            pos_check_minutes,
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
            language,
            keep_monthly_months,
            alert_on_failure,
            alert_repeat_minutes,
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
    out.push_str(&format!("PosCheckMinutes={}\n",config.pos_check_minutes));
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
        "MaxBandwidthMbps={}\nVerifyNasHash={}\nLanguage={}\nKeepMonthlyMonths={}\nAlertOnFailure={}\nAlertRepeatMinutes={}\n\n",
        config.max_bandwidth_mbps,
        config.verify_nas_hash,
        config.language.as_str(),
        config.keep_monthly_months,
        config.alert_on_failure,
        config.alert_repeat_minutes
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

/// Configuration with default global keys and no pairs; used as
/// the base when appending with no prior config file.
fn default_config() -> Config {
    Config {
        pairs: Vec::new(),
        pos_check_minutes:DEFAULT_CHECK_MINUTES,
        min_sync_interval: Duration::from_secs(15 * 60),
        idle_after: Duration::from_secs(60 * 60),
        idle_check_interval: Duration::from_secs(5 * 60),
        log_rotate_bytes: LOG_MAX_BYTES,
        max_bandwidth_mbps: 0,
        verify_nas_hash: false,
        language: Lang::ZhTw,
        keep_monthly_months: DEFAULT_KEEP_MONTHLY_MONTHS,
        alert_on_failure: true,
        alert_repeat_minutes: 60,
    }
}

/// Comparison key for duplicate source detection: separators are
/// unified and trailing separators dropped; on Windows paths are
/// case-insensitive, so the key is lower-cased there.
#[cfg_attr(not(windows), allow(dead_code))]
fn source_path_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    let key = if trimmed.is_empty() { text.as_str() } else { trimmed };
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key.to_string()
    }
}

/// Normalised comparison key for the self-monitoring guard:
/// canonicalised where possible (resolving mapped drives / UNC
/// aliases), extended-length prefixes stripped, separators
/// unified, case-insensitive.
fn normalized_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let mut text = resolved.to_string_lossy().replace('\\', "/");
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        text = format!("//{}", rest);
    } else if let Some(rest) = text.strip_prefix("//?/") {
        text = rest.to_string();
    }
    text.trim_end_matches('/').to_lowercase()
}

/// The program's own files, which must never be monitored:
/// syncing the log writes the log, which changes the log, which
/// re-syncs forever (feedback loop seen on a real device).
fn own_files(dir: &Path, config_path: &Path) -> Vec<PathBuf> {
    let mut files = vec![dir.join(LOG_FILE_NAME), config_path.to_path_buf(), dir.join("WinCC-Backup")];
    if let Ok(exe) = std::env::current_exe() {
        files.push(exe);
    }
    files
}

fn is_own_file(path: &Path, own: &[PathBuf]) -> bool {
    let key = normalized_path_key(path);
    own.iter().any(|own_path| {
        let n=normalized_path_key(own_path);
        n == key || (own_path.file_name().and_then(|n|n.to_str()) == Some("WinCC-Backup") && key.starts_with(&(n + "/")))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
struct AppendOutcome {
    config: Config,
    added: Vec<Pair>,
    skipped_duplicates: Vec<PathBuf>,
    skipped_own: Vec<PathBuf>,
    skipped_nested: Vec<(PathBuf, PathBuf)>,
}

/// Append new pairs to the existing configuration (append mode,
/// 0.3): existing pairs keep their order and every global key is
/// preserved; a new pair whose source file is already configured
/// (or repeated within the new selection) is skipped and
/// reported, never duplicated. With no prior config this behaves
/// like initial configuration with default global keys. ZIP
/// prefix disambiguation is computed over old + new pairs by
/// format_config/assign_prefixes, so a same-stem file added later
/// gets the next -2/-3 suffix.
#[cfg_attr(not(windows), allow(dead_code))]
fn append_pairs(existing: Option<&Config>, new_pairs: Vec<Pair>) -> AppendOutcome {
    let mut config = existing.cloned().unwrap_or_else(default_config);
    let mut seen: Vec<String> = config
        .pairs
        .iter()
        .map(|pair| source_path_key(&pair.source_file))
        .collect();
    let mut added: Vec<Pair> = Vec::new();
    let mut skipped_duplicates: Vec<PathBuf> = Vec::new();
    for pair in new_pairs {
        let key = source_path_key(&pair.source_file);
        if seen.contains(&key) {
            skipped_duplicates.push(pair.source_file);
            continue;
        }
        seen.push(key);
        config.pairs.push(pair.clone());
        added.push(pair);
    }
    AppendOutcome {
        config,
        added,
        skipped_duplicates,
        skipped_own: Vec::new(),
        skipped_nested: Vec::new(),
    }
}

/// Write the config via a temp file in the same folder, then
/// rename over the destination, so a failed write never leaves a
/// truncated config. Windows rename does not overwrite, so the
/// old file is first moved aside and restored if the rename of
/// the new file fails.
fn save_config_atomic(config_path: &Path, config: &Config) -> io::Result<()> {
    let file_name = config_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| CONFIG_FILE_NAME.to_string());
    let temp_path = config_path.with_file_name(format!(
        "{}.tmp-{}",
        file_name,
        std::process::id()
    ));
    fs::write(&temp_path, format_config(config))?;
    if !config_path.exists() {
        return fs::rename(&temp_path, config_path).inspect_err(|_| {
            let _ = fs::remove_file(&temp_path);
        });
    }
    let backup_path = config_path.with_file_name(format!(
        "{}.bak-{}",
        file_name,
        std::process::id()
    ));
    let _ = fs::remove_file(&backup_path);
    fs::rename(config_path, &backup_path).inspect_err(|_| {
        let _ = fs::remove_file(&temp_path);
    })?;
    match fs::rename(&temp_path, config_path) {
        Ok(()) => {
            let _ = fs::remove_file(&backup_path);
            Ok(())
        }
        Err(e) => {
            let _ = fs::rename(&backup_path, config_path);
            let _ = fs::remove_file(&temp_path);
            Err(e)
        }
    }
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
        // Folder sources keep their full folder name as prefix;
        // file sources use the stem.
        let stem = if source.is_dir() {
            source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| file_stem_str(source))
        } else {
            file_stem_str(source)
        };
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

/// Calendar month (year, month) of the timestamp embedded in a
/// backup ZIP name `<prefix>-YYYYMMDD-HHMMSS.zip`, or None when
/// the timestamp is not a plausible date/time. The filename
/// timestamp is used, never file mtime: SMB copies can change
/// mtime, the name cannot drift.
fn backup_name_month(prefix: &str, name: &str) -> Option<(i64, u32)> {
    if !is_backup_zip_name(prefix, name) {
        return None;
    }
    let rest = name
        .strip_prefix(prefix)?
        .strip_prefix('-')?
        .strip_suffix(".zip")?;
    let num = |range: std::ops::Range<usize>| rest.get(range)?.parse::<u32>().ok();
    let year = num(0..4)? as i64;
    let month = num(4..6)?;
    let day = num(6..8)?;
    let hour = num(9..11)?;
    let minute = num(11..13)?;
    let second = num(13..15)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some((year, month))
}

/// Month index for arithmetic across year boundaries.
fn month_index(year: i64, month: u32) -> i64 {
    year * 12 + (month as i64 - 1)
}

/// Retention plan (0.6): keep the newest `keep` versions overall
/// PLUS, for each of the most recent `monthly_months` calendar
/// months ending at `current` (year, month), the last (newest)
/// version whose filename timestamp falls in that month. A
/// version kept by either rule survives. Returns (names to
/// delete, how many monthly representatives were saved beyond
/// the latest-`keep` rule). Names sort chronologically because
/// the timestamp is YYYYMMDD-HHMMSS. Unparseable timestamps are
/// never monthly-kept; they follow the latest-`keep` rule only.
fn retention_plan(
    prefix: &str,
    names: &[String],
    keep: usize,
    monthly_months: u64,
    current: (i64, u32),
) -> (Vec<String>, usize) {
    let mut sorted: Vec<String> = names.to_vec();
    sorted.sort_by(|a, b| b.cmp(a)); // newest first
    let mut kept: Vec<bool> = vec![false; sorted.len()];
    for slot in kept.iter_mut().take(keep) {
        *slot = true;
    }
    let mut monthly_saved = 0usize;
    if monthly_months > 0 {
        let current_idx = month_index(current.0, current.1);
        let oldest_idx = current_idx - (monthly_months.min(i64::MAX as u64) as i64) + 1;
        let mut represented: Vec<i64> = Vec::new();
        // Newest first, so the first name seen per month is that
        // month's last version.
        for (i, name) in sorted.iter().enumerate() {
            if let Some((year, month)) = backup_name_month(prefix, name) {
                let idx = month_index(year, month);
                if idx >= oldest_idx && idx <= current_idx && !represented.contains(&idx) {
                    represented.push(idx);
                    if !kept[i] {
                        kept[i] = true;
                        monthly_saved += 1;
                    }
                }
            }
        }
    }
    let delete = sorted
        .into_iter()
        .zip(kept.iter())
        .filter(|(_, k)| !**k)
        .map(|(name, _)| name)
        .collect();
    (delete, monthly_saved)
}

/// Latest-`keep`-only retention (monthly retention disabled).
#[cfg(test)]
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

/// A scan deadline advances only after a due scan is admitted. A slow
/// or suspended workstation never runs a burst of missed scans.
fn take_pos_scan(next: &mut Instant, now: Instant, minutes:u64) -> bool {
    if now < *next { return false; }
    *next=now+Duration::from_secs(minutes*60);
    true
}

/// Failure alert state for one pair (0.6): alert on the first
/// ultimate failure, then at most once per repeat window while
/// it keeps failing; a success resets it (recovery is logged,
/// no popup). Pure decision logic for unit tests.
#[derive(Debug, Clone, Default)]
struct FailureTracker {
    failing: bool,
    last_alert: Option<Instant>,
    last_failure: Option<(String, String)>, // (local time, error)
}

impl FailureTracker {
    /// Record an ultimate failure; returns true when a visible
    /// alert should be shown now.
    fn on_failure(
        &mut self,
        now: Instant,
        time_text: &str,
        error: &str,
        enabled: bool,
        repeat: Duration,
    ) -> bool {
        let first = !self.failing;
        self.failing = true;
        self.last_failure = Some((time_text.to_string(), error.to_string()));
        if !enabled {
            return false;
        }
        let due = first
            || repeat.is_zero()
            || match self.last_alert {
                None => true,
                Some(last) => now.saturating_duration_since(last) >= repeat,
            };
        if due {
            self.last_alert = Some(now);
        }
        due
    }

    /// Record a success; returns true when this is a recovery
    /// from a previously failing state.
    fn on_success(&mut self) -> bool {
        let recovered = self.failing;
        self.failing = false;
        self.last_alert = None;
        self.last_failure = None;
        recovered
    }
}

/// Last ultimate sync error, set by sync_one_file_inner failure
/// paths so callers can alert with a summary while the full
/// detail stays in the log.
static LAST_SYNC_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn record_sync_error(error: &str) {
    if let Ok(mut slot) = LAST_SYNC_ERROR.lock() {
        *slot = Some(error.to_string());
    }
}

fn take_sync_error() -> String {
    LAST_SYNC_ERROR
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .unwrap_or_else(|| "sync failed (see log)".to_string())
}

const LAST_FAILURE_FILE_NAME: &str = "pos-backup-watcher.last-failure.txt";

/// Persist the last failure summary next to the exe so the
/// settings window (possibly a second process while the
/// resident instance runs) can show it. First line is the pair
/// source path, second line the human summary.
fn write_last_failure(dir: &Path, source: &Path, summary: &str) {
    let _ = fs::write(
        dir.join(LAST_FAILURE_FILE_NAME),
        format!("{}\n{}\n", source.display(), summary),
    );
}

fn clear_last_failure(dir: &Path, source: &Path) {
    let path = dir.join(LAST_FAILURE_FILE_NAME);
    if let Ok(text) = fs::read_to_string(&path) {
        if text.lines().next() == Some(source.display().to_string().as_str()) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn read_last_failure(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(LAST_FAILURE_FILE_NAME)).ok()?;
    text.lines().nth(1).map(|line| line.to_string())
}

/// Show a non-blocking failure alert. Windows: MessageBoxW on a
/// detached thread from the resident user session, at most one
/// alert dialog open at a time (further alerts while one is
/// open are logged by the caller path and not stacked).
/// Non-Windows: log only.
fn show_failure_alert(logger: &Logger, lang: Lang, body: &str) {
    logger.log(&format!("Failure alert shown: {}", body.replace('\n', " | ")));
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static ALERT_OPEN: AtomicBool = AtomicBool::new(false);
        if ALERT_OPEN.swap(true, Ordering::SeqCst) {
            logger.log("Failure alert skipped: a previous alert dialog is still open.");
            return;
        }
        let title = ui_text(lang, "alert_title").to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            use std::os::windows::ffi::OsStrExt;
            fn wide(text: &str) -> Vec<u16> {
                std::ffi::OsStr::new(text)
                    .encode_wide()
                    .chain([0])
                    .collect()
            }
            // SAFETY: standard MessageBoxW with owned wide
            // strings that outlive the call; null owner window.
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                    std::ptr::null_mut(),
                    wide(&body).as_ptr(),
                    wide(&title).as_ptr(),
                    windows_sys::Win32::UI::WindowsAndMessaging::MB_OK
                        | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONWARNING
                        | windows_sys::Win32::UI::WindowsAndMessaging::MB_TOPMOST
                        | windows_sys::Win32::UI::WindowsAndMessaging::MB_SETFOREGROUND,
                );
            }
            ALERT_OPEN.store(false, Ordering::SeqCst);
        });
    }
    #[cfg(not(windows))]
    {
        let _ = lang;
    }
}

/// Apply alert/recovery bookkeeping after one sync attempt of a
/// pair: visible alert on ultimate failure (throttled), recovery
/// log + failure-summary clear on success after failure.
fn note_sync_result(
    logger: &Logger,
    dir: &Path,
    config: &Config,
    pair: &Pair,
    tracker: &mut FailureTracker,
    ok: bool,
) {
    if ok {
        if tracker.on_success() {
            logger.log(&format!(
                "[{}] Recovered: sync succeeded again after previous failure(s).",
                pair.source_file.display()
            ));
            clear_last_failure(dir, &pair.source_file);
        }
        return;
    }
    let error = take_sync_error();
    let time_text = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let summary = format!(
        "{} {} -> {}: {}",
        time_text,
        pair.source_file.display(),
        pair.nas_folder.display(),
        error
    );
    write_last_failure(dir, &pair.source_file, &summary);
    let alert = tracker.on_failure(
        Instant::now(),
        &time_text,
        &error,
        config.alert_on_failure,
        Duration::from_secs(config.alert_repeat_minutes.saturating_mul(60)),
    );
    if alert {
        let body = ui_text(config.language, "alert_sync_failed")
            .replacen("{}", &pair.source_file.display().to_string(), 1)
            .replacen("{}", &pair.nas_folder.display().to_string(), 1)
            .replacen("{}", &error, 1);
        show_failure_alert(logger, config.language, &body);
    }
}

/// Per-pair watch state, kept across config hot-reloads for
/// unchanged pairs so throttle clocks, pending schedules, and
/// idle state survive a reload (0.5).
#[derive(Debug, Clone)]
struct PairState {
    last_seen: Option<Signature>,
    last_sync: Option<Instant>,
    pending: bool,
    missing_reported: bool,
    next_check: Instant,
    alerts: FailureTracker,
}

impl PairState {
    fn fresh(now: Instant) -> Self {
        PairState {
            last_seen: None,
            last_sync: None,
            pending: false,
            missing_reported: false,
            next_check: now,
            alerts: FailureTracker::default(),
        }
    }
}

/// One watched pair plus its ZIP prefix and state.
#[derive(Debug, Clone)]
struct WatchPair {
    pair: Pair,
    prefix: String,
    state: PairState,
    /// Added by hot-reload (or startup): sync promptly once,
    /// respecting the stability wait, then start its throttle
    /// clock from that sync.
    needs_initial_sync: bool,
}

struct ReloadOutcome {
    watch: Vec<WatchPair>,
    added: Vec<Pair>,
    removed: Vec<Pair>,
    changed: Vec<Pair>,
}

fn pair_identity(pair: &Pair) -> (String, String) {
    (
        source_path_key(&pair.source_file),
        source_path_key(&pair.nas_folder),
    )
}

/// Merge a reloaded pair list into the running watch list (0.5
/// hot-reload diff). Exact (source, destination) matches keep
/// their full state; a same-source pair with a new destination
/// keeps its state and is scheduled for a prompt sync to the new
/// destination; new sources start fresh with an initial sync;
/// pairs no longer configured are dropped (pending syncs
/// cancelled with them). ZIP prefixes are recomputed over the
/// new list so retention names stay collision-free.
fn merge_reloaded_pairs(
    old: Vec<WatchPair>,
    new_pairs: &[Pair],
    now: Instant,
) -> ReloadOutcome {
    let sources: Vec<PathBuf> = new_pairs.iter().map(|p| p.source_file.clone()).collect();
    let prefixes = assign_prefixes(&sources);
    let mut remaining = old;
    let mut watch: Vec<WatchPair> = Vec::new();
    let mut added: Vec<Pair> = Vec::new();
    let mut changed: Vec<Pair> = Vec::new();
    for (pair, prefix) in new_pairs.iter().zip(prefixes.iter()) {
        let identity = pair_identity(pair);
        if let Some(pos) = remaining
            .iter()
            .position(|w| pair_identity(&w.pair) == identity)
        {
            let mut kept = remaining.remove(pos);
            kept.pair = pair.clone();
            kept.prefix = prefix.clone();
            watch.push(kept);
            continue;
        }
        let source_key = source_path_key(&pair.source_file);
        if let Some(pos) = remaining
            .iter()
            .position(|w| source_path_key(&w.pair.source_file) == source_key)
        {
            let mut kept = remaining.remove(pos);
            kept.pair = pair.clone();
            kept.prefix = prefix.clone();
            // Destination changed: sync promptly to the new
            // folder instead of waiting out the throttle.
            kept.state.pending = true;
            
            changed.push(pair.clone());
            watch.push(kept);
            continue;
        }
        added.push(pair.clone());
        watch.push(WatchPair {
            pair: pair.clone(),
            prefix: prefix.clone(),
            state: PairState::fresh(now),
            needs_initial_sync: true,
        });
    }
    let removed: Vec<Pair> = remaining.into_iter().map(|w| w.pair).collect();
    ReloadOutcome {
        watch,
        added,
        removed,
        changed,
    }
}

/// Content signature of the config file for hot-reload polling:
/// length + mtime + SHA-256 of contents. The hash makes the
/// check reliable over SMB, where mtime granularity and caching
/// can hide a same-size edit; the config is tiny, so reading it
/// every poll cycle is cheap.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigSignature {
    len: u64,
    modified: Option<SystemTime>,
    hash: String,
}

/// Config files are a few hundred bytes per pair; anything far
/// larger is not a config. Capping the read keeps the 5-second
/// hot-reload poll bounded even if the file is replaced by
/// something huge (memory audit, 0.5).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

fn config_signature(path: &Path) -> Option<ConfigSignature> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    if meta.len() > MAX_CONFIG_BYTES {
        return Some(ConfigSignature {
            len: meta.len(),
            modified,
            hash: format!("oversized:{}", meta.len()),
        });
    }
    let bytes = fs::read(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Some(ConfigSignature {
        len: bytes.len() as u64,
        modified,
        hash: format!("{:X}", hasher.finalize()),
    })
}

enum ConfigReload {
    /// Config unchanged (or a known-invalid config still in place).
    Unchanged,
    /// A change was seen once; waiting for it to be stable
    /// across a second check (debounce against half-written
    /// files, e.g. a settings save or hand edit in progress).
    Pending,
    /// Stable new config, parsed cleanly.
    Ready(Config),
    /// Stable but unreadable/invalid/missing config: keep the
    /// previous configuration and report once per distinct file.
    Invalid(String),
}

/// Polls the config file for hot-reload (0.5). A change must be
/// seen with an identical signature on two consecutive polls
/// before it is parsed and applied, so a half-written config is
/// never applied. An invalid config never drops existing pairs.
struct ConfigWatcher {
    path: PathBuf,
    applied: Option<ConfigSignature>,
    candidate: Option<ConfigSignature>,
    invalid_reported: Option<ConfigSignature>,
    missing_reported: bool,
}

impl ConfigWatcher {
    fn new(path: PathBuf) -> Self {
        let applied = config_signature(&path);
        ConfigWatcher {
            path,
            applied,
            candidate: None,
            invalid_reported: None,
            missing_reported: false,
        }
    }

    fn poll(&mut self) -> ConfigReload {
        let sig = match config_signature(&self.path) {
            Some(sig) => sig,
            None => {
                self.candidate = None;
                if self.applied.is_some() && !self.missing_reported {
                    self.missing_reported = true;
                    return ConfigReload::Invalid(format!(
                        "config file {} is missing or unreadable; keeping the previous configuration",
                        self.path.display()
                    ));
                }
                return ConfigReload::Unchanged;
            }
        };
        self.missing_reported = false;
        if Some(&sig) == self.applied.as_ref() {
            self.candidate = None;
            self.invalid_reported = None;
            return ConfigReload::Unchanged;
        }
        if Some(&sig) == self.invalid_reported.as_ref() {
            return ConfigReload::Unchanged;
        }
        if self.candidate.as_ref() != Some(&sig) {
            self.candidate = Some(sig);
            return ConfigReload::Pending;
        }
        // Same signature on two consecutive polls: stable.
        self.candidate = None;
        if sig.len > MAX_CONFIG_BYTES {
            self.invalid_reported = Some(sig.clone());
            return ConfigReload::Invalid(format!(
                "config file {} is {} bytes (limit {}); keeping the previous configuration",
                self.path.display(),
                sig.len,
                MAX_CONFIG_BYTES
            ));
        }
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) => {
                self.invalid_reported = Some(sig);
                return ConfigReload::Invalid(format!(
                    "config file {} could not be read ({}); keeping the previous configuration",
                    self.path.display(),
                    e
                ));
            }
        };
        // The file may have changed again between signature and
        // read; only apply if what we parsed is what we signed.
        if config_signature(&self.path).as_ref() != Some(&sig) {
            return ConfigReload::Pending;
        }
        let (config, errors) = parse_config(&text);
        if !errors.is_empty() || config.pairs.is_empty() {
            self.invalid_reported = Some(sig);
            let reason = if errors.is_empty() {
                "no configured pairs".to_string()
            } else {
                errors.join(" ")
            };
            return ConfigReload::Invalid(format!(
                "reloaded config is invalid ({}); keeping the previous configuration",
                reason
            ));
        }
        self.applied = Some(sig);
        self.invalid_reported = None;
        ConfigReload::Ready(config)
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
    max_bytes: std::cell::Cell<u64>,
    rotation_failed: std::cell::Cell<bool>,
}

impl Logger {
    fn new(log_file: PathBuf, max_bytes: u64) -> Self {
        let logger = Logger {
            log_file,
            max_bytes: std::cell::Cell::new(max_bytes),
            rotation_failed: std::cell::Cell::new(false),
        };
        logger.check_rotation();
        logger
    }

    /// Hot-reload (0.5): a changed LogRotateMB/LogRotateBytes
    /// applies to the running instance.
    fn set_max_bytes(&self, max_bytes: u64) {
        self.max_bytes.set(max_bytes);
    }

    fn check_rotation(&self) {
        if self.rotation_failed.get() {
            return;
        }
        let size = fs::metadata(&self.log_file).map(|m| m.len()).unwrap_or(0);
        if !should_rotate_log(size, self.max_bytes.get()) {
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
        let verified = write_zip(&self.log_file, &zip_path).and_then(|_outcome| {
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
        let mut stdout=io::stdout().lock();
        let _=writeln!(stdout,"{}",line);
        let _=stdout.flush();
        drop(stdout);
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

/// Change-detection signature for a file or a folder tree:
/// file count + total size + newest mtime (+ directory count).
/// Metadata only, never file contents, so polling a folder on
/// SMB stays cheap; a same-size same-mtime content rewrite is
/// the accepted blind spot (documented in README).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Signature {
    file_count: u64,
    total_size: u64,
    newest_mtime: Option<SystemTime>,
    dir_count: u64,
}

/// Cap on retained skipped-file names (memory audit, 0.5): the
/// total count is always exact, but only the first names are
/// kept for logging, so a tree with millions of unreadable files
/// cannot grow memory without bound.
const MAX_SKIPPED_NAMES: usize = 100;

#[derive(Debug, Default)]
struct TreeWalkStats {
    signature: Signature,
    skipped_symlinks: u64,
    skipped_unreadable: Vec<PathBuf>,
    skipped_unreadable_total: u64,
    excluded_own: Vec<PathBuf>,
}

impl TreeWalkStats {
    fn note_unreadable(&mut self, path: PathBuf) {
        self.skipped_unreadable_total += 1;
        if self.skipped_unreadable.len() < MAX_SKIPPED_NAMES {
            self.skipped_unreadable.push(path);
        }
    }
}

/// Streaming tree walk for folder backup and signature scans
/// (memory audit, 0.5): entries are visited one directory at a
/// time (only that directory's names are collected and sorted,
/// bounded by the widest directory) and handed to `visit`
/// immediately — no full file list is ever retained, however
/// large the tree. Symlinks/junctions are never followed
/// (counted as skipped), unreadable entries are skipped and
/// named (capped list, exact total), and the program's own
/// log/config/exe are excluded wherever they appear.
fn walk_tree(
    root: &Path,
    own: &[PathBuf],
    visit: &mut dyn FnMut(&Path, &str, bool) -> io::Result<()>,
) -> io::Result<TreeWalkStats> {
    let root_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Folder".to_string());
    let mut stats = TreeWalkStats::default();
    stats.signature.dir_count = 1;
    visit(root, &format!("{}/", root_name), true)?;
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), root_name)];
    while let Some((dir, rel)) = stack.pop() {
        let read = match fs::read_dir(&dir) {
            Ok(read) => read,
            Err(_) => {
                stats.note_unreadable(dir);
                continue;
            }
        };
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for entry in read {
            match entry {
                Ok(entry) => children.push((
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )),
                Err(_) => stats.skipped_unreadable_total += 1,
            }
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
        for (name, path) in children {
            let child_rel = format!("{}/{}", rel, name);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    stats.note_unreadable(path);
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                stats.skipped_symlinks += 1;
                continue;
            }
            if meta.is_dir() {
                if is_own_file(&path, own) {stats.excluded_own.push(path);continue;}
                stats.signature.dir_count += 1;
                visit(&path, &format!("{}/", child_rel), true)?;
                subdirs.push((path, child_rel));
            } else if meta.is_file() {
                if is_own_file(&path, own) {
                    stats.excluded_own.push(path);
                    continue;
                }
                stats.signature.file_count += 1;
                stats.signature.total_size += meta.len();
                if let Ok(mtime) = meta.modified() {
                    stats.signature.newest_mtime = Some(
                        stats
                            .signature
                            .newest_mtime
                            .map(|current| current.max(mtime))
                            .unwrap_or(mtime),
                    );
                }
                visit(&path, &child_rel, false)?;
            }
        }
        // Depth-first, deterministic order within each directory.
        for subdir in subdirs.into_iter().rev() {
            stack.push(subdir);
        }
    }
    Ok(stats)
}

/// Aggregate-only tree signature: file count + total size +
/// newest mtime, retaining no per-file data (memory audit, 0.5).
fn scan_tree_signature(root: &Path, own: &[PathBuf]) -> io::Result<Signature> {
    Ok(walk_tree(root, own, &mut |_, _, _| Ok(()))?.signature)
}

fn derived_own_files() -> Vec<PathBuf> {
    let dir = exe_dir();
    own_files(&dir, &dir.join(CONFIG_FILE_NAME))
}

fn signature(path: &Path) -> io::Result<Signature> {
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        return scan_tree_signature(path, &derived_own_files());
    }
    Ok(Signature {
        file_count: 1,
        total_size: meta.len(),
        newest_mtime: meta.modified().ok(),
        dir_count: 0,
    })
}

/// True if `child` equals or sits inside `parent` (normalised,
/// case-insensitive comparison).
fn path_contains(parent: &Path, child: &Path) -> bool {
    let parent_key = normalized_path_key(parent);
    let child_key = normalized_path_key(child);
    child_key == parent_key
        || child_key
            .strip_prefix(&parent_key)
            .map(|rest| rest.starts_with('/'))
            .unwrap_or(false)
}

/// A pair is invalid if the destination sits inside the source
/// tree or the source sits inside the destination: the backup
/// would contain (or be deleted as) its own output.
fn pair_nesting_invalid(source: &Path, destination: &Path) -> bool {
    path_contains(source, destination) || path_contains(destination, source)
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
                    "[{}] Source temporarily missing, waiting: {}",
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
            Ok(_) => logger.log(&format!("[{}] Source is still changing, waiting for it to settle...", label)),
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
/// Compression choice per source file (pure, unit-tested).
/// Already-compressed formats are Stored without Deflate to save
/// CPU (re-compressing them gains almost nothing); everything
/// else, including .fdb, is Deflated. A .fdb therefore stays
/// readable directly by POS2000 FDB Stats from the outer ZIP.
/// Note the converse: backing up an already-zipped POS backup
/// (.zip source) produces a zip-inside-zip the exporter cannot
/// read directly; monitor the .fdb itself for POS2000 use.
/// ZIP (DOS) entry timestamp for a filesystem time: local time,
/// 2-second granularity, no timezone. Clamped to the ZIP range
/// 1980-01-01..2107-12-31; conversion failure falls back to
/// 1980-01-01. Without this, entries carried a zero/default DOS
/// date that Explorer renders as 1899-12-30.
pub(crate) fn zip_datetime(when: SystemTime) -> zip::DateTime {
    use chrono::{Datelike, Timelike};
    let local: DateTime<Local> = when.into();
    let year = local.year().clamp(1980, 2107) as u16;
    zip::DateTime::from_date_and_time(
        year,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .unwrap_or_default()
}

/// ZIP entry timestamp from a path's modification time (sync time
/// if the metadata cannot be read).
pub(crate) fn zip_entry_time(path: &Path) -> zip::DateTime {
    let when = fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now());
    zip_datetime(when)
}

fn compression_method_for(source: &Path) -> zip::CompressionMethod {
    const STORED_EXTENSIONS: &[&str] = &[
        "zip", "7z", "rar", "gz", "bz2", "xz", "zst", "jpg", "jpeg", "png", "gif",
        "webp", "mp4", "mkv", "mov", "avi", "mp3", "flac", "ogg", "pdf", "docx",
        "xlsx", "pptx", "epub",
    ];
    let extension = source
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if STORED_EXTENSIONS.contains(&extension.as_str()) {
        zip::CompressionMethod::Stored
    } else {
        zip::CompressionMethod::Deflated
    }
}

#[derive(Debug, Default)]
struct ZipOutcome {
    size: u64,
    hash: String,
    skipped_symlinks: u64,
    skipped_unreadable: Vec<PathBuf>,
    skipped_unreadable_total: u64,
    excluded_own: Vec<PathBuf>,
}

fn finish_zip(zip_path: &Path, mut outcome: ZipOutcome) -> io::Result<ZipOutcome> {
    outcome.size = fs::metadata(zip_path)?.len();
    outcome.hash = sha256_file(zip_path)?;
    Ok(outcome)
}

/// Stream a whole folder tree into a ZIP: relative paths with
/// the top folder as root entry, empty subfolders preserved,
/// Stored/Deflate chosen per file extension, symlinks skipped,
/// unreadable/locked files skipped and named (the rest still
/// backs up), own log/config/exe excluded.
fn write_zip_folder(root: &Path, zip_path: &Path, own: &[PathBuf]) -> io::Result<ZipOutcome> {
    let output = File::create(zip_path)?;
    let mut writer = zip::ZipWriter::new(output);
    let mut open_skipped: Vec<PathBuf> = Vec::new();
    let mut open_skipped_total: u64 = 0;
    // Entries stream into the ZIP as the walk visits them; no
    // full file list is retained (memory audit, 0.5).
    let stats = walk_tree(root, own, &mut |path, zip_name, is_dir| {
        if is_dir {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .last_modified_time(zip_entry_time(path));
            writer
                .add_directory(zip_name, options)
                .map_err(io::Error::other)?;
            return Ok(());
        }
        let mut input = match File::open(path) {
            Ok(input) => input,
            Err(_) => {
                open_skipped_total += 1;
                if open_skipped.len() < MAX_SKIPPED_NAMES {
                    open_skipped.push(path.to_path_buf());
                }
                return Ok(());
            }
        };
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(compression_method_for(path))
            .large_file(true)
            .last_modified_time(zip_entry_time(path));
        writer
            .start_file(zip_name, options)
            .map_err(io::Error::other)?;
        copy_streaming(&mut input, &mut writer, 0).map_err(|_| {
            // A file that becomes unreadable mid-copy cannot be
            // removed from the ZIP stream; fail this attempt so
            // the caller retries instead of shipping a torn entry.
            io::Error::other(format!(
                "failed reading {} while zipping folder",
                path.display()
            ))
        })?;
        Ok(())
    })?;
    writer.finish().map_err(io::Error::other)?;
    let mut skipped_unreadable = stats.skipped_unreadable;
    for path in open_skipped {
        if skipped_unreadable.len() < MAX_SKIPPED_NAMES {
            skipped_unreadable.push(path);
        }
    }
    finish_zip(
        zip_path,
        ZipOutcome {
            skipped_symlinks: stats.skipped_symlinks,
            skipped_unreadable,
            skipped_unreadable_total: stats.skipped_unreadable_total + open_skipped_total,
            excluded_own: stats.excluded_own,
            ..Default::default()
        },
    )
}

fn write_zip(source: &Path, zip_path: &Path) -> io::Result<ZipOutcome> {
    if source.is_dir() {
        return write_zip_folder(source, zip_path, &derived_own_files());
    }
    let entry_name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "source has no file name"))?;
    let mut input = File::open(source)?;
    let output = File::create(zip_path)?;
    let mut writer = zip::ZipWriter::new(output);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(compression_method_for(source))
        .large_file(true)
        .last_modified_time(zip_entry_time(source));
    writer
        .start_file(entry_name, options)
        .map_err(io::Error::other)?;
    copy_streaming(&mut input, &mut writer, 0)?;
    writer.finish().map_err(io::Error::other)?;
    finish_zip(zip_path, ZipOutcome::default())
}

fn remove_old_backups(logger: &Logger, nas_folder: &Path, prefix: &str, keep_monthly_months: u64) {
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
    let now = Local::now();
    use chrono::Datelike;
    let (to_delete, monthly_saved) = retention_plan(
        prefix,
        &names,
        KEEP_LATEST,
        keep_monthly_months,
        (now.year() as i64, now.month()),
    );
    if monthly_saved > 0 {
        logger.log(&format!(
            "[{}] Monthly retention kept {} last-of-month version(s) beyond the latest {} (KeepMonthlyMonths={}).",
            prefix, monthly_saved, KEEP_LATEST, keep_monthly_months
        ));
    }
    for name in to_delete {
        match fs::remove_file(nas_folder.join(&name)) {
            Ok(()) => logger.log(&format!(
                "[{}] Deleted old backup (keeping latest {} plus last-of-month for {} month(s)): {} in {}",
                prefix,
                KEEP_LATEST,
                keep_monthly_months,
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
    keep_monthly_months: u64,
) -> bool {
    let ok = sync_one_file_inner(
        logger,
        source_file,
        prefix,
        nas_folder,
        already_stable,
        max_bandwidth_mbps,
        verify_nas_hash,
        keep_monthly_months,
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
    keep_monthly_months: u64,
) -> bool {
    let started = Instant::now();
    let label = source_file.display().to_string();
    logger.log(&format!(
        "[{}] Sync start: {} -> {}",
        label,
        label,
        nas_folder.display()
    ));
    if !source_file.is_file() && !source_file.is_dir() {
        logger.log(&format!(
            "[{}] Source not found, skipping.",
            label
        ));
        record_sync_error("source not found");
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
        record_sync_error("source did not settle in time");
        return false;
    }

    // Zip locally first (streaming), retrying if the source changes
    // while it is being read.
    let mut local_zip: Option<(PathBuf, u64, String)> = None;
    let mut zip_name = String::new();
    for attempt in 1..=3 {
        let sig_before = signature(source_file).ok();
        // ZIP timestamp: source mtime for a file, newest file
        // mtime in the tree for a folder, sync time if the
        // folder is empty.
        let mtime: DateTime<Local> = sig_before
            .as_ref()
            .and_then(|sig| sig.newest_mtime)
            .map(DateTime::<Local>::from)
            .unwrap_or_else(Local::now);
        zip_name = zip_name_for(prefix, mtime);
        let candidate = std::env::temp_dir().join(format!(
            "pos-backup-watcher-{}-{}.zip",
            std::process::id(),
            zip_name
        ));
        match write_zip(source_file, &candidate) {
            Ok(outcome) => {
                let (zip_size, zip_hash) = (outcome.size, outcome.hash.clone());
                if outcome.skipped_symlinks > 0 {
                    logger.log(&format!(
                        "[{}] Skipped {} symlink(s)/junction(s) in folder tree (never followed).",
                        label, outcome.skipped_symlinks
                    ));
                }
                for skipped in &outcome.skipped_unreadable {
                    logger.log(&format!(
                        "[{}] Warning: skipped unreadable/locked file: {}",
                        label,
                        skipped.display()
                    ));
                }
                if outcome.skipped_unreadable_total > 0 {
                    logger.log(&format!(
                        "[{}] Folder backup continues without {} unreadable file(s){}.",
                        label,
                        outcome.skipped_unreadable_total,
                        if outcome.skipped_unreadable_total
                            > outcome.skipped_unreadable.len() as u64
                        {
                            format!(" (first {} named above)", outcome.skipped_unreadable.len())
                        } else {
                            String::new()
                        }
                    ));
                }
                for excluded in &outcome.excluded_own {
                    logger.log(&format!(
                        "[{}] Excluded own file from folder backup: {}",
                        label,
                        excluded.display()
                    ));
                }
                let sig_after = signature(source_file).ok();
                if sig_before == sig_after {
                    local_zip = Some((candidate, zip_size, zip_hash));
                    break;
                }
                let _ = fs::remove_file(&candidate);
                logger.log(&format!("[{}] Source changed while zipping, retrying...", label));
                if attempt < 3 && !wait_stable(logger, source_file, &label) {
                    logger.log(&format!("[{}] Timed out waiting for the file to settle, giving up this round.", label));
                    record_sync_error("source did not settle in time");
                    return false;
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&candidate);
                logger.log(&format!("[{}] Failed: {}", label, e));
                record_sync_error(&format!("zip failed: {}", e));
                return false;
            }
        }
    }
    let (local_zip, local_zip_size, local_zip_hash) = match local_zip {
        Some(v) => v,
        None => {
            logger.log(&format!("[{}] Source kept changing while zipping, giving up this round.", label));
            record_sync_error("source kept changing while zipping");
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
            remove_old_backups(logger, nas_folder, prefix, keep_monthly_months);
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
            let source_size = signature(source_file).map(|sig| sig.total_size).unwrap_or(0);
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
            remove_old_backups(logger, nas_folder, prefix, keep_monthly_months);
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
            record_sync_error(&e.to_string());
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PickOutcome {
    pairs: Vec<Pair>,
    skipped_duplicates: Vec<PathBuf>,
    skipped_own: Vec<PathBuf>,
    skipped_nested: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum PickMode {
    Files,
    Folders,
}

/// Shared selection dialogs. In append mode, source files that
/// are already configured (or repeated in the selection) are
/// skipped before the folder dialogs, so the user is never asked
/// for a destination folder for a duplicate. Cancelling any
/// dialog returns None and nothing is written by the caller.
#[cfg(windows)]
fn pick_pairs(current: Option<&Config>, append: bool, own: &[PathBuf], mode: PickMode) -> Option<PickOutcome> {
    let lang = current.map(|c| c.language).unwrap_or_default();
    let mut file_dialog = rfd::FileDialog::new()
        .set_title(ui_text(
            lang,
            match (mode, append) {
                (PickMode::Folders, _) => "picker_folders",
                (PickMode::Files, true) => "picker_add_files",
                (PickMode::Files, false) => "picker_files",
            },
        ))
        .add_filter("All files (*.*)", &["*"])
        .add_filter("Firebird backup (*.fdb)", &["fdb"]);
    if let Some(dir) = current
        .and_then(|c| c.pairs.first())
        .and_then(|p| p.source_file.parent())
        .filter(|d| d.is_dir())
    {
        file_dialog = file_dialog.set_directory(dir);
    }
    let source_files = match mode {
        PickMode::Files => file_dialog.pick_files()?,
        PickMode::Folders => file_dialog.pick_folders()?,
    };
    if source_files.is_empty() {
        return None;
    }

    // Self-monitoring guard: the program's own log/config/exe
    // can never be a source (backup feedback loop).
    let mut skipped_own: Vec<PathBuf> = Vec::new();
    let source_files: Vec<PathBuf> = source_files
        .into_iter()
        .filter(|source_file| {
            if mode == PickMode::Files && is_own_file(source_file, own) {
                skipped_own.push(source_file.clone());
                false
            } else {
                true
            }
        })
        .collect();
    let mut skipped_duplicates: Vec<PathBuf> = Vec::new();
    let mut to_configure: Vec<PathBuf> = Vec::new();
    if append {
        let mut seen: Vec<String> = current
            .map(|c| {
                c.pairs
                    .iter()
                    .map(|pair| source_path_key(&pair.source_file))
                    .collect()
            })
            .unwrap_or_default();
        for source_file in source_files {
            let key = source_path_key(&source_file);
            if seen.contains(&key) {
                skipped_duplicates.push(source_file);
            } else {
                seen.push(key);
                to_configure.push(source_file);
            }
        }
    } else {
        to_configure = source_files;
    }

    // One destination-folder dialog per selected file. Cancelling
    // any dialog aborts without writing a partial config.
    let mut pairs: Vec<Pair> = Vec::new();
    let mut skipped_nested: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut last_chosen: Option<PathBuf> = None;
    for source_file in to_configure {
        let file_name = source_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| source_file.display().to_string());
        let mut folder_dialog = rfd::FileDialog::new().set_title(
            &ui_text(lang, "picker_folder_for").replacen("{}", &file_name, 1),
        );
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
        if pair_nesting_invalid(&source_file, &nas_folder) {
            skipped_nested.push((source_file, nas_folder));
            continue;
        }
        last_chosen = Some(nas_folder.clone());
        pairs.push(Pair {
            source_file,
            nas_folder,
        });
    }

    Some(PickOutcome {
        pairs,
        skipped_duplicates,
        skipped_own,
        skipped_nested,
    })
}

#[cfg(not(windows))]
fn pick_pairs(_current: Option<&Config>, _append: bool, _own: &[PathBuf], _mode: PickMode) -> Option<PickOutcome> {
    None
}

/// Full re-selection (--configure / first run): the picked pairs
/// replace the configured pairs; global keys are preserved.
/// Returns (config, skipped own files, skipped nested pairs,
/// number of newly picked file pairs). Existing folder pairs
/// are preserved across a file re-selection.
fn select_paths(
    current: Option<&Config>,
    own: &[PathBuf],
) -> Option<(Config, Vec<PathBuf>, Vec<(PathBuf, PathBuf)>, usize)> {
    let picked = pick_pairs(current, false, own, PickMode::Files)?;
    let picked_count = picked.pairs.len();
    let mut config = current.cloned().unwrap_or_else(default_config);
    let folder_pairs: Vec<Pair> = config
        .pairs
        .iter()
        .filter(|pair| pair.source_file.is_dir())
        .cloned()
        .collect();
    config.pairs = folder_pairs;
    config.pairs.extend(picked.pairs);
    Some((config, picked.skipped_own, picked.skipped_nested, picked_count))
}

#[cfg_attr(not(windows), allow(dead_code))]
enum AppendFlowError {
    Cancelled,
    Save(io::Error),
}

/// Append flow shared by the settings-window button and --add:
/// load the existing config (if any), run the dialogs, append
/// the new pairs, and save atomically. Cancelling any dialog, or
/// selecting only duplicates, leaves the config file untouched.
#[cfg_attr(not(windows), allow(dead_code))]
fn append_via_dialogs(
    logger: &Logger,
    config_path: &Path,
    mode: PickMode,
) -> Result<AppendOutcome, AppendFlowError> {
    let current = match fs::read_to_string(config_path) {
        Ok(text) => {
            let (config, errors) = parse_config(&text);
            for error in &errors {
                logger.log(&format!("Config error: {}", error));
            }
            Some(config)
        }
        Err(_) => None,
    };
    let dir = config_path
        .parent()
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let own = own_files(&dir, config_path);
    let picked =
        pick_pairs(current.as_ref(), true, &own, mode).ok_or(AppendFlowError::Cancelled)?;
    let mut outcome = append_pairs(current.as_ref(), picked.pairs);
    // Duplicates skipped before the folder dialogs are reported
    // together with any append_pairs itself skipped.
    let mut skipped = picked.skipped_duplicates;
    skipped.extend(outcome.skipped_duplicates);
    outcome.skipped_duplicates = skipped;
    outcome.skipped_own = picked.skipped_own;
    outcome.skipped_nested = picked.skipped_nested;
    if outcome.added.is_empty() {
        return Ok(outcome);
    }
    save_config_atomic(config_path, &outcome.config).map_err(AppendFlowError::Save)?;
    for pair in &outcome.added {
        logger.log(&format!(
            "Appended config pair: {} -> {}",
            pair.source_file.display(),
            pair.nas_folder.display()
        ));
    }
    for duplicate in &outcome.skipped_duplicates {
        logger.log(&format!(
            "Skipped already-configured source file: {}",
            duplicate.display()
        ));
    }
    for own_file in &outcome.skipped_own {
        logger.log(&format!(
            "Skipped own file (monitoring it would cause a backup loop): {}",
            own_file.display()
        ));
    }
    for (source, destination) in &outcome.skipped_nested {
        logger.log(&format!(
            "Skipped nested pair (destination inside source or source inside destination): {} -> {}",
            source.display(),
            destination.display()
        ));
    }
    Ok(outcome)
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------------
// Autostart architecture (0.2): resident from Windows logon via a
// Task Scheduler task, deliberately NOT a Windows Service.
//
// Why not a service: SMB destination access relies on the logged-in
// user's saved Windows credentials / mapped drives, and first-run
// configuration needs interactive dialogs. A SYSTEM service runs in
// session 0 with neither the user's credentials nor a desktop, so
// it could not reach the NAS shares this program syncs to. A task
// triggered at user logon runs in the user's session with the
// user's credentials: sign-in is the correct "boot" point for this
// SMB design. This program therefore does not run before logon.
//
// The task runs the exe with --background (console hidden, log file
// unchanged), at limited run level (no admin), restarts on failure,
// and ignores new instances; a named mutex additionally guarantees
// a single resident watcher. The task definition contains only the
// exe path and --background; no credentials are stored anywhere.
// ---------------------------------------------------------------------

#[cfg_attr(not(windows), allow(dead_code))]
const AUTOSTART_TASK_NAME: &str = "POS Backup Watcher";
const SINGLE_INSTANCE_MUTEX: &str = r"Local\pos-backup-watcher-single-instance";
#[cfg_attr(windows, allow(dead_code))]
const LOCK_FILE_NAME: &str = "pos-backup-watcher.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutostartAction {
    Install,
    Uninstall,
    Status,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CliArgs {
    once: bool,
    configure: bool,
    add: bool,
    add_folder: bool,
    background: bool,
    watch: bool,
    autostart: Option<AutostartAction>,
    verify_autostart: bool,
    settings: bool,
    help: bool,
    version: bool,
}

/// Pure argument parsing (unit-tested). Unknown arguments are an
/// error naming the argument; main prints help and exits 2.
fn parse_args<I: Iterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut parsed = CliArgs::default();
    for arg in args {
        match arg.as_str() {
            "--once" => parsed.once = true,
            "--configure" => parsed.configure = true,
            "--add" => parsed.add = true,
            "--add-folder" => parsed.add_folder = true,
            "--background" => parsed.background = true,
            "--watch" => parsed.watch = true,
            "--install-autostart" => parsed.autostart = Some(AutostartAction::Install),
            "--uninstall-autostart" => parsed.autostart = Some(AutostartAction::Uninstall),
            "--autostart-status" => parsed.autostart = Some(AutostartAction::Status),
            "--verify-autostart" => parsed.verify_autostart = true,
            "--settings" => parsed.settings = true,
            "--help" | "-h" => parsed.help = true,
            "--version" | "-V" => parsed.version = true,
            other => return Err(other.to_string()),
        }
    }
    Ok(parsed)
}

/// How this launch proceeds (0.4, pure and unit-tested). A plain
/// interactive launch (double-click, no flags) always opens the
/// settings window first — first run after the picker flow, later
/// runs directly — so files/folders can be added on every launch;
/// the native Windows GUI is handled as settings-only before this helper.
/// --background (logon task)
/// and --watch skip the window and watch immediately. Management,
/// append, settings-only, and --once flags keep their semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Management,
    Append,
    SettingsOnly,
    Once,
    Configure,
    FirstRunSelect,
    SettingsThenWatch,
    WatchDirect,
}

fn settings_only_launch(explicit:bool,windows:bool,argv_len:usize)->bool {
    explicit || (windows && argv_len==1)
}
#[cfg(test)]
#[test]
fn windows_double_click_is_settings_only() {
    assert!(settings_only_launch(false,true,1));
    assert!(settings_only_launch(true,true,2));
    assert!(!settings_only_launch(false,true,2));
    assert!(!settings_only_launch(false,false,1));
}

fn decide_launch(cli: &CliArgs, has_config: bool, interactive: bool) -> LaunchMode {
    if cli.help || cli.version || cli.autostart.is_some() || cli.verify_autostart {
        LaunchMode::Management
    } else if cli.add || cli.add_folder {
        LaunchMode::Append
    } else if cli.settings {
        LaunchMode::SettingsOnly
    } else if cli.once {
        LaunchMode::Once
    } else if cli.configure {
        LaunchMode::Configure
    } else if cli.background || cli.watch || !interactive {
        LaunchMode::WatchDirect
    } else if has_config {
        LaunchMode::SettingsThenWatch
    } else {
        LaunchMode::FirstRunSelect
    }
}

/// After the settings window closes on an interactive launch:
/// start watching, unless a resident instance already holds the
/// single-instance guard (then exit without a second watcher).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterSettings {
    StartWatch,
    ExitResidentRunning,
}

fn after_settings_decision(resident_running: bool) -> AfterSettings {
    if resident_running {
        AfterSettings::ExitResidentRunning
    } else {
        AfterSettings::StartWatch
    }
}

/// Probe (without holding) whether a resident watcher already
/// holds the single-instance guard, so a second double-click can
/// still open the settings window and note that the resident
/// instance hot-reloads config changes within a few seconds. The guard is acquired and
/// immediately dropped; the authoritative check happens again
/// before watch mode starts.
fn resident_running(dir: &Path, logger: &Logger) -> bool {
    match acquire_single_instance(dir) {
        Ok(Some(_guard)) => false,
        Ok(None) => true,
        Err(e) => {
            logger.log(&format!(
                "Single-instance probe failed ({}); assuming no resident instance.",
                e
            ));
            false
        }
    }
}

/// Parse the first-run autostart prompt answer. Empty (just Enter),
/// "y" and "yes" accept (the prompt shows [Y/n]); "n"/"no" and
/// anything unrecognised decline, so a typo never installs a task
/// the user did not mean to install.
#[cfg_attr(windows, allow(dead_code))]
fn parse_prompt_answer(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Task Scheduler XML for the logon task (pure, unit-tested):
/// ONLOGON trigger for the current user, limited run level,
/// restart on failure every 1 minute up to 3 times, ignore new
/// instances, no execution time limit, start only if a network is
/// available, action = exe path + --background with the exe folder
/// as working directory. Paths are XML-escaped; spaces in the exe
/// path need no quoting inside <Command> (Task Scheduler takes the
/// element text as the program path).
#[cfg_attr(not(windows), allow(dead_code))]
fn autostart_task_xml(exe_path: &Path, working_dir: &Path, user_id: Option<&str>) -> String {
    let user_element = match user_id {
        Some(user) => format!("<UserId>{}</UserId>", xml_escape(user)),
        None => String::new(),
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         <RegistrationInfo><Description>POS Backup Watcher: resident backup sync to NAS (SMB) from Windows logon.</Description><URI>\\{task}</URI></RegistrationInfo>\n\
         <Triggers><LogonTrigger><Enabled>true</Enabled>{user}</LogonTrigger></Triggers>\n\
         <Principals><Principal id=\"Author\">{user}<LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\n\
         <Settings>\n\
         <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
         <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
         <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
         <AllowHardTerminate>true</AllowHardTerminate>\n\
         <StartWhenAvailable>true</StartWhenAvailable>\n\
         <RunOnlyIfNetworkAvailable>true</RunOnlyIfNetworkAvailable>\n\
         <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>\n\
         <AllowStartOnDemand>true</AllowStartOnDemand>\n\
         <Enabled>true</Enabled>\n\
         <Hidden>false</Hidden>\n\
         <RunOnlyIfIdle>false</RunOnlyIfIdle>\n\
         <WakeToRun>false</WakeToRun>\n\
         <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n\
         <Priority>7</Priority>\n\
         <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>\n\
         </Settings>\n\
         <Actions Context=\"Author\"><Exec><Command>{exe}</Command><Arguments>--background</Arguments><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions>\n\
         </Task>\n",
        task = xml_escape(AUTOSTART_TASK_NAME),
        user = user_element,
        exe = xml_escape(&exe_path.display().to_string()),
        dir = xml_escape(&working_dir.display().to_string()),
    )
}

#[cfg(any(windows,test))]
const WINCC_TASK: &str = "WinCC-TagLogging-Backup";
#[cfg(any(windows,test))]
const MANAGED_WINCC_TASK: &str = "POS-WinCC Backup managed polling";

#[cfg(any(windows,test))]
fn schedule_time(text: &str) -> Option<chrono::NaiveTime> {
    let b=text.trim().as_bytes();
    if b.len()!=5 || b[2]!=b':' || ![0,1,3,4].iter().all(|&i| b[i].is_ascii_digit()) { return None; }
    chrono::NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()
}

#[cfg(any(windows,test))]
fn wincc_periodic_xml(exe:&Path, dir:&Path, user:&str, first:chrono::NaiveDateTime, minutes:u64)->String {
    format!(r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>{tag}</Description></RegistrationInfo>
<Triggers><TimeTrigger><Repetition><Interval>PT{minutes}M</Interval></Repetition><StartBoundary>{first}</StartBoundary><Enabled>true</Enabled></TimeTrigger></Triggers>
<Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>false</StartWhenAvailable><AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled><Hidden>false</Hidden><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>
<Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>--wincc-run</Arguments><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions></Task>"#,
    first=first.format("%Y-%m-%dT%H:%M:%S"),tag=MANAGED_WINCC_TASK,
    user=xml_escape(user), exe=xml_escape(&exe.to_string_lossy()), dir=xml_escape(&dir.to_string_lossy()))
}

#[cfg(test)]
#[test]
fn periodic_wincc_task_local_time_and_paths() {
    for bad in ["", "2:00", "24:00", "02:60", "02:00:00", "ab:cd"] { assert!(schedule_time(bad).is_none(), "{bad}"); }
    let day=chrono::NaiveDate::from_ymd_opt(2026,12,15).unwrap();
    let xml=wincc_periodic_xml(Path::new(r"D:\備份&A\app.exe"),Path::new(r"D:\備份&A"),"A<B",day.and_time(schedule_time("02:00").unwrap()),15);
    assert_eq!(WINCC_TASK,"WinCC-TagLogging-Backup");
    for part in ["2026-12-15T02:00:00", "<Interval>PT15M</Interval>", "A&lt;B", "備份&amp;A", "--wincc-run", "InteractiveToken", "IgnoreNew"] { assert!(xml.contains(part),"{part}"); }
    assert!(!xml.contains("--background"));
}

/// schtasks.exe reads task XML as UTF-16; write UTF-16LE with BOM
/// (pure, unit-tested) to avoid its encoding quirks with paths
/// containing non-ASCII characters.
#[cfg_attr(not(windows), allow(dead_code))]
fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// schtasks.exe argument lists (pure, unit-tested). The program is
/// invoked directly with std::process::Command, never via a shell,
/// so paths with spaces need no quoting here.
#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_install_args(xml_path: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
        "/XML".to_string(),
        xml_path.display().to_string(),
        "/F".to_string(),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_uninstall_args() -> Vec<String> {
    vec![
        "/Delete".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
        "/F".to_string(),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_status_args() -> Vec<String> {
    vec![
        "/Query".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
        "/XML".to_string(),
    ]
}

/// Extract the <Command> text from task XML returned by
/// schtasks /Query /XML (pure, unit-tested); None if absent.
#[cfg_attr(not(windows), allow(dead_code))]
fn extract_task_command(xml: &str) -> Option<String> {
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = xml[start..].find("</Command>")? + start;
    let raw = xml[start..end].trim();
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

#[cfg(windows)]
fn current_user_id() -> Option<String> {
    let user = std::env::var("USERNAME").ok()?;
    if user.trim().is_empty() {
        return None;
    }
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.trim().is_empty() => Some(format!("{}\\{}", domain, user)),
        _ => Some(user),
    }
}

/// Decode schtasks.exe output. It writes in the Windows OEM
/// code page (e.g. Big5 CP950 on zh-TW), not UTF-8, so plain
/// from_utf8_lossy produced mojibake in log FAIL lines.
/// Handles UTF-16LE BOM, valid UTF-8, then OEM code page via
/// MultiByteToWideChar(CP_OEMCP) on Windows; never returns
/// replacement-character garbage.
fn decode_console_output(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units)
            .replace('\u{fffd}', "");
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};
        // SAFETY: standard two-call sizing pattern; buffers are
        // sized from the first call's return value.
        unsafe {
            let needed = MultiByteToWideChar(
                CP_OEMCP,
                0,
                bytes.as_ptr(),
                bytes.len() as i32,
                std::ptr::null_mut(),
                0,
            );
            if needed > 0 {
                let mut wide = vec![0u16; needed as usize];
                let written = MultiByteToWideChar(
                    CP_OEMCP,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    wide.as_mut_ptr(),
                    needed,
                );
                if written > 0 {
                    wide.truncate(written as usize);
                    return String::from_utf16_lossy(&wide)
                        .replace('\u{fffd}', "");
                }
            }
        }
    }
    String::from_utf8_lossy(bytes).replace('\u{fffd}', "")
}

#[cfg(windows)]
fn run_schtasks(logger: &Logger, args: &[String]) -> Option<(bool, String)> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    match std::process::Command::new("schtasks.exe").creation_flags(CREATE_NO_WINDOW).args(args).output() {
        Ok(output) => {
            let mut text = decode_console_output(&output.stdout).trim().to_string();
            let stderr = decode_console_output(&output.stderr).trim().to_string();
            if !stderr.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&stderr);
            }
            Some((output.status.success(), text))
        }
        Err(e) => {
            logger.log(&format!("Failed to run schtasks.exe: {}", e));
            None
        }
    }
}

/// Create/replace the logon task. Returns true on success.
#[cfg(windows)]
fn install_autostart(logger: &Logger) -> bool {
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(e) => {
            logger.log(&format!("Autostart install failed: cannot locate exe: {}", e));
            return false;
        }
    };
    let working_dir = exe_path
        .parent()
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let xml = autostart_task_xml(&exe_path, &working_dir, current_user_id().as_deref());
    let xml_path = std::env::temp_dir().join(format!(
        "pos-backup-watcher-autostart-{}.xml",
        std::process::id()
    ));
    if let Err(e) = fs::write(&xml_path, encode_utf16le_bom(&xml)) {
        logger.log(&format!(
            "Autostart install failed: cannot write task XML {}: {}",
            xml_path.display(),
            e
        ));
        return false;
    }
    let result = run_schtasks(logger, &schtasks_install_args(&xml_path));
    let _ = fs::remove_file(&xml_path);
    match result {
        Some((true, output)) => {
            logger.log(&format!(
                "Autostart installed: Task Scheduler task \"{}\" runs {} --background at Windows logon. {}",
                AUTOSTART_TASK_NAME,
                exe_path.display(),
                output
            ));
            true
        }
        Some((false, output)) => {
            logger.log(&format!(
                "Autostart install failed (schtasks.exe): {}",
                output
            ));
            false
        }
        None => false,
    }
}

/// Delete the logon task. Idempotent: a missing task is success.
/// Never touches config, log, or backups.
#[cfg(windows)]
fn uninstall_autostart(logger: &Logger) -> bool {
    match run_schtasks(logger, &schtasks_uninstall_args()) {
        Some((true, output)) => {
            logger.log(&format!(
                "Autostart uninstalled: Task Scheduler task \"{}\" deleted. {}",
                AUTOSTART_TASK_NAME, output
            ));
            true
        }
        Some((false, output)) => {
            // schtasks reports an error when the task does not
            // exist; that is the desired end state, not a failure.
            let lower = output.to_ascii_lowercase();
            if lower.contains("cannot find")
                || lower.contains("does not exist")
                || lower.contains("not found")
            {
                logger.log(&format!(
                    "Autostart not installed: Task Scheduler task \"{}\" did not exist; nothing to delete.",
                    AUTOSTART_TASK_NAME
                ));
                true
            } else {
                logger.log(&format!(
                    "Autostart uninstall failed (schtasks.exe): {}",
                    output
                ));
                false
            }
        }
        None => false,
    }
}

/// Report whether the logon task exists. Returns true if installed.
#[cfg(windows)]
fn autostart_status(logger: &Logger) -> bool {
    match run_schtasks(logger, &schtasks_status_args()) {
        Some((true, xml)) => {
            match extract_task_command(&xml) {
                Some(command) => logger.log(&format!(
                    "Autostart installed: Task Scheduler task \"{}\" runs {} --background at Windows logon.",
                    AUTOSTART_TASK_NAME, command
                )),
                None => logger.log(&format!(
                    "Autostart installed: Task Scheduler task \"{}\" exists.",
                    AUTOSTART_TASK_NAME
                )),
            }
            true
        }
        Some((false, _)) => {
            logger.log(&format!(
                "Autostart not installed: Task Scheduler task \"{}\" does not exist. Install with --install-autostart.",
                AUTOSTART_TASK_NAME
            ));
            false
        }
        None => false,
    }
}

#[cfg(not(windows))]
fn install_autostart(logger: &Logger) -> bool {
    logger.log("Autostart install is only available on Windows (Task Scheduler logon task).");
    false
}

#[cfg(not(windows))]
fn uninstall_autostart(logger: &Logger) -> bool {
    logger.log("Autostart uninstall is only available on Windows (Task Scheduler logon task).");
    false
}

#[cfg(not(windows))]
fn autostart_status(logger: &Logger) -> bool {
    logger.log("Autostart status is only available on Windows (Task Scheduler logon task).");
    false
}

// Double-click and scheduled runs are GUI-subsystem entry points with no
// console. Only explicit CLI commands may reuse an already open console.
#[cfg(any(windows, test))]
fn wants_existing_console(args:&[std::ffi::OsString])->bool{
    !args.is_empty() && !args.iter().any(|arg| matches!(arg.to_str(),
        Some("--settings" | "--background" | "--wincc-run")
    ))
}
#[cfg(windows)]
fn connect_existing_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{AttachConsole,GetStdHandle,ATTACH_PARENT_PROCESS,STD_OUTPUT_HANDLE};
    // Avoid replacing an inherited or redirected output stream. Never create
    // a console, and never hide the console of a different process.
    unsafe {
        let output=GetStdHandle(STD_OUTPUT_HANDLE);
        if output.is_null()||output==INVALID_HANDLE_VALUE{
            let _=AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
/// Single-instance guard for watch mode, held for the process
/// lifetime. Windows: named mutex. Other platforms: lock file next
/// to the exe (also makes the logic testable on Linux).
#[cfg(windows)]
struct SingleInstanceGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: handle came from a successful CreateMutexW in
        // acquire_single_instance_named and is closed exactly once,
        // here, when the guard goes out of scope at process exit.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
struct SingleInstanceGuard {
    lock_path: PathBuf,
    _file: File,
}

#[cfg(not(windows))]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Ok(Some(guard)) = this process is the resident watcher;
/// Ok(None) = another instance already holds it.
#[cfg(windows)]
fn acquire_single_instance_named(
    _dir: &Path,
    mutex_name: &str,
) -> io::Result<Option<SingleInstanceGuard>> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let wide: Vec<u16> = mutex_name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide is a NUL-terminated UTF-16 string that outlives
    // the call; null security attributes select the default
    // descriptor. The returned handle is owned by the guard (or
    // closed below when another instance already owns the mutex).
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetLastError reads this thread's last-error code set
    // by the CreateMutexW call immediately above.
    let last_error = unsafe { GetLastError() };
    if last_error == ERROR_ALREADY_EXISTS {
        // SAFETY: handle is a valid mutex handle from CreateMutexW
        // above; closing our duplicate reference does not affect
        // the instance that created the mutex first.
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(SingleInstanceGuard { handle }))
}

#[cfg(not(windows))]
fn acquire_single_instance_named(
    dir: &Path,
    _mutex_name: &str,
) -> io::Result<Option<SingleInstanceGuard>> {
    acquire_lock_file(&dir.join(LOCK_FILE_NAME))
}

#[cfg(not(windows))]
fn acquire_lock_file(lock_path: &Path) -> io::Result<Option<SingleInstanceGuard>> {
    for _attempt in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                return Ok(Some(SingleInstanceGuard {
                    lock_path: lock_path.to_path_buf(),
                    _file: file,
                }));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Stale lock from a crashed instance must not block
                // the watcher forever: if the recorded PID is gone,
                // remove the lock and retry once.
                let recorded_pid = fs::read_to_string(lock_path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                let owner_alive = match recorded_pid {
                    Some(pid) => Path::new(&format!("/proc/{}", pid)).exists(),
                    None => true,
                };
                if owner_alive {
                    return Ok(None);
                }
                let _ = fs::remove_file(lock_path);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

fn acquire_single_instance(dir: &Path) -> io::Result<Option<SingleInstanceGuard>> {
    acquire_single_instance_named(dir, SINGLE_INSTANCE_MUTEX)
}

// ---------------------------------------------------------------------
// Schedule verification (--verify-autostart and the settings
// window's test button share this code path): prove the logon task
// is not only registered but actually runnable.
// ---------------------------------------------------------------------

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_run_args() -> Vec<String> {
    vec![
        "/Run".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_end_args() -> Vec<String> {
    vec![
        "/End".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
    ]
}

/// Extract one XML element's text, unescaped (pure, unit-tested).
#[cfg_attr(not(windows), allow(dead_code))]
fn extract_xml_element(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = xml[start..end].trim();
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// Windows path comparison for verification (pure, unit-tested):
/// case-insensitive, slash-insensitive, quotes and trailing
/// backslash ignored.
#[cfg_attr(not(windows), allow(dead_code))]
fn paths_equal(a: &str, b: &str) -> bool {
    fn normalize(path: &str) -> String {
        path.trim()
            .trim_matches('"')
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    normalize(a) == normalize(b)
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
struct VerifyItem {
    name: &'static str,
    pass: bool,
    detail: String,
}

impl VerifyItem {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn line(&self) -> String {
        format!(
            "[{}] {}: {}",
            if self.pass { "PASS" } else { "FAIL" },
            self.name,
            self.detail
        )
    }
}

/// Check a queried task XML against this exe (pure, unit-tested
/// with schtasks /Query /XML fixtures).
#[cfg_attr(not(windows), allow(dead_code))]
fn verify_task_definition(
    xml: &str,
    exe_path: &Path,
    working_dir: &Path,
) -> Vec<VerifyItem> {
    let mut items = Vec::new();
    let exists = xml.contains("<Task") && xml.contains("<Actions");
    items.push(VerifyItem {
        name: "task exists",
        pass: exists,
        detail: if exists {
            format!("Task Scheduler task \"{}\" found", AUTOSTART_TASK_NAME)
        } else {
            format!("Task Scheduler task \"{}\" not found", AUTOSTART_TASK_NAME)
        },
    });
    let logon = xml.contains("<LogonTrigger>");
    items.push(VerifyItem {
        name: "trigger is logon",
        pass: logon,
        detail: if logon {
            "LogonTrigger present".to_string()
        } else {
            "no LogonTrigger in task definition".to_string()
        },
    });
    let command = extract_xml_element(xml, "Command");
    let command_ok = command
        .as_deref()
        .map(|c| paths_equal(c, &exe_path.display().to_string()))
        .unwrap_or(false);
    items.push(VerifyItem {
        name: "action executable is this exe",
        pass: command_ok,
        detail: match &command {
            Some(c) => format!("task runs {}, this exe is {}", c, exe_path.display()),
            None => "no <Command> in task definition".to_string(),
        },
    });
    let arguments = extract_xml_element(xml, "Arguments").unwrap_or_default();
    let args_ok = arguments.split_whitespace().any(|a| a == "--background");
    items.push(VerifyItem {
        name: "arguments contain --background",
        pass: args_ok,
        detail: format!("arguments: {}", if arguments.is_empty() { "(none)" } else { &arguments }),
    });
    let workdir = extract_xml_element(xml, "WorkingDirectory");
    let workdir_ok = workdir
        .as_deref()
        .map(|w| paths_equal(w, &working_dir.display().to_string()))
        .unwrap_or(false);
    items.push(VerifyItem {
        name: "working directory is exe folder",
        pass: workdir_ok,
        detail: match &workdir {
            Some(w) => format!("task working directory {}, exe folder {}", w, working_dir.display()),
            None => "no <WorkingDirectory> in task definition".to_string(),
        },
    });
    items
}

/// Count watcher startup lines in log text (pure, unit-tested).
#[cfg_attr(not(windows), allow(dead_code))]
fn count_startup_lines(log_text: &str) -> usize {
    log_text
        .lines()
        .filter(|line| line.contains("pos-backup-watcher ") && line.contains(" starting;"))
        .count()
}

/// Silent task query for status display: Some(command) installed,
/// None not installed / query failed.
/// Full verification: definition checks, then an on-demand test
/// run when no watcher is resident. Returns (overall_pass, report
/// lines); every line is also logged. A resident instance is never
/// killed: the test run is skipped with reason and definition
/// checks alone decide. A test instance is always ended and its
/// stop confirmed; config/log/backups are never deleted.
#[cfg(windows)]
fn verify_autostart_report(logger: &Logger, dir: &Path) -> (bool, Vec<String>) {
    let mut lines: Vec<String> = Vec::new();
    let report = |logger: &Logger, lines: &mut Vec<String>, line: String| {
        logger.log(&format!("Verify autostart: {}", line));
        lines.push(line);
    };
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(e) => {
            report(logger, &mut lines, format!("[FAIL] locate exe: {}", e));
            return (false, lines);
        }
    };
    let xml = match run_schtasks(logger, &schtasks_status_args()) {
        Some((true, xml)) => xml,
        Some((false, output)) => {
            report(
                logger,
                &mut lines,
                format!(
                    "[FAIL] task exists: Task Scheduler task \"{}\" not found ({})",
                    AUTOSTART_TASK_NAME, output
                ),
            );
            report(
                logger,
                &mut lines,
                "[FAIL] overall: install first with --install-autostart or the settings window button".to_string(),
            );
            return (false, lines);
        }
        None => {
            report(
                logger,
                &mut lines,
                "[FAIL] task exists: schtasks.exe could not be run".to_string(),
            );
            return (false, lines);
        }
    };
    let items = verify_task_definition(&xml, &exe_path, dir);
    let definition_ok = items.iter().all(|item| item.pass);
    for item in &items {
        report(logger, &mut lines, item.line());
    }
    if !definition_ok {
        report(
            logger,
            &mut lines,
            "[FAIL] overall: task definition does not match this exe; re-install with --install-autostart".to_string(),
        );
        return (false, lines);
    }

    // Test-run only when no watcher is resident. Acquiring the
    // single-instance guard proves none is; drop it before /Run so
    // the test instance can take it.
    match acquire_single_instance(dir) {
        Ok(None) => {
            report(
                logger,
                &mut lines,
                "[PASS] test run skipped: a watcher instance is already resident (not killed); task definition verified".to_string(),
            );
            report(logger, &mut lines, "[PASS] overall".to_string());
            (true, lines)
        }
        Err(e) => {
            report(
                logger,
                &mut lines,
                format!("[FAIL] test run: single-instance check failed ({})", e),
            );
            (false, lines)
        }
        Ok(Some(guard)) => {
            drop(guard);
            let log_path = dir.join(LOG_FILE_NAME);
            let startups_before = fs::read_to_string(&log_path)
                .map(|text| count_startup_lines(&text))
                .unwrap_or(0);
            let run_result = run_schtasks(logger, &schtasks_run_args());
            let started = matches!(run_result, Some((true, _)));
            if !started {
                let output = match run_result {
                    Some((_, output)) => output,
                    None => "schtasks.exe could not be run".to_string(),
                };
                report(
                    logger,
                    &mut lines,
                    format!("[FAIL] test run: schtasks /Run failed ({})", output),
                );
                return (false, lines);
            }
            // Bounded wait for the test instance's startup line.
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut saw_startup = false;
            while Instant::now() < deadline {
                let count = fs::read_to_string(&log_path)
                    .map(|text| count_startup_lines(&text))
                    .unwrap_or(0);
                if count > startups_before {
                    saw_startup = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            report(
                logger,
                &mut lines,
                if saw_startup {
                    "[PASS] test run: task started on demand and wrote a startup line to the log".to_string()
                } else {
                    "[FAIL] test run: no new startup line in the log within 30s".to_string()
                },
            );
            // Always end the test instance and confirm it stopped
            // (single-instance guard free again), even on failure.
            let end_result = run_schtasks(logger, &schtasks_end_args());
            let end_ok = matches!(end_result, Some((true, _)));
            let stop_deadline = Instant::now() + Duration::from_secs(15);
            let mut stopped = false;
            while Instant::now() < stop_deadline {
                match acquire_single_instance(dir) {
                    Ok(Some(guard)) => {
                        drop(guard);
                        stopped = true;
                        break;
                    }
                    _ => std::thread::sleep(Duration::from_millis(500)),
                }
            }
            report(
                logger,
                &mut lines,
                if stopped {
                    "[PASS] test run cleanup: task ended and the test instance stopped".to_string()
                } else {
                    format!(
                        "[FAIL] test run cleanup: test instance still running after schtasks /End (end_ok={}); end it in Task Scheduler",
                        end_ok
                    )
                },
            );
            let overall = saw_startup && stopped;
            report(
                logger,
                &mut lines,
                if overall {
                    "[PASS] overall: schedule definition verified and on-demand run proved".to_string()
                } else {
                    "[FAIL] overall: see failed items above".to_string()
                },
            );
            (overall, lines)
        }
    }
}

#[cfg(not(windows))]
fn verify_autostart_report(logger: &Logger, _dir: &Path) -> (bool, Vec<String>) {
    let line =
        "[FAIL] autostart verification is only available on Windows (Task Scheduler logon task)"
            .to_string();
    logger.log(&format!("Verify autostart: {}", line));
    (false, vec![line])
}

// ---------------------------------------------------------------------
// Settings window (--settings and every interactive launch,
// Windows): buttons for autostart
// install / remove / test, re-selecting backup files and folders,
// and opening the log folder. Raw Win32 via windows-sys. On Windows,
// closing settings exits without starting a new watcher.
// Console flags remain for
// scripting and share the same install/uninstall/verify code.
// ---------------------------------------------------------------------

#[cfg(not(windows))]
fn show_settings_window(
    logger: &Logger,
    _dir: &Path,
    _config_path: &Path,
    _resident_running: bool,
) {
    logger.log("Settings window is only available on Windows.");
    println!("Settings window is only available on Windows.");
}

/// Configured pairs for the settings window summary (count in the
/// status area, list in the result area). Read fresh from the
/// config file so appends/re-selections show immediately.
#[cfg_attr(not(windows), allow(dead_code))]
fn configured_pairs(config_path: &Path) -> Vec<Pair> {
    fs::read_to_string(config_path)
        .ok()
        .map(|text| parse_config(&text).0.pairs)
        .unwrap_or_default()
}

// Schedule positions in logical pixels. Reflow actions across the available
// width, and keep the first-run label on its own row, away from WinCC interval.
#[cfg(any(windows,test))]
type UiRect = (i32,i32,i32,i32);
#[cfg(any(windows,test))]
fn schedule_row(width:i32,y:i32)->[UiRect;3] {
    let start=20;
    let gap=8;
    let span=(width-2*gap)/3;
    std::array::from_fn(|i| {
        let x=start+i as i32*(span+gap);
        let w=if i==2 {start+width-x}else{span};
        (x,y,w,36)
    })
}
#[cfg(any(windows,test))]
fn schedule_inputs(width:i32,height:i32)->[UiRect;13] {
    let action_w=(width-280).clamp(200,250);
    let action_x=20+width-action_w;
    [
        (20,52,width,43),     // background notice, allows two lines
        (20,98,width,85),     // schedule status
        (20,277,194,25),      // POS label
        (220,271,72,34),      // POS minutes
        (action_x,270,action_w,36),
        (20,317,194,25),      // WinCC interval label
        (220,311,72,34),      // WinCC minutes
        (action_x,310,action_w,36),
        (20,357,194,25),      // short first-time caption
        (220,351,87,34),      // optional start time
        (317,352,width-297,41), // format + optional hint, two lines
        (20,399,width,(height-455).max(24)), // reserve footer, scrollable
        (20,height-52,width,38), // footer envelope
    ]
}

#[cfg(test)]
#[test]
fn schedule_layout_reserves_footer_and_separates_first_time_from_interval() {
    for (w,h) in [(500,480),(520,500),(600,620),(684,648),(700,650)] {
        let fields=schedule_inputs(w,h);
        let mut rects=fields.to_vec();
        rects.extend(schedule_row(w,187));
        rects.extend(schedule_row(w,227));
        for (i,&(x,y,ww,hh)) in rects.iter().enumerate(){
            assert!(x>=20 && y>=50 && ww>0 && hh>0 && x+ww<=20+w && y+hh<=h);
            for &(a,b,c,d) in rects.iter().skip(i+1){
                assert!(x+ww<=a || a+c<=x || y+hh<=b || b+d<=y,"overlap {:?} {:?}", (x,y,ww,hh),(a,b,c,d));
            }
        }
        assert!(fields[8].1>=fields[6].1+fields[6].3);
        assert!(fields[10].2>=200);
    }
}

#[cfg(windows)]
mod settings_window {
    use super::*;
    use std::cell::{Cell,RefCell};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateFontW, DeleteObject, GetStockObject, UpdateWindow, DEFAULT_GUI_FONT, HBRUSH, HFONT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const BTN_INSTALL: usize = 201;
    const BTN_UNINSTALL: usize = 202;
    const BTN_VERIFY: usize = 203;
    const BTN_RESELECT: usize = 204;
    const BTN_OPEN_LOG: usize = 205;
    const BTN_CLOSE: usize = 206;
    const BTN_ADD: usize = 207;
    const BTN_ADD_FOLDER: usize = 208;
    const BTN_LANG_ZH: usize = 211;
    const BTN_LANG_EN: usize = 212;
    const BTN_LANG_DE: usize = 213;
    const WM_SETFONT_MSG: u32 = 0x0030;

    // Native window coordinates stay in Windows logical pixels so ordinary
    // user display scaling still applies. Avoid newer DPI imports on Win7.
    const TEXT_HEIGHT: i32 = 18;
    thread_local! {
        static UI_FONT: Cell<HFONT> = const { Cell::new(null_mut()) };
    }

    unsafe fn setup_font() {
        let face=wide("Microsoft JhengHei");
        let font=CreateFontW(-TEXT_HEIGHT,0,0,0,400,0,0,0,1,0,0,5,0,face.as_ptr());
        UI_FONT.with(|f| f.set(font));
    }

    unsafe fn free_font() {
        let font=UI_FONT.with(|f|f.replace(null_mut()));
        if !font.is_null(){DeleteObject(font.cast());}
    }

    unsafe fn client_layout(hwnd:HWND)->(i32,i32) {
        let mut rect=RECT::default();
        if GetClientRect(hwnd,&mut rect)==0{return (600,620);}
        ((rect.right-rect.left-40).max(500), (rect.bottom-rect.top).max(480))
    }

    unsafe fn window_rect()->(i32,i32,i32,i32) {
        let mut area=RECT::default();
        if SystemParametersInfoW(SPI_GETWORKAREA,0,(&mut area as *mut RECT).cast(),0)==0{return (CW_USEDEFAULT,CW_USEDEFAULT,740,685);}
        let (aw,ah)=(area.right-area.left,area.bottom-area.top);
        let (w,h)=((aw-16).clamp(540,740),(ah-12).clamp(520,685));
        (area.left+((aw-w)/2).max(0),area.top+((ah-h)/2).max(0),w,h)
    }
    const POS_PAGE: usize=220;
    const WINCC_PAGE: usize=221;
    const WINCC_SAVE: usize=222;
    const WINCC_RUN: usize=223;
    const WINCC_TIMER: usize=224;
    const WINCC_STATUS_TIMER: usize=251;
    const WINCC_LIST: usize=225;
    const WINCC_PICK_DEST: usize=226;
    const SCHEDULE_PAGE: usize=227;
    const SCHEDULE_CREATE: usize=242;
    const SCHEDULE_REFRESH: usize=243;
    const SCHEDULE_OPEN: usize=244;
    const SCHEDULE_RUN_POS: usize=245;
    const SCHEDULE_SAVE_POS: usize=246;
    struct ScheduleUi { widgets:Vec<HWND>, status:HWND, time:HWND, pos_minutes:HWND, cc_minutes:HWND, result:HWND }
    thread_local! {
        static SCHEDULE_UI: RefCell<Option<ScheduleUi>> = const { RefCell::new(None) };
        static PAGE: Cell<usize> = const { Cell::new(POS_PAGE) };
    }
    struct WinccUi {
        widgets: Vec<HWND>,
        db:HWND,smb:HWND,secret:HWND,result:HWND,retarget:HWND,auto:HWND,auto_selection:HWND,prefix:HWND,job_status:HWND,
        save:HWND,run:HWND,list:HWND,
        listing:Option<std::sync::mpsc::Receiver<Result<Vec<String>,String>>>,
        rx:Option<std::sync::mpsc::Receiver<(Option<bool>,String)>>,
        log:String,
        shown_status:Option<crate::wincc::JobStatus>,
    }
    thread_local! {
        static WINCC_UI: RefCell<Option<WinccUi>> = const { RefCell::new(None) };
    }
    unsafe fn edit(h:HWND)->Vec<u16>{
        let n=GetWindowTextLengthW(h).clamp(0,4096);
        let mut buf=vec![0;n as usize+1];
        let k=GetWindowTextW(h,buf.as_mut_ptr(),n+1).max(0);
        buf.truncate(k as usize);buf
    }
    fn choose(lang:Lang,zh:&'static str,en:&'static str,de:&'static str)->&'static str{
        match lang {Lang::ZhTw=>zh,Lang::En=>en,Lang::De=>de}
    }
    fn lang()->Lang {with_state(|s|s.lang).unwrap_or_default()}
    fn tr(zh:&'static str)->&'static str{
        let lang=lang();
        match zh {
            "自動選庫前綴"=>choose(lang,zh,"Auto-select prefix","Auto-Präfix"),
            "尚無新版備份執行紀錄"=>choose(lang,zh,"No run recorded by this version","Kein Lauf dieser Version erfasst"),
            "正式 WinCC 只讀。手動只選已結段的封存庫。"=>choose(lang,zh,"Read-only WinCC. Manually select closed archives.","WinCC nur lesend. Manuell geschlossene Archive wählen."),
            "POS 間隔（分）"=>choose(lang,zh,"POS interval (min)","POS-Intervall (Min.)"),
            "儲存 POS 間隔"=>choose(lang,zh,"Save POS interval","POS-Intervall sichern"),
            "WinCC 間隔（分）"=>choose(lang,zh,"WinCC interval (min)","WinCC-Intervall (Min.)"),
            "首次時間"=>choose(lang,zh,"First run time","Erster Start"),
            "HH:mm，留白可套用"=>choose(lang,zh,"HH:mm or blank","HH:mm oder leer"),
            "套用 WinCC 定期排程"=>choose(lang,zh,"Apply WinCC schedule","WinCC-Zeitplan setzen"),
            "請輸入 1–1440 的整數分鐘。"=>choose(lang,zh,"Enter a whole number from 1 to 1440.","Eine ganze Zahl von 1 bis 1440 eingeben."),
            "調整既有間隔時請將首次時間留白，以保留原觸發時間。"=>choose(lang,zh,"Leave start blank when updating an existing interval.","Beim Ändern des Intervalls die Startzeit leer lassen."),
            "1  POS 設定" => choose(lang,zh,"1  POS settings","1  POS-Setup"),
            "2  WinCC 設定" => choose(lang,zh,"2  WinCC settings","2  WinCC-Setup"),
            "3  排程設定" => choose(lang,zh,"3  Scheduling","3  Zeitplanung"),
            "關閉只離開設定。已啟用的排程照常在背景執行；不開 CMD。" => choose(lang,zh,"Close exits settings. Enabled tasks continue without CMD.","Schließen beendet nur die Einstellungen. Aufgaben laufen weiter."),
            "POS 設定儲存後，可安裝登入排程或立即啟動監控。" => choose(lang,zh,"Save POS settings, then install the logon task or start monitoring.","POS speichern, dann die Anmeldeaufgabe installieren oder die Überwachung starten."),
            "立即啟動 POS" => choose(lang,zh,"Start POS now","POS jetzt starten"),
            "重新查詢" => choose(lang,zh,"Refresh","Aktualisieren"),
            "工作排程器" => choose(lang,zh,"Task Scheduler","Zeitplaner"),
            "WinCC 每 15 分鐘檢查：填首次時間（HH:mm）；留白從下一分鐘開始。" => choose(lang,zh,"WinCC checks every 15 min. Enter a start time (HH:mm), or leave blank for next minute.","WinCC-Prüfung alle 15 Min. Startzeit (HH:mm); leer = nächste Minute."),
            "建立 WinCC 定期排程" => choose(lang,zh,"Create recurring WinCC task","WinCC-Intervallaufgabe anlegen"),
            "POS 與 WinCC 排程各自執行；設定依頁碼 1 → 2 → 3。" => choose(lang,zh,"Tasks run independently. Set up pages 1 → 2 → 3.","Aufgaben laufen getrennt. Einrichtung: Seiten 1 → 2 → 3."),
            "正式 WinCC 只讀。手動模式請選已結段的 TagLogging Fast。" => choose(lang,zh,"WinCC is read-only. In manual mode, select closed TagLogging Fast segments.","WinCC nur lesend. Manuell nur abgeschlossene TagLogging-Fast-Segmente wählen."),
            "資料庫完整名稱（多段以逗號分隔）" => choose(lang,zh,"Full database names (comma-separated)","Datenbanknamen (durch Kommas getrennt)"),
            "列出資料庫" => choose(lang,zh,"List databases","Datenbanken"),
            "備份目的資料夾（本機或 SMB UNC）" => choose(lang,zh,"Backup folder (local or SMB UNC)","Sicherungsordner (lokal oder SMB-UNC)"),
            "瀏覽資料夾" => choose(lang,zh,"Browse folders","Ordner wählen"),
            "32 位元 ODBC 連線字串（遮蔽；留白保留現有設定）" => choose(lang,zh,"32-bit ODBC string (masked; leave blank to keep saved value)","32-Bit-ODBC-Zeichenfolge (verdeckt; leer = Wert behalten)"),
            "儲存設定" => choose(lang,zh,"Save settings","Einstellungen speichern"),
            "立即備份" => choose(lang,zh,"Back up now","Jetzt sichern"),
            "確認將待傳 ZIP 改送上方目的資料夾" => choose(lang,zh,"Send queued ZIPs to the new folder above","Wartende ZIPs an den neuen Ordner senden"),
            "自動選庫：用唯讀帳號匯出較早的歷史（不勾選＝手動）" => choose(lang,zh,"Auto-select: export older history with a read-only account","Automatisch: ältere Historie mit Lesekonto exportieren"),
            "本輪自動選庫：尚未執行" => choose(lang,zh,"Auto-selection: not run","Automatische Auswahl: noch nicht ausgeführt"),
            "目前沿用舊版唯讀庫條件。按「儲存設定」可啟用新的自動歷史模式。" => choose(lang,zh,"Legacy auto-selection is active. Save settings to enable automatic history export.","Alte automatische Auswahl aktiv. Speichern aktiviert den automatischen Historienexport."),
            "先手動驗證，再建立 Windows 工作排程。" => choose(lang,zh,"Verify a manual run before creating a task on page 3.","Erst manuell prüfen, dann auf Seite 3 eine Aufgabe anlegen."),
            "先完成 1 POS 設定，再到 2 WinCC 設定。排程統一在第 3 頁；關閉不會建立排程。" => choose(lang,zh,"Set up 1 POS, then 2 WinCC. Manage both tasks on page 3. Closing does not create a task.","Erst 1 POS, dann 2 WinCC einrichten. Aufgaben auf Seite 3 verwalten. Schließen legt keine Aufgabe an."),
            "選擇備份目的資料夾" => choose(lang,zh,"Choose a backup folder","Sicherungsordner auswählen"),
            "無法啟動清單回報。" => choose(lang,zh,"Could not start status updates.","Statusmeldungen konnten nicht gestartet werden."),
            "無法啟動資料庫查詢。" => choose(lang,zh,"Could not start the database query.","Datenbankabfrage konnte nicht gestartet werden."),
            "正在列出目前帳號可存取的封存，尚未讀取資料表或備份。" => choose(lang,zh,"Listing accessible archives. No table data is read or backed up.","Zugängliche Archive werden aufgelistet. Keine Tabellendaten werden gelesen oder gesichert."),
            "已建立目的資料夾並儲存設定。請先手動驗證。" => choose(lang,zh,"Folder created and settings saved. Verify with a manual backup first.","Ordner erstellt und Einstellungen gespeichert. Zuerst manuell prüfen."),
            "目的資料夾已存在，設定已儲存。請先手動驗證。" => choose(lang,zh,"Existing folder: settings saved. Verify with a manual backup first.","Ordner vorhanden, Einstellungen gespeichert. Zuerst manuell prüfen."),
            "本輪自動選庫：正在列出可讀的庫…" => choose(lang,zh,"Listing readable databases…","Lesbare Datenbanken werden aufgelistet …"),
            "本輪使用手動選庫" => choose(lang,zh,"Using manual selection","Manuelle Auswahl aktiv"),
            "未能啟動進度回報；備份未開始。" => choose(lang,zh,"Could not start status updates. No backup started.","Statusmeldungen konnten nicht gestartet werden. Keine Sicherung gestartet."),
            "本輪結束。" => choose(lang,zh,"Backup run ended.","Sicherungslauf beendet."),
            "本輪未完成，請查看原因。" => choose(lang,zh,"Backup incomplete; see the log.","Sicherung unvollständig; siehe Protokoll."),
            "無法啟動備份。" => choose(lang,zh,"Could not start the backup.","Sicherung konnte nicht gestartet werden."),
            "正在備份，請勿關閉視窗。" => choose(lang,zh,"Backup running. Keep this window open.","Sicherung läuft. Fenster geöffnet lassen."),
            "背景清單查詢中止" => choose(lang,zh,"Database listing stopped unexpectedly","Datenbankliste unerwartet abgebrochen"),
            "背景備份異常結束。" => choose(lang,zh,"Backup stopped unexpectedly.","Sicherung unerwartet beendet."),
            "本輪補傳既有 ZIP，未重新選庫" => choose(lang,zh,"Retrying queued ZIPs; no new database selection","Wartende ZIPs erneut übertragen; keine neue Datenbankauswahl"),
            "未查到（也可能是權限不足）" => choose(lang,zh,"Not found or access denied","Nicht gefunden oder kein Zugriff"),
            "已有工作；動作不是此版 EXE，請到工作排程器核對" => choose(lang,"已有工作，請確認 EXE","Existing task: check EXE","Aufgabe vorhanden: EXE prüfen"),
            "已停用" => choose(lang,zh,"Disabled","Deaktiviert"),
            "已登記；下次執行請看工作排程器" => choose(lang,"已登記","Registered","Registriert"),
            "已儲存設定" => choose(lang,zh,"Settings saved","Einstellungen gespeichert"),
            "尚未儲存完整設定" => choose(lang,zh,"Settings incomplete","Einstellungen unvollständig"),
            "已重新查詢排程；登記成功不等於備份完成。" => choose(lang,zh,"Task list refreshed; registration does not prove a backup succeeded.","Aufgaben aktualisiert; Registrierung bestätigt keine erfolgreiche Sicherung."),
            "請在工作排程器核對帳號、觸發及上次執行結果。" => choose(lang,zh,"Check the account, triggers and last result in Task Scheduler.","Konto, Auslöser und letztes Ergebnis in der Aufgabenplanung prüfen."),
            "請先安裝 POS 登入排程。" => choose(lang,zh,"First install the POS logon task.","Zuerst die POS-Anmeldeaufgabe installieren."),
            "現有 POS 工作不指向此版或定義不同；未啟動。" => choose(lang,zh,"The POS task definition does not match this version. Not started.","Die POS-Aufgabe passt nicht zu dieser Version. Nicht gestartet."),
            "已向排程器送出 POS 啟動要求；請在 POS 日誌確認已開始監控。" => choose(lang,zh,"POS start requested. Check the POS log for confirmation.","POS-Start angefordert. Bestätigung im POS-Protokoll prüfen."),
            "請先在第二頁儲存 WinCC 連線設定。" => choose(lang,zh,"Save the WinCC connection on page 2 first.","Zuerst die WinCC-Verbindung auf Seite 2 speichern."),
            "已有同名 WinCC 排程，未覆蓋；請至工作排程器調整既有工作。" => choose(lang,zh,"The task already exists and was not overwritten. Edit it in Task Scheduler.","Aufgabe vorhanden und nicht überschrieben. In der Aufgabenplanung bearbeiten."),
            "首次時間格式為 HH:mm；也可留白。" => choose(lang,zh,"Use HH:mm for the start time, or leave it blank.","Startzeit als HH:mm eingeben oder leer lassen."),
            "系統日期超出可排程範圍" => choose(lang,zh,"System date is outside the supported range","Systemdatum außerhalb des gültigen Bereichs"),
            "找不到目前 Windows 帳號，未建立排程。" => choose(lang,zh,"Windows account not found. Task was not created.","Windows-Konto nicht gefunden. Aufgabe wurde nicht angelegt."),
            "Windows 已接受建立，但尚未能讀回；請到工作排程器核對，不要重複建立。" => choose(lang,zh,"Windows accepted the task, but it could not be read back. Check Task Scheduler; do not recreate it.","Windows hat die Aufgabe angenommen, aber sie konnte nicht gelesen werden. Bitte prüfen und nicht erneut anlegen."),
            "WinCC 排程已建立，但讀回的路徑、啟用狀態或時間有落差，請到工作排程器核對。" => choose(lang,zh,"Task was created but path, status or time differs. Check Task Scheduler.","Aufgabe erstellt, aber Pfad, Status oder Uhrzeit weichen ab. Bitte prüfen."),
            "不明排程操作" => choose(lang,zh,"Unknown scheduling action","Unbekannte Planungsaktion"),
            "工作排程器未接受要求。" => choose(lang,zh,"Task Scheduler did not accept the request.","Aufgabenplanung hat die Anforderung nicht angenommen."),
            "無法執行 Windows 工作排程器。" => choose(lang,zh,"Could not run Task Scheduler.","Aufgabenplanung konnte nicht ausgeführt werden."),
            "請先在第一頁儲存至少一組 POS 備份設定。" => choose(lang,zh,"Save at least one POS backup pair on page 1 first.","Zuerst mindestens ein POS-Sicherungspaar auf Seite 1 speichern."),
            _=>zh
        }
    }
    thread_local! {
        static LABELS: RefCell<Vec<(HWND,&'static str)>> = const { RefCell::new(Vec::new()) };
    }
    unsafe fn label(hwnd:HWND,class:&str,zh:&'static str,style:u32,id:usize,rect:(i32,i32,i32,i32))->HWND {
        let h=control(hwnd,class,tr(zh),style,id,rect);
        if !zh.is_empty(){LABELS.with(|ls|ls.borrow_mut().push((h,zh)));}
        h
    }
    fn is_pos_schedule(id:usize)->bool {
        matches!(id,BTN_INSTALL|BTN_UNINSTALL|BTN_VERIFY)
    }
    unsafe fn page(selected:usize){
        PAGE.with(|p|p.set(selected));
        if let Some((status,result,buttons))=with_state(|s|(s.status,s.result,s.buttons.clone())){
            for (id,h) in buttons {
                let visible=match id { BTN_CLOSE=>selected!=WINCC_PAGE, BTN_LANG_ZH|BTN_LANG_EN|BTN_LANG_DE=>selected==SCHEDULE_PAGE, id if is_pos_schedule(id)=>selected==SCHEDULE_PAGE, _=>selected==POS_PAGE };
                ShowWindow(h,if visible{SW_SHOW}else{SW_HIDE});
            }
            for h in [status,result] {ShowWindow(h,if selected==POS_PAGE{SW_SHOW}else{SW_HIDE});}
        }
        WINCC_UI.with(|c|{if let Some(w)=c.borrow().as_ref(){
            for &h in &w.widgets{ShowWindow(h,if selected==WINCC_PAGE{SW_SHOW}else{SW_HIDE});}
        }});
        SCHEDULE_UI.with(|c|{if let Some(w)=c.borrow().as_ref(){
            for &h in &w.widgets{ShowWindow(h,if selected==SCHEDULE_PAGE{SW_SHOW}else{SW_HIDE});}
        }});
        if selected==SCHEDULE_PAGE { schedule_refresh(); }
        if selected==WINCC_PAGE {wincc_refresh_status();}
    }
    unsafe fn make_schedule(hwnd:HWND) {
        let (w,h)=client_layout(hwnd);
        let mut widgets=Vec::new();
        let mut add=|class,label,style,id,rect| {
            let h=self::label(hwnd,class,label,style,id,rect);widgets.push(h);h
        };
        let rect=schedule_inputs(w,h);
        let row=schedule_row(w,227);
        add("STATIC","關閉只離開設定。已啟用的排程照常在背景執行；不開 CMD。",0,0,rect[0]);
        let status=add("STATIC","",0,0,rect[1]);
        add("BUTTON","立即啟動 POS",WS_TABSTOP,SCHEDULE_RUN_POS,row[0]);
        add("BUTTON","重新查詢",WS_TABSTOP,SCHEDULE_REFRESH,row[1]);
        add("BUTTON","工作排程器",WS_TABSTOP,SCHEDULE_OPEN,row[2]);
        add("STATIC","POS 間隔（分）",0,0,rect[2]);
        let pos_minutes=add("EDIT","",WS_BORDER|WS_TABSTOP|ES_NUMBER as u32,249,rect[3]);
        add("BUTTON","儲存 POS 間隔",WS_TABSTOP,SCHEDULE_SAVE_POS,rect[4]);
        add("STATIC","WinCC 間隔（分）",0,0,rect[5]);
        let cc_minutes=add("EDIT","",WS_BORDER|WS_TABSTOP|ES_NUMBER as u32,250,rect[6]);
        add("STATIC","首次時間",0,0,rect[8]);
        let time=add("EDIT","",WS_BORDER|WS_TABSTOP|ES_AUTOHSCROLL as u32,247,rect[9]);
        add("STATIC","HH:mm，留白可套用",0,0,rect[10]);
        add("BUTTON","套用 WinCC 定期排程",WS_TABSTOP,SCHEDULE_CREATE,rect[7]);
        SendMessageW(time,0x00c5,5,0);
        for h in [pos_minutes,cc_minutes]{SendMessageW(h,0x00c5,4,0);}
        let result=add("EDIT","",ES_MULTILINE as u32|ES_READONLY as u32|WS_VSCROLL|WS_BORDER|WS_TABSTOP,248,rect[11]);
        set_text(result,tr("POS 與 WinCC 排程各自執行；設定依頁碼 1 → 2 → 3。"));
        let minutes=with_state(|s|fs::read_to_string(&s.config_path).ok().map(|v|parse_config(&v).0.pos_check_minutes)).flatten().unwrap_or(DEFAULT_CHECK_MINUTES);
        let cc=with_state(|s|query_task(&*s.logger,WINCC_TASK).as_deref().and_then(read_task_minutes)).flatten().unwrap_or(DEFAULT_CHECK_MINUTES);
        set_text(pos_minutes,&minutes.to_string());
        set_text(cc_minutes,&cc.to_string());
        SCHEDULE_UI.with(|c|*c.borrow_mut()=Some(ScheduleUi{widgets,status,time,pos_minutes,cc_minutes,result}));
    }
    fn query_task(logger:&Logger,name:&str)->Option<String>{
        match run_schtasks(logger,&["/Query".into(),"/TN".into(),name.into(),"/XML".into()]) {
            Some((true,xml))=>Some(xml),_=>None
        }
    }
    fn read_task_minutes(xml:&str)->Option<u64>{
        let raw=extract_xml_element(xml,"Interval")?;
        if raw=="P1D" {return Some(1440);}
        let mut rest=raw.strip_prefix("PT")?;
        let mut total=0u64;
        let mut seen=false;
        if let Some((hours,tail))=rest.split_once('H'){
            total=hours.parse::<u64>().ok()?.checked_mul(60)?;
            rest=tail;
            seen=true;
        }
        if let Some((minutes,tail))=rest.split_once('M'){
            total=total.checked_add(minutes.parse().ok()?)?;
            rest=tail;
            seen=true;
        }
        if !seen || (!rest.is_empty()&&rest!="0S") {return None;}
        parse_check_minutes(&total.to_string())
    }
    fn schedule_summary(xml:Option<&str>,exe:Option<&Path>,arg:&str)->String {
        let Some(xml)=xml else{return tr("未查到（也可能是權限不足）").into()};
        let cmd=extract_task_command(xml);
        let matches=cmd.as_deref().zip(exe).is_some_and(|(a,b)| a.eq_ignore_ascii_case(&b.to_string_lossy()));
        if !matches || extract_xml_element(xml,"Arguments").as_deref().map(str::trim)!=Some(arg) {
            return tr("已有工作；動作不是此版 EXE，請到工作排程器核對").into();
        }
        let suffix=extract_xml_element(xml,"StartBoundary").and_then(|s|s.get(11..16).map(str::to_owned)).map(|s|choose(lang(),"（起始 {}）"," (start {})"," (Start {})").replace("{}",&s)).unwrap_or_default();
        let settings=extract_xml_element(xml,"Settings").unwrap_or_default();
        let state=if extract_xml_element(&settings,"Enabled").as_deref()==Some("false") {tr("已停用")} else {tr("已登記；下次執行請看工作排程器")};
        let freq=read_task_minutes(xml).map(|m|choose(lang()," / {} 分"," / {} min"," / {} Min.").replace("{}",&m.to_string())).unwrap_or_default();
        format!("{state}{suffix}{freq}")
    }
    unsafe fn schedule_refresh() {
        let Some((ptr,dir,path))=with_state(|s|(s.logger,s.dir.clone(),s.config_path.clone())) else{return};
        let logger=&*ptr;
        let pos_count=configured_pairs(&path).len();
        let win=dir.join("WinCC-Backup");
        let saved=crate::wincc::Config::load(&win).is_ok()&&win.join("WinCC-Backup.dpapi").is_file();
        let exe=std::env::current_exe().ok();
        let pos=query_task(logger,AUTOSTART_TASK_NAME);
        let cc=query_task(logger,WINCC_TASK);
        let (pos_state, win_state)=(schedule_summary(pos.as_deref(),exe.as_deref(),"--background"),schedule_summary(cc.as_deref(),exe.as_deref(),"--wincc-run"));
        let saved=if saved{tr("已儲存設定")}else{tr("尚未儲存完整設定")};
        let summary=match lang(){
            Lang::ZhTw=>format!("1 POS：已儲存 {pos_count} 組。2 WinCC：{saved}。\r\nPOS 排程：{pos_state}\r\nWinCC 排程：{win_state}"),
            Lang::En=>format!("1 POS: {pos_count} saved pair(s). 2 WinCC: {saved}.\r\nPOS task: {pos_state}\r\nWinCC task: {win_state}"),
            Lang::De=>format!("1 POS: {pos_count} Paar(e). 2 WinCC: {saved}.\r\nPOS-Aufgabe: {pos_state}\r\nWinCC-Aufgabe: {win_state}"),
        };
        SCHEDULE_UI.with(|c|if let Some(s)=c.borrow().as_ref(){set_text(s.status,&summary);});
    }
    unsafe fn schedule_click(id:usize) {
        let Some((ptr,dir))=with_state(|s|(s.logger,s.dir.clone())) else{return};
        let logger=&*ptr;
        let result=(||->Result<String,String>{
            match id {
                SCHEDULE_SAVE_POS=>{
                    let path=with_state(|s|s.config_path.clone()).ok_or("No POS config path")?;
                    let minutes=SCHEDULE_UI.with(|c|c.borrow().as_ref().and_then(|s|parse_check_minutes(&String::from_utf16_lossy(&edit(s.pos_minutes))))).ok_or(tr("請輸入 1–1440 的整數分鐘。"))?;
                    let mut cfg=match fs::read_to_string(&path){
                        Ok(text)=>{let (cfg,errors)=parse_config(&text);if !errors.is_empty(){return Err(errors.join("\r\n"));} cfg},
                        Err(e) if e.kind()==io::ErrorKind::NotFound=>default_config(),
                        Err(e)=>return Err(e.to_string())
                    };
                    cfg.pos_check_minutes=minutes;
                    save_config_atomic(&path,&cfg).map_err(|e|e.to_string())?;
                    Ok(choose(lang(),"POS 檢查間隔已儲存：{} 分鐘。","POS check interval saved: {} min.","POS-Prüfintervall gespeichert: {} Min.").replace("{}",&minutes.to_string()))
                }
                SCHEDULE_REFRESH=>Ok(tr("已重新查詢排程；登記成功不等於備份完成。").into()),
                SCHEDULE_OPEN=>std::process::Command::new("mmc.exe").arg("taskschd.msc").spawn().map(|_|tr("請在工作排程器核對帳號、觸發及上次執行結果。").into()).map_err(|e|e.to_string()),
                SCHEDULE_RUN_POS=>{
                    let xml=query_task(logger,AUTOSTART_TASK_NAME).ok_or(tr("請先安裝 POS 登入排程。"))?;
                    if !verify_task_definition(&xml,&std::env::current_exe().map_err(|e|e.to_string())?,&dir).iter().all(|i|i.pass) {
                        return Err(tr("現有 POS 工作不指向此版或定義不同；未啟動。").into());
                    }
                    schtasks_ok(logger,&schtasks_run_args())?;
                    Ok(tr("已向排程器送出 POS 啟動要求；請在 POS 日誌確認已開始監控。").into())
                }
                SCHEDULE_CREATE=>{
                    let work=dir.join("WinCC-Backup");
                    let config=crate::wincc::Config::load(&work).map_err(|e|e.to_string())?;
                    if !work.join("WinCC-Backup.dpapi").is_file() {return Err(tr("請先在第二頁儲存 WinCC 連線設定。").into());}
                    config.verify_ui_mode(config.automatic,false).map_err(|e|e.to_string())?;
                    let minutes=SCHEDULE_UI.with(|c|c.borrow().as_ref().and_then(|s|parse_check_minutes(&String::from_utf16_lossy(&edit(s.cc_minutes))))).ok_or(tr("請輸入 1–1440 的整數分鐘。"))?;
                    let existing=query_task(logger,WINCC_TASK);
                    let input=SCHEDULE_UI.with(|c|c.borrow().as_ref().map(|s|String::from_utf16_lossy(&edit(s.time))).unwrap_or_default());
                    let now=Local::now().naive_local();
                    let first=if input.trim().is_empty(){
                        let next=now.checked_add_signed(chrono::Duration::minutes(1)).ok_or("Invalid clock")?;
                        next.date().and_hms_opt(chrono::Timelike::hour(&next),chrono::Timelike::minute(&next),0).ok_or("Invalid clock")?
                    }else{
                        let time=schedule_time(&input).ok_or(tr("首次時間格式為 HH:mm；也可留白。"))?;
                        let day=if now.date().and_time(time)<=now {now.date().succ_opt().ok_or(tr("系統日期超出可排程範圍"))?}else{now.date()};
                        day.and_time(time)
                    };
                    let user=current_user_id().ok_or(tr("找不到目前 Windows 帳號，未建立排程。"))?;
                    let exe=std::env::current_exe().map_err(|e|e.to_string())?;
                    let (xml,anchor,replace)=if let Some(old)=existing {
                        if extract_xml_element(&old,"Description").as_deref()!=Some(MANAGED_WINCC_TASK)
                            || extract_xml_element(&old,"Arguments").as_deref()!=Some("--wincc-run")
                            || !extract_task_command(&old).is_some_and(|v|paths_equal(&v,&exe.to_string_lossy()))
                            || extract_xml_element(&old,"LogonType").as_deref()!=Some("InteractiveToken")
                            || read_task_minutes(&old).is_none(){
                            return Err(tr("已有同名 WinCC 排程，未覆蓋；請至工作排程器調整既有工作。").into());
                        }
                        if !input.trim().is_empty(){return Err(tr("調整既有間隔時請將首次時間留白，以保留原觸發時間。").into());}
                        let tag=extract_xml_element(&old,"Interval").ok_or("Missing interval")?;
                        let anchor=extract_xml_element(&old,"StartBoundary").ok_or("Missing start boundary")?;
                        let backup=work.join(format!("WinCC-Task-Previous-{}.xml",Local::now().format("%Y%m%d-%H%M%S%.3f")));
                        let mut f=OpenOptions::new().write(true).create_new(true).open(backup).map_err(|e|e.to_string())?;
                        f.write_all(&encode_utf16le_bom(&old)).map_err(|e|e.to_string())?;
                        f.sync_all().map_err(|e|e.to_string())?;
                        (old.replacen(&format!("<Interval>{tag}</Interval>"),&format!("<Interval>PT{minutes}M</Interval>"),1),anchor,true)
                    }else{(wincc_periodic_xml(&exe,&dir,&user,first,minutes),first.format("%Y-%m-%dT%H:%M:%S").to_string(),false)};
                    let path=std::env::temp_dir().join(format!("wincc-schedule-{}.xml",std::process::id()));
                    let mut file=OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e|e.to_string())?;
                    let written=file.write_all(&encode_utf16le_bom(&xml));
                    drop(file);
                    let mut args=vec!["/Create".into(),"/TN".into(),WINCC_TASK.into(),"/XML".into(),path.to_string_lossy().into_owned()];
                    if replace{args.push("/F".into());}
                    let registered=written.map_err(|e|e.to_string()).and_then(|()|schtasks_ok(logger,&args));
                    let _=fs::remove_file(&path);
                    registered?;
                    let readback=query_task(logger,WINCC_TASK).ok_or(tr("Windows 已接受建立，但尚未能讀回；請到工作排程器核對，不要重複建立。"))?;
                    if !schedule_summary(Some(&readback),Some(&exe),"--wincc-run").starts_with(tr("已登記；下次執行請看工作排程器")) || !readback.contains(&anchor) || read_task_minutes(&readback)!=Some(minutes) {
                        return Err(tr("WinCC 排程已建立，但讀回的路徑、啟用狀態或時間有落差，請到工作排程器核對。").into());
                    }
                    let first=anchor.get(..16).unwrap_or(&anchor).replace("T"," ");
                    Ok(match lang(){
                        Lang::ZhTw=>format!("已核對 WinCC 排程：每 {minutes} 分鐘，首次 {first}。須登入同帳號。"),
                        Lang::En=>format!("WinCC task verified: every {minutes} minutes from {first}. Keep the same account signed in."),
                        Lang::De=>format!("WinCC-Aufgabe geprüft: alle {minutes} Minuten ab {first}. Dasselbe Konto angemeldet lassen."),
                    })
                }
                _=>Err(tr("不明排程操作").into())
            }
        })();
        let message=result.unwrap_or_else(|e|format!("{}: {e}",choose(lang(),"未完成","Not completed","Nicht abgeschlossen")));
        SCHEDULE_UI.with(|c|if let Some(s)=c.borrow().as_ref(){set_text(s.result,&message);});
        schedule_refresh();
    }
    fn schtasks_ok(logger:&Logger,args:&[String])->Result<(),String>{
        match run_schtasks(logger,args) {
            Some((true,_))=>Ok(()),
            Some((false,reason))=>Err(if reason.is_empty(){tr("工作排程器未接受要求。").into()}else{reason}),
            None=>Err(tr("無法執行 Windows 工作排程器。").into())
        }
    }
    fn job_status_line(s:&crate::wincc::JobStatus)->String{
        use crate::wincc::JobStage::*;
        let phase=match s.stage{
            Starting=>choose(lang(),"開始執行","Starting","Startet"),
            Checking=>choose(lang(),"檢查資料庫","Checking database","Datenbankprüfung"),
            Exporting=>choose(lang(),"匯出資料","Exporting","Datenexport"),
            Verifying=>choose(lang(),"核對並發佈 ZIP","Verifying ZIP","ZIP-Prüfung"),
            Retrying=>choose(lang(),"補傳待傳 ZIP","Retrying upload","ZIP-Übertragung"),
            Complete=>choose(lang(),"已完成，ZIP 已核對","Complete: ZIP verified","Fertig: ZIP geprüft"),
            Skipped=>choose(lang(),"已結束，未產出新 ZIP","Ended: no new ZIP","Beendet: keine neue ZIP"),
            Failed=>choose(lang(),"未完成，請查看日誌","Incomplete: see log","Fehlgeschlagen: siehe Log"),
        };
        let source=if s.scheduled{choose(lang(),"排程","Scheduled","Geplant")}else{choose(lang(),"手動","Manual","Manuell")};
        let progress=if s.stage.terminal(){""}else{choose(lang(),"（未完成）"," (not complete)"," (nicht fertig)")};
        format!("{source} · {phase}{progress} · {}",s.at)
    }
    unsafe fn wincc_refresh_status(){
        let Some(dir)=with_state(|s|s.dir.join("WinCC-Backup"))else{return};
        let status=crate::wincc::JobStatus::load(&dir);
        WINCC_UI.with(|c|if let Some(w)=c.borrow_mut().as_mut(){
            if status!=w.shown_status{
                if let Some(status)=&status{set_text(w.job_status,&job_status_line(status));}
                else if w.rx.is_none(){set_text(w.job_status,tr("尚無新版備份執行紀錄"));}
                w.shown_status=status;
            }
        });
    }
    unsafe fn set_log_tail(hwnd:HWND,value:&str){
        set_text(hwnd,value);
        // Native EDIT: move the caret to the end and scroll it into view,
        // without taking focus away from the form.
        let end=GetWindowTextLengthW(hwnd).max(0) as usize;
        SendMessageW(hwnd,0x00b1,end,end as isize); // EM_SETSEL
        SendMessageW(hwnd,0x00b7,0,0); // EM_SCROLLCARET
    }
    unsafe fn make_wincc(hwnd:HWND,dir:&Path){
        let config=crate::wincc::Config::load(&dir.join("WinCC-Backup")).ok();
        let mut widgets=Vec::new();
        let (w,h)=client_layout(hwnd);
        let mut add=|class:&str,label:&'static str,style:u32,id:usize,rect| {
            let h=self::label(hwnd,class,label,style,id,rect);widgets.push(h);h
        };
        add("STATIC","正式 WinCC 只讀。手動只選已結段的封存庫。",0,0,(20,51,w,26));
        add("STATIC","自動選庫前綴",0,0,(20,81,190,26));
        let prefix=add("EDIT","",WS_TABSTOP|WS_BORDER|ES_AUTOHSCROLL as u32,253,(210,78,w-190,31));
        set_text(prefix,config.as_ref().map(|c|c.auto_prefix.as_str()).unwrap_or(crate::wincc::DB_PREFIX));
        SendMessageW(prefix,0x00c5,80,0);
        add("STATIC","資料庫完整名稱（多段以逗號分隔）",0,0,(20,114,w-165,26));
        let list=add("BUTTON","列出資料庫",WS_TABSTOP,WINCC_LIST,(w-140,110,160,33));
        let db=add("COMBOBOX","",WS_TABSTOP|WS_VSCROLL|CBS_DROPDOWN as u32|CBS_AUTOHSCROLL as u32,231,(20,146,w,190));
        set_text(db,&config.as_ref().map(|c|c.databases.join(",")).unwrap_or_default());
        SendMessageW(db,CB_LIMITTEXT,4096,0);
        SendMessageW(db,CB_SETITEMHEIGHT,usize::MAX,26);
        SendMessageW(db,CB_SETITEMHEIGHT,0,26);
        add("STATIC","備份目的資料夾（本機或 SMB UNC）",0,0,(20,181,w-165,27));
        add("BUTTON","瀏覽資料夾",WS_TABSTOP,WINCC_PICK_DEST,(w-140,178,160,33));
        let smb=add("EDIT","",WS_TABSTOP|WS_BORDER|ES_AUTOHSCROLL as u32,232,(20,212,w,30));
        set_text(smb,&config.as_ref().map(|c|c.destination.to_string_lossy().into_owned()).unwrap_or_else(||crate::wincc::DEFAULT_SMB.to_owned()));
        add("STATIC","32 位元 ODBC 連線字串（遮蔽；留白保留現有設定）",0,0,(20,243,w,25));
        let secret=add("EDIT","",WS_TABSTOP|WS_BORDER|ES_PASSWORD as u32|ES_AUTOHSCROLL as u32,233,(20,269,w,30));
        for h in [smb,secret]{SendMessageW(h,0x00c5,4096,0);}
        let save=add("BUTTON","儲存設定",WS_TABSTOP,WINCC_SAVE,(20,301,220,37));
        let run=add("BUTTON","立即備份",WS_TABSTOP,WINCC_RUN,(250,301,185,37));
        let retarget=add("BUTTON","確認將待傳 ZIP 改送上方目的資料夾", WS_TABSTOP|BS_AUTOCHECKBOX as u32,235,(20,340,w,25));
        let auto=add("BUTTON","自動選庫：用唯讀帳號匯出較早的歷史（不勾選＝手動）",WS_TABSTOP|BS_AUTOCHECKBOX as u32,236,(20,367,w,26));
        SendMessageW(auto,0x00f1,usize::from(config.as_ref().is_some_and(|c|c.automatic)),0);
        let auto_selection=add("EDIT","",ES_READONLY as u32|ES_AUTOHSCROLL as u32|WS_BORDER|WS_TABSTOP,237,(20,394,w,28));
        set_text(auto_selection,tr("本輪自動選庫：尚未執行"));
        let job_status=add("EDIT","",ES_READONLY as u32|ES_AUTOHSCROLL as u32|WS_BORDER|WS_TABSTOP,254,(20,424,w,28));
        set_text(job_status,tr("尚無新版備份執行紀錄"));
        let log_y=454;
        let note=if config.as_ref().is_some_and(|c|c.automatic&&!c.auto_history) {
            "目前沿用舊版唯讀庫條件。按「儲存設定」可啟用新的自動歷史模式。"
        } else {
            "先手動驗證，再建立 Windows 工作排程。"
        };
        let result=add("EDIT","",ES_MULTILINE as u32|ES_READONLY as u32|WS_VSCROLL|WS_BORDER|WS_TABSTOP,234,(20,log_y,w,(h-log_y-5).max(18)));
        set_text(result,tr(note));
        WINCC_UI.with(|c|*c.borrow_mut()=Some(WinccUi{widgets,db,smb,secret,result,retarget,auto,auto_selection,prefix,job_status,save,run,list,listing:None,rx:None,log:String::new(),shown_status:None}));

    }
    unsafe fn wincc_click(hwnd:HWND,id:usize){

        if id==WINCC_PICK_DEST{
            let field=WINCC_UI.with(|c|c.borrow().as_ref().filter(|w|w.rx.is_none()&&w.listing.is_none()).map(|w|w.smb));
            if let Some(field)=field{
                if let Some(folder)=rfd::FileDialog::new().set_title(tr("選擇備份目的資料夾")).pick_folder(){
                    set_text(field,&folder.to_string_lossy());
                }
            }
            return;
        }
        let Some(dir)=with_state(|s|s.dir.join("WinCC-Backup")) else{return;};
        WINCC_UI.with(|c| {
            let mut c=c.borrow_mut();let Some(w)=c.as_mut() else{return;};
            if w.rx.is_some() || w.listing.is_some(){return;}
            if id==WINCC_LIST{
                let prefix=match crate::wincc::normalize_db_prefix(&String::from_utf16_lossy(&edit(w.prefix))){
                    Ok(value)=>value,
                    Err(e)=>{set_text(w.result,&e.to_string());return;}
                };
                let (tx,rx)=std::sync::mpsc::channel();
                if SetTimer(hwnd,WINCC_TIMER,250,None)==0{set_text(w.result,tr("無法啟動清單回報。"));return;}
                let secret=edit(w.secret);
                let worker=std::thread::Builder::new().name("wincc-list".into()).spawn(move||{
                    let _=tx.send(crate::wincc::list_databases(&dir,secret,&prefix).map_err(|e|e.to_string()));
                });
                if worker.is_err(){KillTimer(hwnd,WINCC_TIMER);set_text(w.result,tr("無法啟動資料庫查詢。"));return;}
                w.listing=Some(rx);
                for h in [w.save,w.run,w.list]{EnableWindow(h,0);}
                set_text(w.result,tr("正在列出目前帳號可存取的封存，尚未讀取資料表或備份。"));
            }else if id==WINCC_SAVE {
                let res=(|| -> Result<bool,Box<dyn std::error::Error>> {
                    let cfg=crate::wincc::Config::parse_with_prefix(&String::from_utf16_lossy(&edit(w.db)),&String::from_utf16_lossy(&edit(w.smb)),SendMessageW(w.auto,0x00f0,0,0)==1,&String::from_utf16_lossy(&edit(w.prefix)))?;
                    fs::create_dir_all(&dir)?;
                    let _lock=crate::wincc::acquire(&dir)?;
                    let move_queue=SendMessageW(w.retarget,0x00f0,0,0)==1;
                    let mut created=false;
                    cfg.save(&dir,move_queue,||{
                        created=crate::wincc::prepare_destination(&dir,&cfg.destination)?;
                        Ok(())
                    })?;
                    set_text(w.prefix,&cfg.auto_prefix);
                    SendMessageW(w.retarget,0x00f1,0,0);
                    let mut value=edit(w.secret);set_text(w.secret,"");
                    if !value.is_empty(){crate::wincc::save_secret(&dir,&mut value)?;}
                    Ok(created)
                })();
                set_text(w.result,&match res{Ok(true)=>tr("已建立目的資料夾並儲存設定。請先手動驗證。").into(),Ok(false)=>tr("目的資料夾已存在，設定已儲存。請先手動驗證。").into(),Err(e)=>format!("{}: {e}",choose(lang(),"儲存未完成","Save failed","Speichern fehlgeschlagen"))});
            }else if id==WINCC_RUN{
                let checked_auto=SendMessageW(w.auto,0x00f0,0,0)==1;
                if let Err(e)=crate::wincc::Config::load(&dir).and_then(|c|{c.verify_ui_mode(checked_auto,crate::wincc::has_pending(&dir)?)?;c.verify_ui_prefix(&String::from_utf16_lossy(&edit(w.prefix)))}){
                    set_text(w.result,&format!("{}: {e}",choose(lang(),"未開始","Not started","Nicht gestartet")));return;
                }
                set_text(w.auto_selection,if checked_auto{tr("本輪自動選庫：正在列出可讀的庫…")}else{tr("本輪使用手動選庫")});
                let (tx,rx)=std::sync::mpsc::channel();
                if SetTimer(hwnd,WINCC_TIMER,250,None)==0{set_text(w.result,tr("未能啟動進度回報；備份未開始。"));return;}
                let worker=std::thread::Builder::new().name("wincc-backup".into()).spawn(move||{
                    let ok=run_wincc_job(&dir,false,|s|{let _=tx.send((None,s.into()));});
                    let _=tx.send((Some(ok),String::new()));
                });
                if worker.is_err(){KillTimer(hwnd,WINCC_TIMER);set_text(w.result,tr("無法啟動備份。"));return;}
                w.rx=Some(rx);w.log.clear();set_text(w.result,tr("正在備份，請勿關閉視窗。"));set_text(w.job_status,tr("正在備份，請勿關閉視窗。"));
                for h in [w.save,w.run,w.list]{EnableWindow(h,0);}
            }
        });
    }
    unsafe fn wincc_poll(hwnd:HWND){
        WINCC_UI.with(|c|{
            let mut c=c.borrow_mut();let Some(w)=c.as_mut() else{return;};
            if let Some(listing)=w.listing.as_ref(){
                let res=match listing.try_recv(){
                    Ok(v)=>v,Err(std::sync::mpsc::TryRecvError::Empty)=>return,
                    Err(std::sync::mpsc::TryRecvError::Disconnected)=>Err(tr("背景清單查詢中止").into())
                };
                w.listing=None;KillTimer(hwnd,WINCC_TIMER);
                for h in [w.save,w.run,w.list]{EnableWindow(h,1);}
                match res {
                    Ok(names)=>{
                        let previous=String::from_utf16_lossy(&edit(w.db));
                        SendMessageW(w.db,CB_RESETCONTENT,0,0);
                        for n in &names{SendMessageW(w.db,CB_ADDSTRING,0,wide(n).as_ptr() as isize);}
                        set_text(w.db,&previous);
                        let n=names.len();
                        let message=match lang(){
                            Lang::ZhTw=>format!("找到 {n} 個可存取的庫。請選擇已結段的庫再儲存；尚未備份。"),
                            Lang::En=>format!("Found {n} accessible databases. Select closed segments and save; no backup started."),
                            Lang::De=>format!("{n} zugängliche Datenbanken. Abgeschlossene Segmente wählen und speichern; keine Sicherung gestartet."),
                        };
                        set_text(w.result,&message);
                        if !names.is_empty() && IsWindowVisible(w.db)!=0 {SendMessageW(w.db,CB_SHOWDROPDOWN,1,0);}
                    }
                    Err(e)=>set_text(w.result,&format!("{}: {e}",choose(lang(),"清單查詢失敗","Database listing failed","Auflisten fehlgeschlagen"))),
                }
                return;
            }
            let Some(rx)=w.rx.as_ref() else{return;};
            loop {
                let (done,mut line)=match rx.try_recv(){
                    Ok(v)=>v,Err(std::sync::mpsc::TryRecvError::Empty)=>break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected)=>(Some(false),tr("背景備份異常結束。").into())
                };
                if let Some(ok)=done{
                    if line.is_empty(){line=if ok{tr("本輪結束。")}else{tr("本輪未完成，請查看原因。")}.into();}
                }
                if let Some(names)=line.strip_prefix("自動選庫結果："){set_text(w.auto_selection,&format!("{}: {names}",choose(lang(),"本輪自動選庫","Selected automatically","Automatisch ausgewählt")));}
                if line.starts_with("補傳本機 ZIP"){set_text(w.auto_selection,tr("本輪補傳既有 ZIP，未重新選庫"));}
                w.log.push_str(&line);w.log.push_str("\r\n");set_log_tail(w.result,&w.log);
                if let Some(ok)=done{
                    w.rx=None;
                    let done_line=if ok{tr("本輪結束。")}else{tr("本輪未完成，請查看原因。")};
                    set_text(w.job_status,done_line);
                    KillTimer(hwnd,WINCC_TIMER);for h in [w.save,w.run,w.list]{EnableWindow(h,1);}break;}
            }
        });
    }
    unsafe fn close_page(hwnd:HWND){
        if WINCC_UI.with(|c|c.borrow().as_ref().is_some_and(|w|w.rx.is_some()||w.listing.is_some())){page(WINCC_PAGE);return;}
        DestroyWindow(hwnd);
    }
    struct SettingsState {
        // Points at the caller's Logger; show() runs the message
        // loop synchronously, so the Logger outlives the window.
        logger: *const Logger,
        dir: PathBuf,
        config_path: PathBuf,
        status: HWND,
        result: HWND,
        buttons: Vec<(usize, HWND)>,
        lang: Lang,
        resident_running: bool,
    }

    thread_local! {
        static SETTINGS: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
    }

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain([0]).collect()
    }

    unsafe fn set_text(hwnd: HWND, text: &str) {
        if !hwnd.is_null() {
            SetWindowTextW(hwnd, wide(text).as_ptr());
        }
    }

    unsafe fn control(
        parent: HWND,
        class: &str,
        label: &str,
        style: u32,
        id: usize,
        rect: (i32, i32, i32, i32),
    ) -> HWND {
        let instance = GetModuleHandleW(null());
        let hwnd = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            parent,
            id as _,
            instance,
            null(),
        );
        if !hwnd.is_null() {
            SendMessageW(
                hwnd,
                WM_SETFONT_MSG,
                {let font=UI_FONT.with(|f|f.get());
                 if font.is_null(){GetStockObject(DEFAULT_GUI_FONT) as usize}else{font as usize}},
                1,
            );
        }
        hwnd
    }

    fn with_state<R>(f: impl FnOnce(&SettingsState) -> R) -> Option<R> {
        SETTINGS.with(|cell| cell.borrow().as_ref().map(f))
    }

    fn button_label_key(id: usize) -> Option<&'static str> {
        match id {
            BTN_INSTALL => Some("btn_install"),
            BTN_UNINSTALL => Some("btn_uninstall"),
            BTN_VERIFY => Some("btn_verify"),
            BTN_RESELECT => Some("btn_reselect"),
            BTN_ADD => Some("btn_add"),
            BTN_ADD_FOLDER => Some("btn_add_folder"),
            BTN_OPEN_LOG => Some("btn_open_log"),
            BTN_CLOSE => Some("btn_close"),
            _ => None,
        }
    }

    unsafe fn refresh_status() {
        let Some((logger_ptr, status, lang, config_path, dir)) = with_state(|state| {
            (
                state.logger,
                state.status,
                state.lang,
                state.config_path.clone(),
                state.dir.clone(),
            )
        }) else {
            return;
        };
        // SAFETY: logger pointer valid for the window's lifetime
        // (see SettingsState); no RefCell borrow is held here.
        let logger = unsafe { &*logger_ptr };
        let _ = logger;
        let pairs = configured_pairs(&config_path);
        let mut text = ui_text(lang, "pairs_count").replacen("{}", &pairs.len().to_string(), 1);
        if let Some(summary) = read_last_failure(&dir) {
            text = format!(
                "{}\r\n{}",
                text,
                ui_text(lang, "last_failure").replacen("{}", &summary, 1)
            );
        }
        set_text(status, &text);
    }

    unsafe fn set_result(text: &str) {
        let target=if PAGE.with(|p|p.get())==SCHEDULE_PAGE{
            SCHEDULE_UI.with(|c|c.borrow().as_ref().map(|s|s.result))
        }else{with_state(|s|s.result)};
        if let Some(result) = target {
            set_text(result, text);
            UpdateWindow(result);
        }
    }

    unsafe fn set_buttons_enabled(enabled: bool) {
        let buttons = with_state(|state| state.buttons.clone()).unwrap_or_default();
        for (_id, button) in buttons {
            EnableWindow(button, if enabled { 1 } else { 0 });
        }
        SCHEDULE_UI.with(|c|if let Some(s)=c.borrow().as_ref(){
            for &h in &s.widgets{EnableWindow(h,i32::from(enabled));}
        });
    }

    unsafe fn on_button(id: usize, hwnd: HWND) {
        let Some((logger_ptr, dir, config_path, lang)) = with_state(|state| {
            (
                state.logger,
                state.dir.clone(),
                state.config_path.clone(),
                state.lang,
            )
        }) else {
            return;
        };
        // SAFETY: logger pointer valid for the window's lifetime;
        // no RefCell borrow is held across these calls, which may
        // open dialogs or run schtasks for several seconds.
        let logger = unsafe { &*logger_ptr };
        match id {
            BTN_INSTALL => {
                if configured_pairs(&config_path).is_empty(){set_result(tr("請先在第一頁儲存至少一組 POS 備份設定。"));return;}
                set_buttons_enabled(false);
                set_result(ui_text(lang, "installing"));
                let ok = install_autostart(logger);
                set_result(ui_text(
                    lang,
                    if ok { "install_ok" } else { "install_fail" },
                ));
                refresh_status();
                schedule_refresh();
                set_buttons_enabled(true);
            }
            BTN_UNINSTALL => {
                set_buttons_enabled(false);
                set_result(ui_text(lang, "removing"));
                let ok = uninstall_autostart(logger);
                set_result(ui_text(
                    lang,
                    if ok { "remove_ok" } else { "remove_fail" },
                ));
                refresh_status();
                schedule_refresh();
                set_buttons_enabled(true);
            }
            BTN_VERIFY => {
                set_buttons_enabled(false);
                set_result(ui_text(lang, "verifying"));
                let (ok, lines) = verify_autostart_report(logger, &dir);
                let mut text = lines.join("\r\n");
                text.push_str(ui_text(
                    lang,
                    if ok { "verify_ok" } else { "verify_fail" },
                ));
                set_result(&text);
                refresh_status();
                schedule_refresh();
                set_buttons_enabled(true);
            }
            BTN_RESELECT => {
                set_buttons_enabled(false);
                let current = fs::read_to_string(&config_path)
                    .ok()
                    .map(|text| parse_config(&text).0);
                let own = own_files(&dir, &config_path);
                match select_paths(current.as_ref(), &own) {
                    Some((selected, skipped_own, skipped_nested, 0)) => {
                        let mut text =
                            String::from(ui_text(lang, "reselect_none_valid"));
                        for own_file in &skipped_own {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "own_skipped").replacen(
                                    "{}",
                                    &own_file.display().to_string(),
                                    1
                                )
                            ));
                        }
                        for (source, destination) in &skipped_nested {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "nested_skipped")
                                    .replacen("{}", &source.display().to_string(), 1)
                                    .replacen("{}", &destination.display().to_string(), 1)
                            ));
                        }
                        let _ = selected;
                        set_result(&text);
                    }
                    Some((selected, skipped_own, skipped_nested, _picked)) => {
                        match save_config_atomic(&config_path, &selected) {
                            Ok(()) => {
                                for pair in &selected.pairs {
                                    logger.log(&format!(
                                        "Saved config (settings window): {} -> {}",
                                        pair.source_file.display(),
                                        pair.nas_folder.display()
                                    ));
                                }
                                let mut text =
                                    String::from(ui_text(lang, "reselect_saved"));
                                for own_file in &skipped_own {
                                    text.push_str(&format!(
                                        "\r\n{}",
                                        ui_text(lang, "own_skipped").replacen(
                                            "{}",
                                            &own_file.display().to_string(),
                                            1
                                        )
                                    ));
                                }
                                for (source, destination) in &skipped_nested {
                                    text.push_str(&format!(
                                        "\r\n{}",
                                        ui_text(lang, "nested_skipped")
                                            .replacen("{}", &source.display().to_string(), 1)
                                            .replacen("{}", &destination.display().to_string(), 1)
                                    ));
                                }
                                set_result(&text);
                            }
                            Err(e) => {
                                logger.log(&format!(
                                    "Failed to save config {}: {}",
                                    config_path.display(),
                                    e
                                ));
                                set_result(ui_text(lang, "save_fail"));
                            }
                        }
                    }
                    None => set_result(ui_text(lang, "reselect_cancelled")),
                }
                refresh_status();
                set_buttons_enabled(true);
            }
            BTN_ADD | BTN_ADD_FOLDER => {
                set_buttons_enabled(false);
                let mode = if id == BTN_ADD_FOLDER {
                    PickMode::Folders
                } else {
                    PickMode::Files
                };
                match append_via_dialogs(logger, &config_path, mode) {
                    Ok(outcome) if outcome.added.is_empty() => {
                        let mut text = String::from(ui_text(lang, "add_none"));
                        for duplicate in &outcome.skipped_duplicates {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "add_skipped").replacen(
                                    "{}",
                                    &duplicate.display().to_string(),
                                    1
                                )
                            ));
                        }
                        for own_file in &outcome.skipped_own {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "own_skipped").replacen(
                                    "{}",
                                    &own_file.display().to_string(),
                                    1
                                )
                            ));
                        }
                        for (source, destination) in &outcome.skipped_nested {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "nested_skipped")
                                    .replacen("{}", &source.display().to_string(), 1)
                                    .replacen("{}", &destination.display().to_string(), 1)
                            ));
                        }
                        set_result(&text);
                    }
                    Ok(outcome) => {
                        let mut text = ui_text(lang, "add_ok")
                            .replacen("{}", &outcome.added.len().to_string(), 1);
                        for pair in &outcome.added {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "add_added")
                                    .replacen(
                                        "{}",
                                        &pair.source_file.display().to_string(),
                                        1
                                    )
                                    .replacen(
                                        "{}",
                                        &pair.nas_folder.display().to_string(),
                                        1
                                    )
                            ));
                        }
                        for duplicate in &outcome.skipped_duplicates {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "add_skipped").replacen(
                                    "{}",
                                    &duplicate.display().to_string(),
                                    1
                                )
                            ));
                        }
                        for own_file in &outcome.skipped_own {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "own_skipped").replacen(
                                    "{}",
                                    &own_file.display().to_string(),
                                    1
                                )
                            ));
                        }
                        for (source, destination) in &outcome.skipped_nested {
                            text.push_str(&format!(
                                "\r\n{}",
                                ui_text(lang, "nested_skipped")
                                    .replacen("{}", &source.display().to_string(), 1)
                                    .replacen("{}", &destination.display().to_string(), 1)
                            ));
                        }
                        set_result(&text);
                    }
                    Err(AppendFlowError::Cancelled) => {
                        set_result(ui_text(lang, "add_cancelled"))
                    }
                    Err(AppendFlowError::Save(e)) => {
                        logger.log(&format!(
                            "Failed to save config {}: {}",
                            config_path.display(),
                            e
                        ));
                        set_result(ui_text(lang, "add_save_fail"));
                    }
                }
                refresh_status();
                set_buttons_enabled(true);
            }
            BTN_OPEN_LOG => {
                // explorer.exe with the folder as a single argument;
                // no shell, no string interpolation into a command.
                match std::process::Command::new("explorer.exe")
                    .arg(&dir)
                    .spawn()
                {
                    Ok(_) => set_result(ui_text(lang, "open_log_ok")),
                    Err(e) => {
                        logger.log(&format!("Failed to open log folder {}: {}", dir.display(), e));
                        set_result(ui_text(lang, "open_log_fail"));
                    }
                }
            }
            BTN_LANG_ZH | BTN_LANG_EN | BTN_LANG_DE => {
                let new_lang = match id {
                    BTN_LANG_EN => Lang::En,
                    BTN_LANG_DE => Lang::De,
                    _ => Lang::ZhTw,
                };
                SETTINGS.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        state.lang = new_lang;
                    }
                });
                // Persist as the Language global key, preserving
                // pairs and every other global key.
                let mut config = fs::read_to_string(&config_path)
                    .ok()
                    .map(|text| parse_config(&text).0)
                    .unwrap_or_else(default_config);
                config.language = new_lang;
                let saved = save_config_atomic(&config_path, &config);
                if let Err(e) = &saved {
                    logger.log(&format!(
                        "Failed to save language to {}: {}",
                        config_path.display(),
                        e
                    ));
                }
                // Re-label the whole window immediately.
                set_text(
                    hwnd,
                    &format!("POS2000 / WinCC Backup {}",release_version()),
                );
                let buttons =
                    with_state(|state| state.buttons.clone()).unwrap_or_default();
                for (button_id, button) in buttons {
                    if let Some(key) = button_label_key(button_id) {
                        set_text(button, ui_text(new_lang, key));
                    }
                }
                LABELS.with(|ls|for &(h,key) in ls.borrow().iter(){set_text(h,tr(key));});
                WINCC_UI.with(|c|if let Some(w)=c.borrow().as_ref(){
                    if let Some(status)=&w.shown_status{set_text(w.job_status,&job_status_line(status));}else if w.rx.is_none(){set_text(w.job_status,tr("尚無新版備份執行紀錄"));}
                    if w.log.is_empty()&&w.rx.is_none()&&w.listing.is_none(){
                        set_text(w.auto_selection,tr("本輪自動選庫：尚未執行"));
                        set_text(w.result,tr("先手動驗證，再建立 Windows 工作排程。"));
                    }
                });
                refresh_status();
                schedule_refresh();
                set_result(ui_text(
                    new_lang,
                    if saved.is_ok() { "lang_switched" } else { "save_fail" },
                ));
            }
            BTN_CLOSE => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CREATE => {
                setup_font();
                let (w,h)=client_layout(hwnd);
                let third=(w-16)/3;
                for (index,id,label) in [(0,POS_PAGE,"1  POS 設定"),(1,WINCC_PAGE,"2  WinCC 設定"),(2,SCHEDULE_PAGE,"3  排程設定")] {
                    self::label(hwnd,"BUTTON",label,WS_TABSTOP,id,(20+index*(third+8),8,third,39));
                }
                let lang = with_state(|state| state.lang).unwrap_or_default();
                let status = control(
                    hwnd,
                    "STATIC",
                    "",
                    0, // SS_LEFT
                    0,
                    (20, 56, w, 92),
                );
                let mut buttons = Vec::new();
                let label_ids: [usize; 7] = [
                    BTN_INSTALL,
                    BTN_UNINSTALL,
                    BTN_VERIFY,
                    BTN_RESELECT,
                    BTN_ADD,
                    BTN_ADD_FOLDER,
                    BTN_OPEN_LOG,
                ];
                for (index, id) in label_ids.iter().enumerate() {
                    let rect=if index<3{schedule_row(w,187)[index]}
                      else {(20,151+(index as i32-3)*42,w-180,38)};
                    let label = button_label_key(*id)
                        .map(|key| ui_text(lang, key))
                        .unwrap_or("");
                    buttons.push((
                        *id,
                        control(
                            hwnd,
                            "BUTTON",
                            label,
                            BS_PUSHBUTTON as u32 | WS_TABSTOP,
                            *id,
                            rect,
                        ),
                    ));
                }
                buttons.push((
                    BTN_CLOSE,
                    control(
                        hwnd,
                        "BUTTON",
                        ui_text(lang, "btn_close"),
                        BS_PUSHBUTTON as u32 | WS_TABSTOP,
                        BTN_CLOSE,
                        (w-132, h-52, 152, 38),
                    ),
                ));
                // Language switch: native names, always readable
                // whatever the current UI language is.
                for (index, (id, label)) in [
                    (BTN_LANG_ZH, "繁體中文"),
                    (BTN_LANG_EN, "English"),
                    (BTN_LANG_DE, "Deutsch"),
                ]
                .iter()
                .enumerate()
                {
                    buttons.push((
                        *id,
                        control(
                            hwnd,
                            "BUTTON",
                            label,
                            BS_PUSHBUTTON as u32 | WS_TABSTOP,
                            *id,
                            (20+index as i32*112, h-52, 108, 38),
                        ),
                    ));
                }
                let (config_path, resident) = with_state(|state| {
                    (state.config_path.clone(), state.resident_running)
                })
                .unwrap_or_default();
                let pairs = configured_pairs(&config_path);
                let mut initial = String::new();
                if resident {
                    initial.push_str(ui_text(lang, "resident_running"));
                    initial.push_str("\r\n\r\n");
                }
                if !pairs.is_empty() {
                    initial.push_str(ui_text(lang, "pairs_list"));
                    for pair in &pairs {
                        initial.push_str(&format!(
                            "\r\n{} -> {}",
                            pair.source_file.display(),
                            pair.nas_folder.display()
                        ));
                    }
                    initial.push_str("\r\n\r\n");
                }
                initial.push_str(tr("先完成 1 POS 設定，再到 2 WinCC 設定。排程統一在第 3 頁；關閉不會建立排程。"));
                let result = control(
                    hwnd,
                    "EDIT",
                    &initial,
                    ES_MULTILINE as u32
                        | ES_READONLY as u32
                        | WS_VSCROLL
                        | WS_BORDER
                        | WS_TABSTOP,
                    0,
                    (20, 342, w, (h-404).max(28)),
                );
                SETTINGS.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        state.status = status;
                        state.result = result;
                        state.buttons = buttons;
                    }
                });
                refresh_status();
                if let Some(dir)=with_state(|s|s.dir.clone()){make_wincc(hwnd,&dir);}
                make_schedule(hwnd);
                SetTimer(hwnd,WINCC_STATUS_TIMER,1000,None);
                page(POS_PAGE);
                0
            }
            WM_COMMAND if (wparam >> 16) & 0xffff == 0 => {
                let id=wparam & 0xffff;
                if matches!(id,POS_PAGE|WINCC_PAGE|SCHEDULE_PAGE){page(id);}
                else if (WINCC_SAVE..=WINCC_RUN).contains(&id)||id==WINCC_LIST||id==WINCC_PICK_DEST{wincc_click(hwnd,id);}
                else if matches!(id,SCHEDULE_CREATE|SCHEDULE_REFRESH|SCHEDULE_OPEN|SCHEDULE_RUN_POS|SCHEDULE_SAVE_POS){schedule_click(id);}
                else if id==BTN_CLOSE{close_page(hwnd);}
                else{on_button(id, hwnd);}
                0
            }
            WM_TIMER if wparam==WINCC_TIMER => {wincc_poll(hwnd);wincc_refresh_status();0}
            WM_TIMER if wparam==WINCC_STATUS_TIMER => {if PAGE.with(|p|p.get())==WINCC_PAGE {wincc_refresh_status();}0}
            WM_CLOSE => {
                close_page(hwnd);
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd,WINCC_TIMER);
                KillTimer(hwnd,WINCC_STATUS_TIMER);
                LABELS.with(|ls|ls.borrow_mut().clear());
                WINCC_UI.with(|c|*c.borrow_mut()=None);
                SCHEDULE_UI.with(|c|*c.borrow_mut()=None);
                PostQuitMessage(0);
                0
            }
            WM_NCDESTROY => {
                free_font();
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub(super) fn show(
        logger: &Logger,
        dir: &Path,
        config_path: &Path,
        resident_running: bool,
    ) {
        let lang = fs::read_to_string(config_path)
            .ok()
            .map(|text| parse_config(&text).0.language)
            .unwrap_or_default();
        SETTINGS.with(|cell| {
            *cell.borrow_mut() = Some(SettingsState {
                logger: logger as *const Logger,
                dir: dir.to_path_buf(),
                config_path: config_path.to_path_buf(),
                status: null_mut(),
                result: null_mut(),
                buttons: Vec::new(),
                lang,
                resident_running,
            });
        });
        // SAFETY: standard Win32 window creation and message loop.
        // The class name and caption strings outlive registration
        // and creation; the Logger pointer in SETTINGS stays valid
        // because this function does not return until the window
        // closes and the message loop ends.
        unsafe {
            let instance = GetModuleHandleW(null());
            let class_name = wide("PosBackupWatcherSettings");
            let caption=wide(&format!("POS2000 / WinCC Backup {}",release_version()));
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: (5 + 1) as HBRUSH,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                // 1410 = class already registered (window opened
                // twice in one process); that is fine to reuse.
                let error = windows_sys::Win32::Foundation::GetLastError();
                if error != 1410 {
                    logger.log(&format!(
                        "Settings window could not be registered (error {}).",
                        error
                    ));
                    SETTINGS.with(|cell| *cell.borrow_mut() = None);
                    return;
                }
            }
            let (x,y,width,height)=window_rect();
            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                class_name.as_ptr(),
                caption.as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                logger.log("Settings window could not be created.");
                SETTINGS.with(|cell| *cell.borrow_mut() = None);
                return;
            }
            ShowWindow(hwnd, SW_SHOWNORMAL);
            UpdateWindow(hwnd);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                if IsDialogMessageW(hwnd, &msg) == 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        SETTINGS.with(|cell| *cell.borrow_mut() = None);
        logger.log("Settings window closed.");
    }
}

#[cfg(windows)]
fn show_settings_window(
    logger: &Logger,
    dir: &Path,
    config_path: &Path,
    resident_running: bool,
) {
    settings_window::show(logger, dir, config_path, resident_running);
}

fn print_help() {
    println!(
        "pos-backup-watcher {}\n\
         \n\
         Watch one or more files (any file type); when a file changes,\n\
         zip it (one file per ZIP, any file type) to that file's\n\
         own NAS folder as\n\
         <FileStem>-YYYYMMDD-HHMMSS.zip (source file local mtime),\n\
         keeping the latest {} versions per file plus the last version of each of the most recent KeepMonthlyMonths months (default 12). Syncs of the\n         same file are throttled to at most one per 15 minutes\n         (MinSyncIntervalMinutes in the config; 0 = immediate),\n         with changes inside the window coalesced into a trailing\n         sync at the scheduled time.\n\
         \n\
         On first run (or with --configure) native dialogs ask for the\n\
         backup file(s) (multi-select), then one NAS folder dialog per\n         file; the choice\n\
         is saved to\n\
         {} next to the executable. Every interactive launch\n\
         (plain double-click, no flags) opens the settings window\n\
         first, whether a config already exists or not, so files\n\
         and folders can be added on later runs too; closing the\n\
         window exits settings. --background (logon task) and\n\
         --watch skip the settings window and watch immediately.\n\
         \n\
         Resident from boot: --install-autostart registers a Windows\n\
         Task Scheduler task that starts this program with --background\n\
         at Windows logon (not a Windows Service: SMB access needs the\n\
         signed-in user's credentials). First-run configuration also\n\
         offers to install it. Watch mode is single-instance.\n\
         \n\
         Usage:\n\
         \x20 pos-backup-watcher [--once] [--configure] [--add] [--add-folder]\n\
         \x20                   [--background] [--watch]\n\
         \x20 pos-backup-watcher --install-autostart\n\
         \x20 pos-backup-watcher --uninstall-autostart\n\
         \x20 pos-backup-watcher --autostart-status\n\
         \x20 pos-backup-watcher --verify-autostart\n\
         \x20 pos-backup-watcher --settings\n\
         \x20 pos-backup-watcher --help\n\
         \x20 pos-backup-watcher --version\n\
         \n\
         Options:\n\
         \x20 --once       Sync every file once and exit (0 only if all succeed)\n\
         \x20 --configure  Re-open the selection dialogs (replaces all pairs)\n\
         \x20 --add        Append backup file(s) and their NAS folder(s) to\n\
         \x20              the existing config without replacing it; use\n\
         \x20              repeatedly for files in different folders\n\
         \x20 --add-folder Append folder backup pair(s): whole folder tree\n\
         \x20              zipped with relative paths, same retention\n\
         \x20 --background Hide the console window (used by the logon task);\n\
         \x20              skip the settings window, watch immediately;\n\
         \x20              logging to the log file continues\n\
         \x20 --watch      Skip the settings window and watch immediately\n\
         \x20              (scripted/manual console runs)\n\
         \x20 --install-autostart    Create/replace the logon task and exit\n\
         \x20 --uninstall-autostart  Delete the logon task and exit\n\
         \x20 --autostart-status     Report whether the logon task exists\n\
         \x20 --verify-autostart     Verify the logon task definition and\n\
         \x20                        test-run it on demand (PASS/FAIL per item)\n\
         \x20 --settings             Open only the settings window and exit\n\
         \x20                        when it closes (autostart install/remove/\n\
         \x20                        test, add pairs; UI language zh-TW/en/de,\n\
         \x20                        saved as Language= in config)\n\
         \x20 --help       Show this help\n\
         \x20 --version    Show version",
        release_version(),
        KEEP_LATEST,
        CONFIG_FILE_NAME
    );
}

#[cfg(windows)]
fn run_wincc_job(dir:&Path,scheduled:bool,mut on_status:impl FnMut(&str))->bool{
    use crate::wincc::{JobStage,JobStatus};
    if let Err(e)=fs::create_dir_all(dir){on_status(&format!("無法建立 WinCC 工作目錄：{e}"));return false;}
    let log=Logger::new(dir.join("WinCC-Backup.log"),LOG_MAX_BYTES);
    let mut event=|s:&str|{log.log(s);on_status(s);};
    let _lock=match crate::wincc::acquire(dir){
        Ok(lock)=>lock,
        Err(e)=>{event(&format!("未啟動第二輪備份：{e}"));return false;}
    };
    let stage=|value|{if let Err(e)=JobStatus::save(value,scheduled,dir){log.log(&format!("無法儲存本輪狀態：{e}"));}};
    stage(JobStage::Starting);
    event("開始 WinCC 唯讀備份");
    let res=crate::wincc::Config::load(dir).and_then(|cfg|crate::wincc::run_locked(dir,&cfg,scheduled,&mut event,stage));
    match res {
        Ok(true)=>{event("本輪排入的備份已核對");stage(JobStage::Complete);true},
        Ok(false)=>{event("本輪略過；沒有新 ZIP");stage(JobStage::Skipped);true},
        Err(e)=>{event(&format!("備份未完成：{e}"));stage(JobStage::Failed);false},
    }
}
fn main() {
    #[cfg(windows)]
    if wants_existing_console(&std::env::args_os().skip(1).collect::<Vec<_>>()){
        connect_existing_console();
    }
    #[cfg(windows)]
    if std::env::args_os().len()==2 && std::env::args_os().nth(1).as_deref()==Some(std::ffi::OsStr::new("--wincc-run")) {
        std::process::exit(if run_wincc_job(&exe_dir().join("WinCC-Backup"),true,|_|{}){0}else{1});
    }
    #[cfg(windows)]
    if std::env::args_os().len()==2 && std::env::args_os().nth(1).as_deref()==Some(std::ffi::OsStr::new("--wincc-list")) {
        let dir=exe_dir().join("WinCC-Backup");
        let prefix=crate::wincc::Config::load(&dir).map(|c|c.auto_prefix).unwrap_or_else(|_|crate::wincc::DB_PREFIX.into());
        match crate::wincc::list_databases(&dir,Vec::new(),&prefix) {
            Ok(names)=>{if names.is_empty(){eprintln!("沒有可存取的 WinCC 封存庫。");} for name in names {println!("{name}");}return;},
            Err(e)=>{eprintln!("WinCC 資料庫清單未取得：{e}");std::process::exit(1);}
        }
    }
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(unknown) => {
            eprintln!("Unknown argument: {}\n", unknown);
            print_help();
            std::process::exit(2);
        }
    };
    if cli.help {
        print_help();
        return;
    }
    if cli.version {
        println!("pos-backup-watcher {}", release_version());
        return;
    }
    let once = cli.once;
    let configure = cli.configure;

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
    if let Some(action) = cli.autostart {
        let ok = match action {
            AutostartAction::Install => install_autostart(&logger),
            AutostartAction::Uninstall => uninstall_autostart(&logger),
            AutostartAction::Status => autostart_status(&logger),
        };
        std::process::exit(if ok { 0 } else { 1 });
    }
    if cli.verify_autostart {
        let (ok, _lines) = verify_autostart_report(&logger, &dir);
        std::process::exit(if ok { 0 } else { 1 });
    }
    if cli.add || cli.add_folder {
        #[cfg(not(windows))]
        {
            eprintln!(
                "--add/--add-folder selection dialogs are only available on Windows. Edit {} manually to add pairs.",
                config_path.display()
            );
            std::process::exit(1);
        }
        #[cfg(windows)]
        {
            match append_via_dialogs(
                &logger,
                &config_path,
                if cli.add_folder {
                    PickMode::Folders
                } else {
                    PickMode::Files
                },
            ) {
                Ok(outcome) => {
                    for pair in &outcome.added {
                        println!(
                            "Added: {} -> {}",
                            pair.source_file.display(),
                            pair.nas_folder.display()
                        );
                    }
                    for duplicate in &outcome.skipped_duplicates {
                        println!(
                            "Skipped (already configured): {}",
                            duplicate.display()
                        );
                    }
                    for own_file in &outcome.skipped_own {
                        println!(
                            "Skipped (own log/config/executable; monitoring it would cause a backup loop): {}",
                            own_file.display()
                        );
                    }
                    for (source, destination) in &outcome.skipped_nested {
                        println!(
                            "Skipped (destination inside source or source inside destination): {} -> {}",
                            source.display(),
                            destination.display()
                        );
                    }
                    if outcome.added.is_empty() {
                        println!("Nothing added; config unchanged.");
                    }
                    return;
                }
                Err(AppendFlowError::Cancelled) => {
                    logger.log("Append cancelled; config unchanged.");
                    println!("Append cancelled; config unchanged.");
                    std::process::exit(1);
                }
                Err(AppendFlowError::Save(e)) => {
                    logger.log(&format!(
                        "Failed to save config {}: {}",
                        config_path.display(),
                        e
                    ));
                    eprintln!("Failed to save config: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }
    if settings_only_launch(cli.settings,cfg!(windows),std::env::args_os().len()) {
        let resident = resident_running(&dir, &logger);
        logger.log(&format!(
            "Opening settings window (--settings; resident instance running: {}).",
            resident
        ));
        show_settings_window(&logger, &dir, &config_path, resident);
        return;
    }
    let saved = saved.filter(|c| !c.pairs.is_empty());
    let need_select = configure || saved.is_none();
    let interactive = (cfg!(windows) && std::env::args_os().len()==1) || io::IsTerminal::is_terminal(&io::stdin());
    let launch_mode = decide_launch(&cli, saved.is_some(), interactive);

    let mut config = if launch_mode == LaunchMode::SettingsThenWatch {
        // Interactive launch with an existing config (0.4): open
        // the settings window first so pairs can be added/changed
        // on every double-click, then reload the config and watch.
        // If a resident instance is already running, the window
        // still opens (with a notice); after it closes, the
        // single-instance check below exits without a second
        // watcher; the resident hot-reloads the config within seconds.
        let existing = saved.clone().unwrap_or_else(|| unreachable!());
        let resident = resident_running(&dir, &logger);
        logger.log(&format!(
            "Opening settings window (interactive launch; {} configured pair(s); resident instance running: {}). Close the window to start watching.",
            existing.pairs.len(),
            resident
        ));
        show_settings_window(&logger, &dir, &config_path, resident);
        match fs::read_to_string(&config_path)
            .ok()
            .map(|text| parse_config(&text))
        {
            Some((reloaded, errors)) if !reloaded.pairs.is_empty() => {
                for error in &errors {
                    logger.log(&format!("Config error: {}", error));
                }
                logger.log(&format!(
                    "Settings window closed; {} configured pair(s) loaded.",
                    reloaded.pairs.len()
                ));
                reloaded
            }
            _ => {
                logger.log(
                    "No configured pairs after the settings window; exiting.",
                );
                std::process::exit(1);
            }
        }
    } else if need_select {
        logger.log("Opening selection dialogs (backup file(s), then one NAS folder per file)...");
        let own = own_files(&dir, &config_path);
        match select_paths(saved.as_ref(), &own) {
            Some((selected, skipped_own, skipped_nested, picked_count)) => {
                for own_file in &skipped_own {
                    logger.log(&format!(
                        "Skipped own file (monitoring it would cause a backup loop): {}",
                        own_file.display()
                    ));
                }
                for (source, destination) in &skipped_nested {
                    logger.log(&format!(
                        "Skipped nested pair (destination inside source or source inside destination): {} -> {}",
                        source.display(),
                        destination.display()
                    ));
                }
                if picked_count == 0 && selected.pairs.is_empty() {
                    logger.log(
                        "No monitorable file selected (own log/config/executable cannot be monitored); config unchanged, exiting.",
                    );
                    return;
                }
                let config_saved =
                    match save_config_atomic(&config_path, &selected) {
                        Ok(()) => {
                            for pair in &selected.pairs {
                                logger.log(&format!(
                                    "Saved config: {} -> {}",
                                    pair.source_file.display(),
                                    pair.nas_folder.display()
                                ));
                            }
                            true
                        }
                        Err(e) => {
                            logger.log(&format!(
                                "Failed to save config {}: {}",
                                config_path.display(),
                                e
                            ));
                            false
                        }
                    };
                // Offer resident-from-logon right after first-run
                // (or --configure) configuration is saved. Skipped
                // for --once, non-terminal stdin (scripts, tests,
                // Task Scheduler), and autostart management flags
                // (handled and exited above). Windows only: the
                // logon task is a Task Scheduler feature.
                // Windows interactive: open the settings window so
                // the user clicks install themselves; never install
                // silently. The console prompt below is only the
                // non-Windows fallback.
                #[cfg(windows)]
                if config_saved
                    && !once
                    && !cli.background
                    && !cli.watch
                    && io::IsTerminal::is_terminal(&io::stdin())
                {
                    let resident = resident_running(&dir, &logger);
                    logger.log(&format!(
                        "Opening settings window: click \u{5b89}\u{88dd}\u{958b}\u{6a5f}\u{81ea}\u{52d5}\u{555f}\u{52d5} to run resident from Windows logon, or close the window to start watching (resident instance running: {}).",
                        resident
                    ));
                    show_settings_window(&logger, &dir, &config_path, resident);
                }
                #[cfg(not(windows))]
                if config_saved && !once && io::IsTerminal::is_terminal(&io::stdin()) {
                    print!("Install autostart at Windows logon? [Y/n] ");
                    let _ = io::stdout().flush();
                    let mut answer = String::new();
                    match io::stdin().read_line(&mut answer) {
                        Ok(_) if parse_prompt_answer(&answer) => {
                            install_autostart(&logger);
                        }
                        Ok(_) => {
                            logger.log(
                                "Autostart not installed (declined at prompt). Install later with --install-autostart.",
                            );
                        }
                        Err(e) => {
                            logger.log(&format!(
                                "Autostart prompt could not be read ({}); not installed. Install later with --install-autostart.",
                                e
                            ));
                        }
                    }
                }
                // The settings window may have appended pairs;
                // reload so watch mode uses the final config.
                match fs::read_to_string(&config_path)
                    .ok()
                    .map(|text| parse_config(&text).0)
                {
                    Some(reloaded) if !reloaded.pairs.is_empty() => reloaded,
                    _ => selected,
                }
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

    // Self-monitoring guard for hand-edited configs: never sync
    // the program's own log/config/exe (backup feedback loop).
    {
        let own = own_files(&dir, &config_path);
        config.pairs.retain(|pair| {
            if is_own_file(&pair.source_file, &own) {
                logger.log(&format!(
                    "Warning: skipping configured pair for own file {} (monitoring it would cause a backup loop). Remove it from the config.",
                    pair.source_file.display()
                ));
                false
            } else {
                true
            }
        });
        if config.pairs.is_empty() {
            logger.log("No monitorable pairs remain after the own-file guard; exiting.");
            std::process::exit(1);
        }
    }

    if config.max_bandwidth_mbps > 0 {
        logger.log(&format!(
            "Bandwidth cap active: {} Mbit/s for NAS copies",
            config.max_bandwidth_mbps
        ));
    }
    logger.log(&format!(
        "Timing: POS checks immediately, then every {}s; min sync interval {}s; keep latest {} versions per file plus last-of-month for {} month(s)",
        config.pos_check_minutes*60,
        config.min_sync_interval.as_secs(),
        KEEP_LATEST,
        config.keep_monthly_months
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

    if once {
        // --once bypasses the throttle entirely.
        let mut all_ok = true;
        for (pair, prefix) in config.pairs.iter().zip(prefixes.iter()) {
            let ok = sync_one_file(&logger, &pair.source_file, prefix, &pair.nas_folder, false, config.max_bandwidth_mbps, config.verify_nas_hash, config.keep_monthly_months);
            let mut tracker = FailureTracker::default();
            note_sync_result(&logger, &dir, &config, pair, &mut tracker, ok);
            if !ok {
                all_ok = false;
            }
        }
        std::process::exit(if all_ok { 0 } else { 1 });
    }

    // Single-instance protection for watch mode: the logon task
    // (IgnoreNew) plus this mutex/lock guarantee one resident
    // watcher, so two instances never sync or clean up against
    // each other. --once and the management/append/settings flags
    // (exited above) bypass the check; an interactive launch that
    // opened the settings window while a resident instance runs
    // reaches here and exits without a second watcher. The guard
    // is held until main returns.
    let _single_instance_guard = match acquire_single_instance(&dir) {
        Ok(Some(guard)) => {
            debug_assert_eq!(
                after_settings_decision(false),
                AfterSettings::StartWatch
            );
            Some(guard)
        }
        Ok(None) => {
            debug_assert_eq!(
                after_settings_decision(true),
                AfterSettings::ExitResidentRunning
            );
            logger.log(
                "Another pos-backup-watcher instance is already running (resident watcher); exiting without starting a second watcher. The resident instance picks up settings changes within a few seconds (config hot-reload); no restart needed.",
            );
            return;
        }
        Err(e) => {
            logger.log(&format!(
                "Single-instance check failed ({}); continuing without it.",
                e
            ));
            None
        }
    };
    let _ = configure;

    if cli.background {
        logger.log(
            "Background mode (--background): no console window; logging continues to the log file. Stop via Task Scheduler (End task) or Task Manager.",
        );
    }

    for pair in &config.pairs {
        logger.log(&format!(
            "Watching: {} -> {}",
            pair.source_file.display(),
            pair.nas_folder.display()
        ));
    }
    logger.log(&format!(
        "Each file syncs to its own folder as <FileStem>-YYYYMMDD-HHMMSS.zip, keeping latest {} versions per file plus last-of-month for {} month(s); minimum sync interval per file: {}s; source checks every {}s (Ctrl+C to stop)",
        KEEP_LATEST,
        config.keep_monthly_months,
        config.min_sync_interval.as_secs(),
        config.pos_check_minutes*60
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

    let mut watch: Vec<WatchPair> = config
        .pairs
        .iter()
        .zip(prefixes.iter())
        .map(|(pair, prefix)| WatchPair {
            pair: pair.clone(),
            prefix: prefix.clone(),
            state: PairState::fresh(Instant::now()),
            needs_initial_sync: true,
        })
        .collect();
    // Config hot-reload (0.5): the resident instance polls the
    // config file every poll cycle and applies added/removed/
    // changed pairs and global settings without a restart.
    let mut config_watcher = ConfigWatcher::new(config_path.clone());
    let mut config_alerts = FailureTracker::default();
    let mut next_config_check = Instant::now() + Duration::from_secs(CONFIG_POLL_SECONDS);
    logger.log(
        "Config hot-reload active: changes to the config file (settings window or hand edits) are picked up within a few seconds; no restart needed.",
    );

    // Each pair is due once at startup. After that, the same entry point
    // gates all scans, missing-source checks and retry starts.
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        let now = Instant::now();
        let nearest = watch.iter().map(|w| w.state.next_check)
            .chain([next_config_check]).min();
        let sleep_for = match nearest {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => Duration::from_secs(CONFIG_POLL_SECONDS),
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
        if now >= next_config_check {
            next_config_check = now + Duration::from_secs(CONFIG_POLL_SECONDS);
            match config_watcher.poll() {
                ConfigReload::Ready(mut new_config) => {
                    let own = own_files(&dir, &config_path);
                    new_config.pairs.retain(|pair| {
                        if is_own_file(&pair.source_file, &own) {
                            logger.log(&format!(
                                "Config hot-reload: skipping own-file pair {} (monitoring it would cause a backup loop).",
                                pair.source_file.display()
                            ));
                            false
                        } else {
                            true
                        }
                    });
                    if new_config.pairs.is_empty() {
                        logger.log(
                            "Config hot-reload: no monitorable pairs in the new config; keeping the previous configuration.",
                        );
                    } else {
                        let now=Instant::now();
                        let outcome=merge_reloaded_pairs(watch,&new_config.pairs,now);
                        watch = outcome.watch;
                        if config.pos_check_minutes!=new_config.pos_check_minutes {
                            let old=Duration::from_secs(config.pos_check_minutes*60);
                            let new=Duration::from_secs(new_config.pos_check_minutes*60);
                            for w in &mut watch {
                                if !w.needs_initial_sync {
                                    if let Some(last)=w.state.next_check.checked_sub(old){w.state.next_check=last+new;}
                                }
                            }
                        }
                        for pair in &outcome.added {
                            logger.log(&format!(
                                "Config hot-reload: added pair {} -> {}; watching now, initial sync follows.",
                                pair.source_file.display(),
                                pair.nas_folder.display()
                            ));
                        }
                        for pair in &outcome.removed {
                            logger.log(&format!(
                                "Config hot-reload: removed pair {} -> {}; no longer watching (pending sync cancelled).",
                                pair.source_file.display(),
                                pair.nas_folder.display()
                            ));
                        }
                        for pair in &outcome.changed {
                            logger.log(&format!(
                                "Config hot-reload: destination changed for {} -> {}; syncing to the new folder.",
                                pair.source_file.display(),
                                pair.nas_folder.display()
                            ));
                        }
                        if new_config.language != config.language {
                            logger.log(&format!(
                                "Config hot-reload: language changed to {}.",
                                new_config.language.as_str()
                            ));
                        }
                        logger.set_max_bytes(new_config.log_rotate_bytes);
                        config = new_config;
                        if config_alerts.on_success() {
                            logger.log("Config hot-reload: configuration valid again after previous reload failure.");
                        }
                        logger.log(&format!(
                            "Config hot-reload applied: {} pair(s) watching; min sync interval {}s, source check {}s, keep monthly {} month(s).",
                            watch.len(),
                            config.min_sync_interval.as_secs(),
                            config.pos_check_minutes*60,
                            config.keep_monthly_months
                        ));
                    }
                }
                ConfigReload::Invalid(reason) => {
                    logger.log(&format!("Config hot-reload: {}", reason));
                    let time_text = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                    if config_alerts.on_failure(
                        Instant::now(),
                        &time_text,
                        &reason,
                        config.alert_on_failure,
                        Duration::from_secs(config.alert_repeat_minutes.saturating_mul(60)),
                    ) {
                        let body = ui_text(config.language, "alert_config_invalid")
                            .replacen("{}", &reason, 1);
                        show_failure_alert(&logger, config.language, &body);
                    }
                }
                ConfigReload::Pending | ConfigReload::Unchanged => {}
            }
        }
        for w in &mut watch {
            let scan_started=Instant::now();
            if !take_pos_scan(&mut w.state.next_check,scan_started,config.pos_check_minutes) { continue; }
            let pair=&w.pair;
            let label=pair.source_file.display();
            logger.log(&format!("[{label}] POS source check ({}-minute cadence).",config.pos_check_minutes));
            let observed=match signature(&pair.source_file) {
                Ok(value)=>{w.state.missing_reported=false;value}
                Err(e)=>{
                    if !w.state.missing_reported {
                        logger.log(&format!("[{label}] Source unreadable; will retry at the next scheduled check: {e}"));
                        w.state.missing_reported=true;
                    }
                    continue;
                }
            };
            let changed=w.needs_initial_sync || w.state.pending || w.state.last_seen.as_ref()!=Some(&observed);
            if !changed { continue; }
            if !w.needs_initial_sync &&
              throttle_decision(w.state.last_sync,scan_started,config.min_sync_interval,true)!=ThrottleDecision::SyncNow {
                w.state.pending=true;
                logger.log(&format!("[{label}] Change recorded; copy interval not reached. Reconsider at a regular source check."));
                continue;
            }
            w.needs_initial_sync=false;
            let ok=sync_one_file(&logger,&pair.source_file,&w.prefix,&pair.nas_folder,false,config.max_bandwidth_mbps,config.verify_nas_hash,config.keep_monthly_months);
            note_sync_result(&logger,&dir,&config,pair,&mut w.state.alerts,ok);
            w.state.pending=!ok;
            if ok {
                w.state.last_sync=Some(scan_started);
                // Do not consume a newer post-copy signature: an edit during
                // or after copying must remain visible to the next scan.
                w.state.last_seen=Some(observed);
            } else {
                logger.log(&format!("[{label}] Backup not completed; retry at the next regular source check."));
            }
        }
    }

    logger.log("Shutdown requested (Ctrl+C); stopping watcher.");
    for i in 0..watch.len() {
        if watch[i].state.pending {
            logger.log(&format!(
                "Warning: exiting with a pending unsynced change for {} (not synced on exit).",
                watch[i].pair.source_file.display()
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
    fn only_explicit_cli_may_reuse_existing_console(){
        use std::ffi::OsString;
        assert!(!wants_existing_console(&[]));
        for cmd in ["--settings","--background","--wincc-run"] {
            assert!(!wants_existing_console(&[OsString::from(cmd)]));
        }
        for cmd in ["--version","--wincc-list","--once"] {
            assert!(wants_existing_console(&[OsString::from(cmd)]));
        }
    }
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
    fn monthly_retention_keeps_last_of_each_month() {
        // 15 versions in Dec 2026 (latest-10 covers Dec 6..15),
        // plus Nov and Oct versions. Monthly rule saves the last
        // version of Nov and Oct, not the first.
        let mut names: Vec<String> = (1..=15)
            .map(|d| format!("Backup-202612{:02}-120000.zip", d))
            .collect();
        names.push("Backup-20261101-120000.zip".to_string());
        names.push("Backup-20261130-235959.zip".to_string());
        names.push("Backup-20261015-120000.zip".to_string());
        names.push("Backup-20261031-120000.zip".to_string());
        let (delete, saved) = retention_plan("Backup", &names, 10, 12, (2026, 12));
        assert_eq!(saved, 2);
        assert!(delete.contains(&"Backup-20261101-120000.zip".to_string()));
        assert!(delete.contains(&"Backup-20261015-120000.zip".to_string()));
        assert!(!delete.contains(&"Backup-20261130-235959.zip".to_string()));
        assert!(!delete.contains(&"Backup-20261031-120000.zip".to_string()));
        // Dec 1..5 fall out of latest-10 and are not Dec's last.
        for d in 1..=5 {
            assert!(delete.contains(&format!("Backup-202612{:02}-120000.zip", d)));
        }
        assert_eq!(delete.len(), 7);
    }

    #[test]
    fn monthly_retention_window_expires_and_zero_disables() {
        // Current Jan 2027, keep 12 months: Jan 2026 is the 13th
        // month back, its representative is deleted; Feb 2026 is
        // the oldest kept month. Dec->Jan year boundary included.
        let mut names: Vec<String> = (1..=12)
            .map(|d| format!("Backup-202701{:02}-120000.zip", d))
            .collect();
        names.push("Backup-20261231-120000.zip".to_string());
        names.push("Backup-20260228-120000.zip".to_string());
        names.push("Backup-20260131-120000.zip".to_string());
        let (delete, saved) = retention_plan("Backup", &names, 10, 12, (2027, 1));
        assert_eq!(saved, 2); // Dec 2026 + Feb 2026 representatives
        assert!(delete.contains(&"Backup-20260131-120000.zip".to_string()));
        assert!(!delete.contains(&"Backup-20261231-120000.zip".to_string()));
        assert!(!delete.contains(&"Backup-20260228-120000.zip".to_string()));
        // Disabled: plain latest-10.
        let (delete0, saved0) = retention_plan("Backup", &names, 10, 0, (2027, 1));
        assert_eq!(saved0, 0);
        assert_eq!(delete0.len(), names.len() - 10);
        assert!(delete0.contains(&"Backup-20261231-120000.zip".to_string()));
    }

    #[test]
    fn monthly_retention_current_month_and_unparseable() {
        // Current month's last version outside latest-10 (many
        // future-dated names) is still monthly-kept; names with
        // implausible timestamps are never monthly-kept.
        let mut names: Vec<String> = (1..=12)
            .map(|d| format!("Backup-202701{:02}-120000.zip", d))
            .collect();
        names.push("Backup-20261231-120000.zip".to_string());
        names.push("Backup-20261301-120000.zip".to_string()); // month 13
        names.push("Backup-20261232-120000.zip".to_string()); // day 32
        let (delete, saved) = retention_plan("Backup", &names, 10, 12, (2026, 12));
        assert_eq!(saved, 1);
        assert!(!delete.contains(&"Backup-20261231-120000.zip".to_string()));
        assert!(delete.contains(&"Backup-20261301-120000.zip".to_string()));
        assert!(delete.contains(&"Backup-20261232-120000.zip".to_string()));
        assert_eq!(backup_name_month("Backup", "Backup-20261231-120000.zip"), Some((2026, 12)));
        assert_eq!(backup_name_month("Backup", "Backup-20261301-120000.zip"), None);
        assert_eq!(backup_name_month("Backup", "Other-20261231-120000.zip"), None);
    }

    #[test]
    fn monthly_retention_folder_prefix_and_config_key() {
        // Folder pairs use the folder-name prefix; same rule.
        let mut names: Vec<String> = (1..=12)
            .map(|d| format!("MyData-202612{:02}-120000.zip", d))
            .collect();
        names.push("MyData-20261130-120000.zip".to_string());
        let (delete, saved) = retention_plan("MyData", &names, 10, 12, (2026, 12));
        assert_eq!(saved, 1);
        assert!(!delete.contains(&"MyData-20261130-120000.zip".to_string()));
        // Config key: default 12, explicit value, 0 disables,
        // invalid falls back to default with an error, round-trip.
        let base = "[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n";
        let (config, errors) = parse_config(base);
        assert!(errors.is_empty());
        assert_eq!(config.keep_monthly_months, 12);
        let (config, _) = parse_config(&format!("KeepMonthlyMonths=24\n\n{}", base));
        assert_eq!(config.keep_monthly_months, 24);
        assert!(format_config(&config).contains("KeepMonthlyMonths=24"));
        let (config, _) = parse_config(&format!("KeepMonthlyMonths=0\n\n{}", base));
        assert_eq!(config.keep_monthly_months, 0);
        let (config, errors) = parse_config(&format!("KeepMonthlyMonths=abc\n\n{}", base));
        assert_eq!(config.keep_monthly_months, 12);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn failure_alert_throttle_and_recovery() {
        let t0 = Instant::now();
        let repeat = Duration::from_secs(3600);
        let mut tracker = FailureTracker::default();
        // First failure alerts, immediate repeat does not.
        assert!(tracker.on_failure(t0, "2026-12-14 18:44:00", "NAS unreachable", true, repeat));
        assert!(!tracker.on_failure(t0 + Duration::from_secs(60), "t", "still down", true, repeat));
        // After the repeat window it alerts again.
        assert!(tracker.on_failure(t0 + Duration::from_secs(3600), "t", "still down", true, repeat));
        // Recovery resets: next failure is a first failure again.
        assert!(tracker.on_success());
        assert!(!tracker.on_success());
        assert!(tracker.on_failure(t0 + Duration::from_secs(3660), "t", "down again", true, repeat));
        // Disabled: tracked but never alerts; enabling later
        // alerts on the next failure.
        let mut quiet = FailureTracker::default();
        assert!(!quiet.on_failure(t0, "t", "down", false, repeat));
        assert!(quiet.failing);
        assert!(quiet.on_failure(t0 + Duration::from_secs(60), "t", "down", true, repeat));
        // Repeat 0: every failure alerts.
        let mut every = FailureTracker::default();
        assert!(every.on_failure(t0, "t", "down", true, Duration::ZERO));
        assert!(every.on_failure(t0 + Duration::from_secs(1), "t", "down", true, Duration::ZERO));
        // Last-failure summary file round-trip + clear by pair.
        let root = std::env::temp_dir().join(format!("pos-watcher-alert-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = PathBuf::from(r"D:\Backup\BackupA.fdb");
        write_last_failure(&root, &source, "2026-12-14 18:44:00 BackupA -> NAS: down");
        assert_eq!(
            read_last_failure(&root).as_deref(),
            Some("2026-12-14 18:44:00 BackupA -> NAS: down")
        );
        clear_last_failure(&root, Path::new(r"D:\Backup\Other.fdb"));
        assert!(read_last_failure(&root).is_some());
        clear_last_failure(&root, &source);
        assert!(read_last_failure(&root).is_none());
        let _ = fs::remove_dir_all(&root);
        // Alert config keys parse + round-trip.
        let base = "[BackupA]\nSourceFile=D:\\BackupA.fdb\nNasFolder=\\\\NAS\\Share\\A\n";
        let (config, errors) = parse_config(base);
        assert!(errors.is_empty());
        assert!(config.alert_on_failure);
        assert_eq!(config.alert_repeat_minutes, 60);
        let (config, _) = parse_config(&format!("AlertOnFailure=false\nAlertRepeatMinutes=0\n\n{}", base));
        assert!(!config.alert_on_failure);
        assert_eq!(config.alert_repeat_minutes, 0);
        assert!(format_config(&config).contains("AlertOnFailure=false"));
        let (config, errors) = parse_config(&format!("AlertRepeatMinutes=abc\n\n{}", base));
        assert_eq!(config.alert_repeat_minutes, 60);
        assert_eq!(errors.len(), 1);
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
            pos_check_minutes:DEFAULT_CHECK_MINUTES,
            min_sync_interval: Duration::from_secs(15 * 60),
            idle_after: Duration::from_secs(60 * 60),
            idle_check_interval: Duration::from_secs(5 * 60),
            log_rotate_bytes: LOG_MAX_BYTES,
            max_bandwidth_mbps: 0,
            verify_nas_hash: false,
            language: Lang::ZhTw,
            keep_monthly_months: DEFAULT_KEEP_MONTHLY_MONTHS,
            alert_on_failure: true,
            alert_repeat_minutes: 60,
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
    fn pos_scans_at_start_and_every_fifteen_minutes_without_catch_up() {
        assert_eq!(parse_check_minutes(" 5 "),Some(5));
        for text in ["","0","1441","2.5","-1"] {assert!(parse_check_minutes(text).is_none());}
        let (cfg,errors)=parse_config("PosCheckMinutes=7\n");
        assert!(errors.is_empty());
        assert_eq!(parse_config(&format_config(&cfg)).0.pos_check_minutes,7);
        let start=Instant::now();
        let mut next=start;
        assert!(take_pos_scan(&mut next,start,15));
        assert!(!take_pos_scan(&mut next,start+Duration::from_secs(899),15));
        assert!(take_pos_scan(&mut next,start+Duration::from_secs(900),15));
        assert!(!take_pos_scan(&mut next,start+Duration::from_secs(901),15));
        assert!(take_pos_scan(&mut next,start+Duration::from_secs(5400),15));
        assert_eq!(next,start+Duration::from_secs(6300));
        assert!(!take_pos_scan(&mut next,start+Duration::from_secs(5400),15));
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
    fn autostart_task_xml_logon_limited_restart() {
        let xml = autostart_task_xml(
            Path::new(r"C:\Program Files\POS Watcher\pos-backup-watcher.exe"),
            Path::new(r"C:\Program Files\POS Watcher"),
            Some(r"PC01\user"),
        );
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains(r"<UserId>PC01\user</UserId>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<RunOnlyIfNetworkAvailable>true</RunOnlyIfNetworkAvailable>"));
        assert!(xml.contains(
            "<RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>"
        ));
        // Exe path with spaces is element text, no shell quoting.
        assert!(xml.contains(
            r"<Command>C:\Program Files\POS Watcher\pos-backup-watcher.exe</Command>"
        ));
        assert!(xml.contains("<Arguments>--background</Arguments>"));
        assert!(xml.contains(
            r"<WorkingDirectory>C:\Program Files\POS Watcher</WorkingDirectory>"
        ));
        // No user id: element omitted, task still well-formed.
        let xml = autostart_task_xml(
            Path::new(r"D:\watcher\pos-backup-watcher.exe"),
            Path::new(r"D:\watcher"),
            None,
        );
        assert!(!xml.contains("<UserId>"));
    }

    #[test]
    fn autostart_task_xml_escapes_special_chars() {
        let xml = autostart_task_xml(
            Path::new(r"C:\A & B\<Watcher>\pos-backup-watcher.exe"),
            Path::new(r"C:\A & B\<Watcher>"),
            Some("user&<name>"),
        );
        assert!(xml.contains(r"C:\A &amp; B\&lt;Watcher&gt;\pos-backup-watcher.exe"));
        assert!(xml.contains("<UserId>user&amp;&lt;name&gt;</UserId>"));
        assert!(!xml.contains(r"C:\A & B"));
        assert_eq!(xml_escape("a&b<c>d\"e'f"), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
    }

    #[test]
    fn autostart_xml_utf16le_bom_encoding() {
        let bytes = encode_utf16le_bom("Aé");
        assert_eq!(bytes, vec![0xFF, 0xFE, 0x41, 0x00, 0xE9, 0x00]);
    }

    #[test]
    fn schtasks_argument_lists() {
        assert_eq!(
            schtasks_install_args(Path::new(r"C:\Temp Dir\task.xml")),
            vec![
                "/Create",
                "/TN",
                "POS Backup Watcher",
                "/XML",
                r"C:\Temp Dir\task.xml",
                "/F"
            ]
        );
        assert_eq!(
            schtasks_uninstall_args(),
            vec!["/Delete", "/TN", "POS Backup Watcher", "/F"]
        );
        assert_eq!(
            schtasks_status_args(),
            vec!["/Query", "/TN", "POS Backup Watcher", "/XML"]
        );
    }

    #[test]
    fn extract_task_command_from_query_xml() {
        let xml = "<Task><Actions><Exec><Command>C:\\A &amp; B\\pos-backup-watcher.exe</Command><Arguments>--background</Arguments></Exec></Actions></Task>";
        assert_eq!(
            extract_task_command(xml).as_deref(),
            Some(r"C:\A & B\pos-backup-watcher.exe")
        );
        assert_eq!(extract_task_command("<Task></Task>"), None);
        assert_eq!(extract_task_command("<Command>  </Command>"), None);
    }

    #[test]
    fn autostart_prompt_answer_parsing() {
        for yes in ["", " ", "y", "Y", "yes", "YES", " Yes \n"] {
            assert!(parse_prompt_answer(yes), "expected yes for {:?}", yes);
        }
        for no in ["n", "N", "no", "NO", "later", "yy"] {
            assert!(!parse_prompt_answer(no), "expected no for {:?}", no);
        }
    }

    #[test]
    fn cli_flag_parsing() {
        let cli = parse_args(
            ["--background".to_string()].into_iter(),
        )
        .unwrap();
        assert!(cli.background && !cli.once && cli.autostart.is_none());

        let cli = parse_args(["--install-autostart".to_string()].into_iter()).unwrap();
        assert_eq!(cli.autostart, Some(AutostartAction::Install));
        let cli = parse_args(["--uninstall-autostart".to_string()].into_iter()).unwrap();
        assert_eq!(cli.autostart, Some(AutostartAction::Uninstall));
        let cli = parse_args(["--autostart-status".to_string()].into_iter()).unwrap();
        assert_eq!(cli.autostart, Some(AutostartAction::Status));

        let cli = parse_args(
            ["--once".to_string(), "--configure".to_string()].into_iter(),
        )
        .unwrap();
        assert!(cli.once && cli.configure);

        assert_eq!(
            parse_args(["--bogus".to_string()].into_iter()),
            Err("--bogus".to_string())
        );
    }

    #[test]
    fn launch_mode_decision_matrix() {
        let parse = |args: &[&str]| {
            parse_args(args.iter().map(|a| a.to_string())).unwrap()
        };
        // Plain interactive launch: settings first whether or not
        // a config already exists (0.4 fix: second run must not go
        // straight into watching with no way to add pairs).
        assert_eq!(
            decide_launch(&parse(&[]), true, true),
            LaunchMode::SettingsThenWatch
        );
        assert_eq!(
            decide_launch(&parse(&[]), false, true),
            LaunchMode::FirstRunSelect
        );
        // --background (logon task) and --watch skip the window.
        assert_eq!(
            decide_launch(&parse(&["--background"]), true, true),
            LaunchMode::WatchDirect
        );
        assert_eq!(
            decide_launch(&parse(&["--watch"]), true, true),
            LaunchMode::WatchDirect
        );
        assert!(parse(&["--watch"]).watch);
        // Non-interactive stdin (scripts) never blocks on a window.
        assert_eq!(
            decide_launch(&parse(&[]), true, false),
            LaunchMode::WatchDirect
        );
        // Existing flag semantics unchanged.
        assert_eq!(
            decide_launch(&parse(&["--once"]), true, true),
            LaunchMode::Once
        );
        assert_eq!(
            decide_launch(&parse(&["--configure"]), true, true),
            LaunchMode::Configure
        );
        assert_eq!(
            decide_launch(&parse(&["--add"]), true, true),
            LaunchMode::Append
        );
        assert_eq!(
            decide_launch(&parse(&["--add-folder"]), true, true),
            LaunchMode::Append
        );
        assert_eq!(
            decide_launch(&parse(&["--settings"]), true, true),
            LaunchMode::SettingsOnly
        );
        assert_eq!(
            decide_launch(&parse(&["--install-autostart"]), true, true),
            LaunchMode::Management
        );
        assert_eq!(
            decide_launch(&parse(&["--verify-autostart"]), true, true),
            LaunchMode::Management
        );
    }

    #[test]
    fn after_settings_second_instance_exits_without_watching() {
        // Resident already running: settings window still opens,
        // closing it exits instead of starting a second watcher.
        assert_eq!(
            after_settings_decision(true),
            AfterSettings::ExitResidentRunning
        );
        assert_eq!(
            after_settings_decision(false),
            AfterSettings::StartWatch
        );
    }

    #[test]
    fn single_instance_second_acquire_is_refused() {
        // Unique mutex name / temp dir so the test never collides
        // with a real resident watcher.
        let dir = std::env::temp_dir().join(format!(
            "pos-backup-watcher-single-instance-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let name = format!(
            r"Local\pos-backup-watcher-test-{}",
            std::process::id()
        );
        let first = acquire_single_instance_named(&dir, &name)
            .unwrap()
            .expect("first acquire succeeds");
        let second = acquire_single_instance_named(&dir, &name).unwrap();
        assert!(second.is_none(), "second instance must be refused");
        drop(first);
        let third = acquire_single_instance_named(&dir, &name)
            .unwrap()
            .expect("acquire after release succeeds");
        drop(third);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_task_definition_pass_and_fail() {
        let exe = Path::new(r"C:\Program Files\POS Watcher\pos-backup-watcher.exe");
        let dir = Path::new(r"C:\Program Files\POS Watcher");
        let xml = autostart_task_xml(exe, dir, Some(r"PC01\user"));
        let items = verify_task_definition(&xml, exe, dir);
        assert_eq!(items.len(), 5);
        assert!(items.iter().all(|item| item.pass), "{:?}", items);

        // Wrong exe path, no logon trigger, wrong arguments.
        let bad = "<Task><Triggers><TimeTrigger /></Triggers><Actions><Exec><Command>D:\\old\\pos-backup-watcher.exe</Command><Arguments>--once</Arguments><WorkingDirectory>D:\\old</WorkingDirectory></Exec></Actions></Task>";
        let items = verify_task_definition(bad, exe, dir);
        assert!(items[0].pass, "task exists");
        assert!(!items[1].pass, "trigger must fail");
        assert!(!items[2].pass, "command must fail");
        assert!(!items[3].pass, "arguments must fail");
        assert!(!items[4].pass, "working directory must fail");

        let items = verify_task_definition("", exe, dir);
        assert!(items.iter().all(|item| !item.pass));
    }

    #[test]
    fn verify_paths_equal_and_startup_count() {
        assert!(paths_equal(
            r"C:\Program Files\Watcher\pos-backup-watcher.exe",
            r"c:/program files/watcher/pos-backup-watcher.exe"
        ));
        assert!(paths_equal(r"D:\Watcher\\", r"d:\watcher"));
        assert!(!paths_equal(r"D:\Watcher\a.exe", r"D:\Watcher\b.exe"));
        let log = "[2026-12-12 16:00:00] pos-backup-watcher 0.2 starting; config file: x\n\
                   [2026-12-12 16:00:01] Watching: a -> b\n\
                   [2026-12-12 17:00:00] pos-backup-watcher 0.2 starting; config file: x\n";
        assert_eq!(count_startup_lines(log), 2);
        assert_eq!(count_startup_lines(""), 0);
    }

    #[test]
    fn schtasks_run_end_args_and_verify_flags() {
        assert_eq!(
            schtasks_run_args(),
            vec!["/Run", "/TN", "POS Backup Watcher"]
        );
        assert_eq!(
            schtasks_end_args(),
            vec!["/End", "/TN", "POS Backup Watcher"]
        );
        let cli = parse_args(["--verify-autostart".to_string()].into_iter()).unwrap();
        assert!(cli.verify_autostart);
        let cli = parse_args(["--settings".to_string()].into_iter()).unwrap();
        assert!(cli.settings);
    }

    #[test]
    fn prefix_derivation_general_files() {
        assert_eq!(file_stem_str(Path::new(r"D:\A\BackupA.fdb")), "BackupA");
        assert_eq!(
            file_stem_str(Path::new(r"D:\A\report.2026.12.xlsx")),
            "report.2026.12"
        );
        assert_eq!(file_stem_str(Path::new(r"D:\A\README")), "README");
        assert_eq!(file_stem_str(Path::new(r"D:\A\.gitignore")), ".gitignore");
        assert_eq!(file_stem_str(Path::new(r"D:\A\.config.json")), ".config");
        assert_eq!(
            file_stem_str(Path::new(r"D:\A\my report final.docx")),
            "my report final"
        );
        assert_eq!(
            file_stem_str(Path::new("/home/user/備份 檔案.txt")),
            "備份 檔案"
        );
        // Duplicate stems across types still disambiguate.
        let sources = vec![
            PathBuf::from(r"D:\A\report.xlsx"),
            PathBuf::from(r"E:\B\report.txt"),
            PathBuf::from(r"F:\C\report"),
        ];
        assert_eq!(assign_prefixes(&sources), vec!["report", "report-2", "report-3"]);
    }

    #[test]
    fn compression_decision_per_extension() {
        for stored in [
            "a.zip", "a.ZIP", "a.7z", "a.jpg", "a.PNG", "a.mp4", "a.pdf",
            "a.docx", "a.xlsx", "a.pptx", "report.2026.12.xlsx",
        ] {
            assert_eq!(
                compression_method_for(Path::new(stored)),
                zip::CompressionMethod::Stored,
                "{}",
                stored
            );
        }
        for deflated in ["a.fdb", "a.txt", "a.csv", "README", ".gitignore", "a.log"] {
            assert_eq!(
                compression_method_for(Path::new(deflated)),
                zip::CompressionMethod::Deflated,
                "{}",
                deflated
            );
        }
    }

    #[test]
    fn mixed_general_files_sync_end_to_end() {
        // Mixed sources, each to its own folder: naming, inner
        // filename preservation, stored-vs-deflate, retention.
        let root = std::env::temp_dir().join(format!(
            "pos-backup-watcher-mixed-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let logger = Logger::new(root.join(LOG_FILE_NAME), LOG_MAX_BYTES);
        let cases: [(&str, zip::CompressionMethod); 4] = [
            ("BackupA.fdb", zip::CompressionMethod::Deflated),
            ("notes.txt", zip::CompressionMethod::Deflated),
            ("report.2026.12.xlsx", zip::CompressionMethod::Stored),
            ("README", zip::CompressionMethod::Deflated),
        ];
        for (index, (name, method)) in cases.iter().enumerate() {
            let source = src_dir.join(name);
            fs::write(&source, format!("content of {} ", name).repeat(200)).unwrap();
            let dest = root.join(format!("dest{}", index));
            fs::create_dir_all(&dest).unwrap();
            // Seed 12 old versions for the first pair only.
            if index == 0 {
                for day in 1..=12 {
                    fs::write(
                        dest.join(format!("BackupA-202611{:02}-120000.zip", day)),
                        b"old",
                    )
                    .unwrap();
                }
            }
            let prefix = file_stem_str(&source);
            assert!(
                sync_one_file(&logger, &source, &prefix, &dest, true, 0, false, DEFAULT_KEEP_MONTHLY_MONTHS),
                "sync {}",
                name
            );
            let zips: Vec<PathBuf> = fs::read_dir(&dest)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .map(|n| is_backup_zip_name(&prefix, &n.to_string_lossy()))
                        .unwrap_or(false)
                })
                .collect();
            if index == 0 {
                assert_eq!(zips.len(), 10, "retention keeps latest 10");
            } else {
                assert_eq!(zips.len(), 1, "one zip for {}", name);
            }
            // The newest zip: inner name preserved, method as decided.
            let newest = zips
                .iter()
                .max_by(|a, b| a.file_name().cmp(&b.file_name()))
                .unwrap();
            let file = File::open(newest).unwrap();
            let mut archive = zip::ZipArchive::new(file).unwrap();
            assert_eq!(archive.len(), 1);
            let entry = archive.by_index(0).unwrap();
            assert_eq!(entry.name(), *name);
            assert_eq!(entry.compression(), *method, "method for {}", name);
        }
        // Folder source: tree ZIP syncs successfully (0.3).
        let folder_dest = root.join("dest-folder");
        fs::create_dir_all(&folder_dest).unwrap();
        assert!(sync_one_file(
            &logger,
            &src_dir,
            "src",
            &folder_dest,
            true,
            0,
            false,
            DEFAULT_KEEP_MONTHLY_MONTHS
        ));
        let _ = fs::remove_dir_all(&root);
    }


    #[test]
    fn zip_entry_timestamp_matches_source_mtime() {
        // Regression (0.8.3): entries used to carry a zero/default
        // DOS date that Explorer renders as 1899-12-30.
        let root = std::env::temp_dir().join(format!(
            "pos-backup-watcher-zip-time-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("BackupA.fdb");
        fs::write(&source, b"profile data").unwrap();
        let zip_path = root.join("out.zip");
        write_zip(&source, &zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        let entry = archive.by_index(0).unwrap();
        let stamp = entry.last_modified().expect("entry timestamp present");
        let expected = zip_entry_time(&source);
        assert!(stamp.year() >= 2026, "not 1899/1980: {}", stamp);
        assert_eq!(stamp.year(), expected.year());
        assert_eq!(stamp.month(), expected.month());
        // DOS time has 2-second granularity.
        assert!(stamp.second().abs_diff(expected.second()) <= 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn release_version_is_short() {
        assert_eq!(release_version(), "0.8.3");
    }

    fn pair(source: &str, nas: &str) -> Pair {
        Pair {
            source_file: PathBuf::from(source),
            nas_folder: PathBuf::from(nas),
        }
    }

    #[test]
    fn append_preserves_existing_pairs_and_global_keys() {
        let existing = Config {
            pairs: vec![pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\A")],
            pos_check_minutes:DEFAULT_CHECK_MINUTES,
            min_sync_interval: Duration::from_secs(30 * 60),
            idle_after: Duration::from_secs(90 * 60),
            idle_check_interval: Duration::from_secs(10 * 60),
            log_rotate_bytes: 20 * 1024 * 1024,
            max_bandwidth_mbps: 50,
            verify_nas_hash: true,
            language: Lang::De,
            keep_monthly_months: 24,
            alert_on_failure: false,
            alert_repeat_minutes: 30,
        };
        let outcome = append_pairs(
            Some(&existing),
            vec![pair(r"E:\Docs\report.xlsx", r"\\NAS\Share\Reports")],
        );
        assert_eq!(outcome.added.len(), 1);
        assert!(outcome.skipped_duplicates.is_empty());
        assert_eq!(outcome.config.pairs.len(), 2);
        assert_eq!(outcome.config.pairs[0], existing.pairs[0]);
        assert_eq!(outcome.config.min_sync_interval, existing.min_sync_interval);
        assert_eq!(outcome.config.idle_after, existing.idle_after);
        assert_eq!(
            outcome.config.idle_check_interval,
            existing.idle_check_interval
        );
        assert_eq!(outcome.config.log_rotate_bytes, existing.log_rotate_bytes);
        assert_eq!(outcome.config.max_bandwidth_mbps, 50);
        assert!(outcome.config.verify_nas_hash);
        assert_eq!(outcome.config.language, Lang::De);
        // Formatted config round-trips with globals and UNC intact.
        let (again, errors) = parse_config(&format_config(&outcome.config));
        assert!(errors.is_empty());
        assert_eq!(again, outcome.config);
    }

    #[test]
    fn append_skips_duplicate_sources() {
        let existing = Config {
            pairs: vec![pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\A")],
            ..default_config()
        };
        let outcome = append_pairs(
            Some(&existing),
            vec![
                pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\Other"),
                pair(r"E:\B\BackupB.fdb", r"\\NAS\Share\B"),
                // Repeated within the same selection: also skipped.
                pair(r"E:\B\BackupB.fdb", r"\\NAS\Share\B2"),
            ],
        );
        assert_eq!(outcome.added.len(), 1);
        assert_eq!(outcome.config.pairs.len(), 2);
        assert_eq!(outcome.skipped_duplicates.len(), 2);
        assert_eq!(
            outcome.skipped_duplicates[0],
            PathBuf::from(r"D:\A\BackupA.fdb")
        );
        // Original destination is kept, not overwritten.
        assert_eq!(
            outcome.config.pairs[0].nas_folder,
            PathBuf::from(r"\\NAS\Share\A")
        );
    }

    #[test]
    fn append_prefix_disambiguation_across_old_and_new() {
        let existing = Config {
            pairs: vec![pair(r"D:\A\Backup.fdb", r"\\NAS\Share\A")],
            ..default_config()
        };
        let outcome = append_pairs(
            Some(&existing),
            vec![
                pair(r"E:\B\Backup.fdb", r"\\NAS\Share\B"),
                pair(r"F:\C\Backup.fdb", r"\\NAS\Share\C"),
            ],
        );
        let sources: Vec<PathBuf> = outcome
            .config
            .pairs
            .iter()
            .map(|pair| pair.source_file.clone())
            .collect();
        assert_eq!(assign_prefixes(&sources), vec!["Backup", "Backup-2", "Backup-3"]);
        let text = format_config(&outcome.config);
        assert!(text.contains("[Backup]\n"));
        assert!(text.contains("[Backup-2]\n"));
        assert!(text.contains("[Backup-3]\n"));
    }

    #[test]
    fn append_with_no_prior_config_uses_defaults() {
        let outcome = append_pairs(
            None,
            vec![pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\A")],
        );
        assert_eq!(outcome.added.len(), 1);
        assert_eq!(outcome.config.pairs.len(), 1);
        assert_eq!(outcome.config.min_sync_interval, Duration::from_secs(900));
        assert_eq!(outcome.config.idle_after, Duration::from_secs(3600));
        assert_eq!(outcome.config.idle_check_interval, Duration::from_secs(300));
    }

    #[test]
    fn append_nothing_changes_nothing() {
        // Cancel path at the merge level: no new pairs (dialog
        // cancelled or only duplicates selected) leaves the
        // configuration exactly as it was, and the caller does
        // not rewrite the config file.
        let existing = Config {
            pairs: vec![pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\A")],
            max_bandwidth_mbps: 25,
            ..default_config()
        };
        let outcome = append_pairs(Some(&existing), Vec::new());
        assert!(outcome.added.is_empty());
        assert_eq!(outcome.config, existing);
    }

    #[test]
    fn save_config_atomic_round_trip_and_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "pos-backup-watcher-save-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let config_path = root.join(CONFIG_FILE_NAME);
        let first = Config {
            pairs: vec![pair(r"D:\A\BackupA.fdb", r"\\NAS\Share\A")],
            ..default_config()
        };
        save_config_atomic(&config_path, &first).unwrap();
        let (parsed, errors) =
            parse_config(&fs::read_to_string(&config_path).unwrap());
        assert!(errors.is_empty());
        assert_eq!(parsed, first);
        // Overwrite with an appended config; no temp/backup files
        // are left behind.
        let outcome = append_pairs(
            Some(&first),
            vec![pair(r"E:\B\BackupB.fdb", r"\\NAS\Share\B")],
        );
        save_config_atomic(&config_path, &outcome.config).unwrap();
        let (parsed, errors) =
            parse_config(&fs::read_to_string(&config_path).unwrap());
        assert!(errors.is_empty());
        assert_eq!(parsed.pairs.len(), 2);
        let leftovers: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != CONFIG_FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "{:?}", leftovers);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_add_flag_parses() {
        let cli = parse_args(["--add".to_string()].into_iter()).unwrap();
        assert!(cli.add);
        assert!(!cli.configure);
    }

    #[test]
    fn language_parsing_and_config_round_trip() {
        assert_eq!(Lang::parse("zh-TW"), Some(Lang::ZhTw));
        assert_eq!(Lang::parse("en"), Some(Lang::En));
        assert_eq!(Lang::parse("de"), Some(Lang::De));
        assert_eq!(Lang::parse("fr"), None);
        // Missing key defaults to zh-TW; invalid falls back with error.
        let (config, errors) = parse_config("[A]\nSourceFile=D:\\A.fdb\nNasFolder=\\\\NAS\\Share\\A\n");
        assert!(errors.is_empty());
        assert_eq!(config.language, Lang::ZhTw);
        let (config, errors) = parse_config("Language=xx\n[A]\nSourceFile=D:\\A.fdb\nNasFolder=\\\\NAS\\Share\\A\n");
        assert_eq!(config.language, Lang::ZhTw);
        assert_eq!(errors.len(), 1);
        // Round-trip + append merge preserve Language.
        let (config, _) = parse_config("Language=de\n[A]\nSourceFile=D:\\A.fdb\nNasFolder=\\\\NAS\\Share\\A\n");
        assert_eq!(config.language, Lang::De);
        let outcome = append_pairs(
            Some(&config),
            vec![pair(r"E:\B\B.fdb", r"\\NAS\Share\B")],
        );
        assert_eq!(outcome.config.language, Lang::De);
        let (again, errors) = parse_config(&format_config(&outcome.config));
        assert!(errors.is_empty());
        assert_eq!(again.language, Lang::De);
        assert!(format_config(&outcome.config).contains("Language=de"));
    }

    #[test]
    fn ui_string_table_complete_all_languages() {
        for key in UI_KEYS {
            for lang in [Lang::ZhTw, Lang::En, Lang::De] {
                assert!(
                    !ui_text(lang, key).is_empty(),
                    "missing {} for {:?}",
                    key,
                    lang
                );
            }
        }
    }

    #[test]
    fn own_file_guard_detection() {
        let dir = PathBuf::from(r"C:\POS-Backup-Watcher");
        let config = dir.join(CONFIG_FILE_NAME);
        let own = vec![
            dir.join(LOG_FILE_NAME),
            config.clone(),
            dir.join("pos-backup-watcher.exe"),
        ];
        assert!(is_own_file(&dir.join(LOG_FILE_NAME), &own));
        assert!(is_own_file(&config, &own));
        assert!(is_own_file(&dir.join("pos-backup-watcher.exe"), &own));
        // Case-insensitive.
        assert!(is_own_file(
            &PathBuf::from(r"c:\pos-backup-watcher\POS-BACKUP-WATCHER.LOG"),
            &own
        ));
        assert!(!is_own_file(&dir.join("BackupA.fdb"), &own));
        assert!(!is_own_file(
            &PathBuf::from(r"D:\Data\pos-backup-watcher.log"),
            &own
        ));
    }

    #[test]
    fn nested_pair_rejection() {
        assert!(pair_nesting_invalid(
            Path::new(r"D:\Data"),
            Path::new(r"D:\Data\Backups")
        ));
        assert!(pair_nesting_invalid(
            Path::new(r"D:\Data\Sub"),
            Path::new(r"D:\Data")
        ));
        assert!(pair_nesting_invalid(
            Path::new(r"D:\Data"),
            Path::new(r"d:\data")
        ));
        assert!(!pair_nesting_invalid(
            Path::new(r"D:\Data"),
            Path::new(r"\\NAS\Share\Data")
        ));
        assert!(!pair_nesting_invalid(
            Path::new(r"D:\Data"),
            Path::new(r"D:\DataBackup")
        ));
    }

    #[test]
    fn decode_console_output_no_mojibake() {
        assert_eq!(decode_console_output("hello".as_bytes()), "hello");
        // UTF-16LE BOM.
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "錯誤".encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        assert_eq!(decode_console_output(&utf16), "錯誤");
        // Invalid UTF-8 (Big5 bytes): no replacement characters.
        let big5 = [0xBF, 0xF9, 0xBB, 0x7E];
        let decoded = decode_console_output(&big5);
        assert!(!decoded.contains('\u{fffd}'), "{:?}", decoded);
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "pos-backup-watcher-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn folder_backup_end_to_end() {
        let root = temp_root("folder-e2e");
        let src = root.join("MyData");
        fs::create_dir_all(src.join("sub").join("deep")).unwrap();
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(src.join("a.txt"), b"alpha").unwrap();
        fs::write(src.join("sub").join("b.xlsx"), b"sheet").unwrap();
        fs::write(src.join("sub").join("deep").join("c.fdb"), b"db").unwrap();
        let dest = root.join("dest");
        fs::create_dir_all(&dest).unwrap();
        // Pre-existing old versions: retention keeps latest 10.
        for day in 1..=11 {
            fs::write(
                dest.join(format!("MyData-202601{:02}-120000.zip", day)),
                b"old",
            )
            .unwrap();
        }
        let logger = Logger::new(root.join("test.log"), LOG_MAX_BYTES);
        assert!(sync_one_file(&logger, &src, "MyData", &dest, true, 0, false, DEFAULT_KEEP_MONTHLY_MONTHS));
        let zips: Vec<PathBuf> = fs::read_dir(&dest)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|e| e == "zip").unwrap_or(false))
            .collect();
        assert_eq!(zips.len(), 10, "retention keeps latest 10 folder zips");
        let newest = zips
            .iter()
            .max_by(|a, b| a.file_name().cmp(&b.file_name()))
            .unwrap();
        let file = File::open(newest).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(names.contains(&"MyData/".to_string()), "{:?}", names);
        assert!(names.contains(&"MyData/a.txt".to_string()), "{:?}", names);
        assert!(names.contains(&"MyData/sub/b.xlsx".to_string()), "{:?}", names);
        assert!(
            names.contains(&"MyData/sub/deep/c.fdb".to_string()),
            "{:?}",
            names
        );
        assert!(names.contains(&"MyData/empty/".to_string()), "{:?}", names);
        // Per-extension compression inside the tree.
        let xlsx = archive.by_name("MyData/sub/b.xlsx").unwrap();
        assert_eq!(xlsx.compression(), zip::CompressionMethod::Stored);
        drop(xlsx);
        let txt = archive.by_name("MyData/a.txt").unwrap();
        assert_eq!(txt.compression(), zip::CompressionMethod::Deflated);
        drop(txt);
        drop(archive);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_signature_detects_modify_add_delete() {
        let root = temp_root("folder-sig");
        let src = root.join("Tree");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"one").unwrap();
        let sig1 = signature(&src).unwrap();
        assert_eq!(sig1.file_count, 1);
        assert_eq!(sig1.total_size, 3);
        // Modify (size change).
        fs::write(src.join("a.txt"), b"one-two-three").unwrap();
        let sig2 = signature(&src).unwrap();
        assert_ne!(sig1, sig2);
        // Add.
        fs::write(src.join("b.txt"), b"x").unwrap();
        let sig3 = signature(&src).unwrap();
        assert_eq!(sig3.file_count, 2);
        assert_ne!(sig2, sig3);
        // Delete.
        fs::remove_file(src.join("b.txt")).unwrap();
        let sig4 = signature(&src).unwrap();
        assert_eq!(sig4.file_count, 1);
        assert_ne!(sig3, sig4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_zip_skips_symlinks_and_excludes_own_files() {
        let root = temp_root("folder-skip");
        let src = root.join("App");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("keep.txt"), b"keep").unwrap();
        let own_log = src.join(LOG_FILE_NAME);
        fs::write(&own_log, b"log").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(src.join("keep.txt"), src.join("link.txt")).unwrap();
        let zip_path = root.join("out.zip");
        let outcome = write_zip_folder(&src, &zip_path, &[own_log]).unwrap();
        assert_eq!(outcome.excluded_own.len(), 1);
        #[cfg(unix)]
        assert_eq!(outcome.skipped_symlinks, 1);
        let file = File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(names.contains(&"App/keep.txt".to_string()), "{:?}", names);
        assert!(
            !names.iter().any(|n| n.contains(LOG_FILE_NAME)),
            "{:?}",
            names
        );
        assert!(!names.iter().any(|n| n.contains("link.txt")), "{:?}", names);
        drop(archive);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_file_folder_append_and_prefixes() {
        let root = temp_root("mixed-append");
        let folder = root.join("Backup");
        fs::create_dir_all(&folder).unwrap();
        let existing = Config {
            pairs: vec![pair(r"D:\A\Backup.fdb", r"\\NAS\Share\A")],
            ..default_config()
        };
        let outcome = append_pairs(
            Some(&existing),
            vec![Pair {
                source_file: folder.clone(),
                nas_folder: PathBuf::from(r"\NAS\Share\Folder"),
            }],
        );
        assert_eq!(outcome.added.len(), 1);
        let sources: Vec<PathBuf> = outcome
            .config
            .pairs
            .iter()
            .map(|pair| pair.source_file.clone())
            .collect();
        // File Backup.fdb -> Backup; folder Backup -> Backup-2.
        assert_eq!(assign_prefixes(&sources), vec!["Backup", "Backup-2"]);
        let _ = fs::remove_dir_all(&root);
    }

    fn watch_pair(source: &str, nas: &str, prefix: &str) -> WatchPair {
        WatchPair {
            pair: pair(source, nas),
            prefix: prefix.to_string(),
            state: PairState {
                last_seen: None,
                last_sync: None,
                pending: false,
                        missing_reported: false,
                next_check: Instant::now(),
                alerts: FailureTracker::default(),
            },
            needs_initial_sync: false,
        }
    }

    #[test]
    fn hot_reload_merge_add_remove_change_preserves_unchanged_state() {
        let now = Instant::now();
        let last_sync = now - Duration::from_secs(300);
        let due = now + Duration::from_secs(600);
        let mut unchanged = watch_pair("/data/A.fdb", "/nas/A", "A");
        unchanged.state.last_sync = Some(last_sync);
        unchanged.state.pending = true;
        unchanged.state.next_check = due;
        let mut removed = watch_pair("/data/B.fdb", "/nas/B", "B");
        removed.state.pending = true;

        let changed = watch_pair("/data/C.fdb", "/nas/C-old", "C");
        let outcome = merge_reloaded_pairs(
            vec![unchanged, removed, changed],
            &[
                pair("/data/A.fdb", "/nas/A"),
                pair("/data/C.fdb", "/nas/C-new"),
                pair("/data/D.fdb", "/nas/D"),
            ],
            now,
        );
        assert_eq!(outcome.added, vec![pair("/data/D.fdb", "/nas/D")]);
        assert_eq!(outcome.removed, vec![pair("/data/B.fdb", "/nas/B")]);
        assert_eq!(outcome.changed, vec![pair("/data/C.fdb", "/nas/C-new")]);
        assert_eq!(outcome.watch.len(), 3);
        // Unchanged pair: throttle clock, pending schedule, and
        // idle state all survive the reload (no duplicate sync).
        let a = &outcome.watch[0];
        assert_eq!(a.state.last_sync, Some(last_sync));
        assert!(a.state.pending);
        assert_eq!(a.state.next_check,due);
        assert!(!a.needs_initial_sync);
        // Destination-changed pair: prompt sync to the new folder.
        let c = &outcome.watch[1];
        assert_eq!(c.pair.nas_folder, PathBuf::from("/nas/C-new"));
        assert!(c.state.pending);

        // Added pair: initial sync scheduled; removed pair gone
        // with its pending sync cancelled.
        let d = &outcome.watch[2];
        assert!(d.needs_initial_sync);
        assert!(outcome
            .watch
            .iter()
            .all(|w| w.pair.source_file != PathBuf::from("/data/B.fdb")));
    }

    #[test]
    fn config_watcher_debounce_invalid_and_missing() {
        let root = temp_root("config-watcher");
        let config_path = root.join(CONFIG_FILE_NAME);
        let one = Config {
            pairs: vec![pair("/data/A.fdb", "/nas/A")],
            ..default_config()
        };
        fs::write(&config_path, format_config(&one)).unwrap();
        let mut watcher = ConfigWatcher::new(config_path.clone());
        assert!(matches!(watcher.poll(), ConfigReload::Unchanged));

        // Change seen once = Pending (debounce); stable on the
        // second poll = Ready with the new pair.
        let two = Config {
            pairs: vec![pair("/data/A.fdb", "/nas/A"), pair("/data/B.fdb", "/nas/B")],
            ..default_config()
        };
        fs::write(&config_path, format_config(&two)).unwrap();
        assert!(matches!(watcher.poll(), ConfigReload::Pending));
        match watcher.poll() {
            ConfigReload::Ready(config) => assert_eq!(config.pairs.len(), 2),
            _ => panic!("stable config change must reload"),
        }
        assert!(matches!(watcher.poll(), ConfigReload::Unchanged));

        // Invalid config: reported once, previous config kept
        // (no Ready), and not re-reported until it changes again.
        fs::write(&config_path, "[A]\nSourceFile=/data/A.fdb\n").unwrap();
        assert!(matches!(watcher.poll(), ConfigReload::Pending));
        assert!(matches!(watcher.poll(), ConfigReload::Invalid(_)));
        assert!(matches!(watcher.poll(), ConfigReload::Unchanged));

        // Deleted config: Invalid once, pairs kept by caller.
        fs::remove_file(&config_path).unwrap();
        assert!(matches!(watcher.poll(), ConfigReload::Invalid(_)));
        assert!(matches!(watcher.poll(), ConfigReload::Unchanged));

        // Recreated with valid content: reloads again.
        fs::write(&config_path, format_config(&one)).unwrap();
        assert!(matches!(watcher.poll(), ConfigReload::Pending));
        match watcher.poll() {
            ConfigReload::Ready(config) => assert_eq!(config.pairs.len(), 1),
            _ => panic!("recreated config must reload"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hot_reload_added_pair_syncs_without_restart_end_to_end() {
        let root = temp_root("hot-reload-e2e");
        let src_a = root.join("A.fdb");
        let src_b = root.join("B.fdb");
        fs::write(&src_a, b"alpha backup").unwrap();
        fs::write(&src_b, b"bravo backup").unwrap();
        let dest_a = root.join("dest-a");
        let dest_b = root.join("dest-b");
        fs::create_dir_all(&dest_a).unwrap();
        fs::create_dir_all(&dest_b).unwrap();
        let config_path = root.join(CONFIG_FILE_NAME);
        let pair_a = Pair {
            source_file: src_a.clone(),
            nas_folder: dest_a.clone(),
        };
        let pair_b = Pair {
            source_file: src_b.clone(),
            nas_folder: dest_b.clone(),
        };
        let initial = Config {
            pairs: vec![pair_a.clone()],
            ..default_config()
        };
        fs::write(&config_path, format_config(&initial)).unwrap();
        // Running instance state for pair A with a throttle clock.
        let mut running = watch_pair(
            &src_a.to_string_lossy(),
            &dest_a.to_string_lossy(),
            "A",
        );
        running.state.last_sync = Some(Instant::now());
        let last_sync_a = running.state.last_sync;
        let mut watcher = ConfigWatcher::new(config_path.clone());
        assert!(matches!(watcher.poll(), ConfigReload::Unchanged));

        // Settings window / hand edit adds pair B while running.
        let updated = Config {
            pairs: vec![pair_a.clone(), pair_b.clone()],
            ..default_config()
        };
        fs::write(&config_path, format_config(&updated)).unwrap();
        assert!(matches!(watcher.poll(), ConfigReload::Pending));
        let reloaded = match watcher.poll() {
            ConfigReload::Ready(config) => config,
            _ => panic!("added pair config must hot-reload"),
        };
        let outcome = merge_reloaded_pairs(vec![running], &reloaded.pairs, Instant::now());
        assert_eq!(outcome.added, vec![pair_b.clone()]);
        assert_eq!(outcome.watch[0].state.last_sync, last_sync_a);
        let added = &outcome.watch[1];
        assert!(added.needs_initial_sync);

        // The watch loop's initial-sync step for the added pair
        // (already_stable=true here to keep the test fast; the
        // loop passes false so the stability wait applies).
        let logger = Logger::new(root.join("test.log"), LOG_MAX_BYTES);
        assert!(sync_one_file(
            &logger,
            &added.pair.source_file,
            &added.prefix,
            &added.pair.nas_folder,
            true,
            0,
            false,
            DEFAULT_KEEP_MONTHLY_MONTHS
        ));
        let zips: Vec<PathBuf> = fs::read_dir(&dest_b)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|e| e == "zip").unwrap_or(false))
            .collect();
        assert_eq!(zips.len(), 1, "added pair synced without restart");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn large_folder_signature_and_zip_streaming() {
        // Memory audit (0.5): 10,000 small files. The signature
        // scan retains only aggregates (count/size/newest mtime)
        // and the folder ZIP streams entries as visited; neither
        // retains a full file list.
        let root = temp_root("large-folder");
        let src = root.join("BigTree");
        for dir in 0..100 {
            let sub = src.join(format!("dir{:03}", dir));
            fs::create_dir_all(&sub).unwrap();
            for file in 0..100 {
                fs::write(sub.join(format!("f{:03}.txt", file)), b"x").unwrap();
            }
        }
        let sig = scan_tree_signature(&src, &[]).unwrap();
        assert_eq!(sig.file_count, 10_000);
        assert_eq!(sig.total_size, 10_000);
        assert_eq!(sig.dir_count, 101);
        assert!(sig.newest_mtime.is_some());
        let zip_path = root.join("big.zip");
        let outcome = write_zip_folder(&src, &zip_path, &[]).unwrap();
        assert_eq!(outcome.skipped_unreadable_total, 0);
        let file = File::open(&zip_path).unwrap();
        let archive = zip::ZipArchive::new(file).unwrap();
        assert_eq!(archive.len(), 10_101);
        let _ = fs::remove_dir_all(&root);
    }
}
