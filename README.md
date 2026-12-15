# POS2000 / WinCC Backup 0.8.3 (Rust)

0.8.3 fixes ZIP entry timestamps: entries inside each ZIP now carry the source file modification time (folder entries their own mtime, WinCC export entries the export time) instead of a zero/default DOS date that Explorer showed as 1899-12-30. ZIP DOS timestamps have 2-second granularity and store local time without timezone. Existing ZIPs keep their old inner date; new syncs are correct. WinCC export ZIPs are now named `<db>--<sha256>-YYYYMMDD-HHMMSS.zip` (local export completion time); identity remains db + content hash, so identical re-exports dedupe against both the new and the old `<db>--<sha256>.zip` names, and retention recognizes both forms. 0.8.2 added a literal, editable TagLogging Fast database prefix, recently recorded backup status, and scrolling to the latest log entry. Existing timing and retention remain unchanged.

0.8.0: Both polling intervals are independent, default 15 minutes (1–1440), and both default to latest 10 plus the last of each of the most recent 12 calendar months. This replaces the old POS adaptive polling and WinCC daily task; old POS keys remain readable for rollback. See docs/部署與驗收.md for current deployment and migration. Configure 1 POS → 2 WinCC → 3 Scheduling. Page 3 holds language controls for all pages and the Windows schedule actions. Closing the GUI does not create or start a task.

WinCC remote read-only backup was added as a separate page, with its own Windows Task Scheduler command and verified SMB publication. See [deployment and acceptance](docs/部署與驗收.md). The remaining sections document the existing POS2000 watcher inherited from 0.6.1.

A single-executable resident watcher for **two or more files of
any type** — POS2000 database backups (`.fdb`), documents,
spreadsheets, images, archives, extensionless files — each with
**its own destination folder**. When a file changes, it zips that
file (exactly one file per ZIP, original filename preserved inside)
and syncs it to that file's NAS folder as
`<FileStem>-YYYYMMDD-HHMMSS.zip` (e.g. `BackupA-20261212-161530.zip`;
the date/time is that source file's local modification time),
keeping the **latest 10 versions per file** plus the **last
version of each of the most recent 12 months** in its folder.
Each file is handled independently: its own change detection,
wait-stable check, ZIP, destination, and retention. One file
failing never blocks the others. If two source files share the
same stem (same name in different folders), their ZIP prefixes are
disambiguated in config order (`Backup`, `Backup-2`, ...) with a
logged warning, so their ZIPs and retention never collide.
Version 0.6.1 adds **Windows 7 legacy builds** (see "Which download" below); no functional change from 0.6. Version 0.6 adds **monthly retention** (in addition to the
latest 10, the last version of each of the most recent
`KeepMonthlyMonths` calendar months is kept, default 12) and
**failure alerts** (a visible popup when a sync ultimately
fails, throttled to once per hour per pair). Version 0.5 added **config hot-reload**: the resident instance
polls the config file every 5 seconds and applies added, removed,
or changed pairs and global settings within a few seconds — pairs
added in the settings window while the watcher is resident start
being watched (with a prompt initial sync) without waiting for
the next logon or restart. Unchanged pairs keep their throttle
clocks and pending schedules; an invalid or half-written config
is ignored with a log warning and the previous configuration
keeps running. Version 0.4 fixed the launch behaviour: every interactive launch
(plain double-click, no flags) opens the settings window first,
whether a config already exists or not, so new files/folders can
be added on later runs too. Closing the Windows settings GUI does not start a task.
`--background` (logon task) and the new `--watch` flag skip the
window and watch immediately. Version 0.3 added: append mode (the settings window's
**新增一組備份檔與資料夾** button and the `--add` flag append new
pairs without replacing existing ones, so files in different
folders can be added group by group); **folder backup**
(**新增資料夾備份** button / `--add-folder`); a settings-window
language switch (繁體中文 / English / Deutsch); a self-monitoring
guard (the program's own log/config/exe can never be a source);
and 32-bit x86 + 64-bit x64 builds. Version 0.2 was the integrated release:
general-file backup, logon autostart with a settings window,
schedule verification, single-instance protection, and background
mode, on top of the 0.1 sync engine (multi-file SMB sync,
15-minute throttle, adaptive idle, log rotation, network
optimisation).

> **Warning: monitor a backup file, not the live running database
> file.** Copying a Firebird database while it is running can
> produce an inconsistent copy. Let your existing backup process
> produce the backup file first; this program then zips and syncs
> that file to the NAS.

## Usage

```
pos-backup-watcher [--once] [--configure] [--add] [--add-folder] [--background] [--watch]
pos-backup-watcher --settings
pos-backup-watcher --install-autostart
pos-backup-watcher --uninstall-autostart
pos-backup-watcher --autostart-status
pos-backup-watcher --verify-autostart
pos-backup-watcher --help
pos-backup-watcher --version
```

- **First run:** a native Windows multi-select dialog asks for the
  backup file(s) (**any file type** — the picker defaults to All
  Files, with a Firebird `.fdb` filter as a convenience; Ctrl/Shift
  click for two or more, a single file is fine), then **one folder dialog per
  selected file** asks for that file's NAS destination folder
  (the dialog title names the file, e.g. "Select the NAS folder
  for BackupA.fdb"). The pairs are saved to
  `pos-backup-watcher.config.txt` next to the executable.
  Cancelling any dialog aborts
  configuration without writing a partial config. When
  reconfiguring, each folder dialog is pre-filled with that file's
  previously configured folder.
- **`--configure`** re-opens the selection dialogs (starting from
  the previously saved locations) and **replaces** all configured
  pairs with the new selection.
- **Adding files from different folders (append mode, 0.3):** the
  Windows file picker multi-selects only within one folder, so to
  monitor files that live in different folders, configure the
  first group normally, then click **新增一組備份檔與資料夾** in
  the settings window (or run `--add`) once per additional folder:
  pick that folder's file(s), then each file's NAS destination
  folder. New pairs are **appended**; existing pairs and global
  config keys (throttle, idle, bandwidth, hash verification) are
  preserved. A source file that is already configured is skipped
  with a message naming it, never duplicated. Cancelling any
  dialog aborts the append and leaves the config untouched. With
  no config yet, append behaves like first-run configuration.
  Hand-editing the config file (below) also still works.
- **Every interactive launch opens the settings window first
  (0.4):** double-clicking the exe (no flags) always shows the
  settings window — on first run after the picker flow, on later
  runs directly, showing autostart status, the configured pair
  count/list, and all buttons （安裝/移除自動啟動、測試排程、
  重新選擇、新增一組、新增資料夾備份、開啟 log 資料夾、語言
  切換）. Add files/folders there on any run. On Windows, closing the
  window only exits settings. Start monitoring explicitly from page 3. If a resident instance is already running, the
  window still opens with a notice; closing it exits without
  starting a second watcher; the resident instance hot-reloads
  the config within a few seconds, so added pairs start being
  watched immediately, with no restart and no waiting for the
  next logon.
- **Config hot-reload (0.5):** in watch mode (including the
  `--background` resident instance) the config file signature
  (length + mtime + content hash, reliable over SMB) is checked
  every 5-second poll cycle; a change must be stable across two
  checks before it is applied, so a half-written config is never
  used. Added pairs are watched immediately and get a prompt
  initial sync (stability wait applies; their throttle clock
  starts from that sync); removed pairs stop being watched and
  their pending syncs are cancelled; a changed destination
  syncs promptly to the new folder; global settings (throttle,
  idle, bandwidth, hash verification, log rotation, language)
  apply from the reload. Unchanged pairs keep their state — no
  duplicate syncs. Hand edits to the config file go through the
  same path. If the config is deleted or becomes invalid, the
  previous configuration keeps running and a warning is logged;
  fixing or recreating the file reloads it.
- **`--watch`** skips the settings window and watches
  immediately (scripted/manual console runs); **`--background`**
  does the same and hides the console (used by the logon task).
- **`--once`** syncs every configured pair once and exits (exit
  code 0 only if every pair succeeded).
- Watch mode is **single-instance**: a second watcher never
  syncs against the resident one (`--once`, `--add`,
  `--add-folder`, `--settings`, and the autostart management
  flags bypass the check).
- **Folder backup (0.3):** click **新增資料夾備份** in the
  settings window (or run `--add-folder`), pick the folder(s) to
  back up, then each folder's NAS destination. Each sync writes
  one `<FolderName>-YYYYMMDD-HHMMSS.zip` (timestamp = newest file
  mtime in the tree, or sync time for an empty folder) containing
  the whole tree with relative paths and the top folder as root
  entry; empty subfolders are preserved; Stored/Deflate is chosen
  per file extension; retention keeps the latest 10 per folder.
  Change detection polls a metadata signature (file count + total
  size + newest mtime), so a same-size, same-mtime content
  rewrite is not detected. Symlinks/junctions are skipped, never
  followed; unreadable/locked files are skipped with a log
  warning naming them and the rest still backs up. A destination
  inside the source folder (or the source inside the
  destination) is rejected. If the program's own folder is
  backed up, its log/config/exe are excluded from the ZIP.
- **Self-monitoring guard:** the program's own
  `pos-backup-watcher.log`, config file, and exe can never be
  selected as a source (syncing the log would change the log and
  re-sync forever). A hand-edited config containing such a pair
  is skipped at startup with a log warning.
- **Keep the exe in a local folder** (e.g. `C:\POS-Backup-Watcher`)
  with its config and log; only the destinations belong on the
  NAS. Running the exe itself from a UNC share makes logon
  autostart depend on network and SMB authentication being ready
  at sign-in.
- **Language:** the settings window has 繁體中文 / English /
  Deutsch switch buttons; switching re-labels the window
  immediately and saves `Language=zh-TW|en|de` in the config
  (default `zh-TW`). The settings window and picker dialogs are
  localized; console and log output stay in English.
- **Which download:** Windows 10/11 64-bit →
  `...-msvc-crt-static.exe` (x64); Windows 10/11 32-bit →
  `...-msvc-crt-static-x86.exe`. The x86 build also runs on
  64-bit Windows, but x64 is preferred there. Windows 10/11 are
  verified via CI.
- **Windows 7:** use the legacy builds
  `...-msvc-crt-static-win7-x86.exe` (32-bit Windows 7) or
  `...-msvc-crt-static-win7.exe` (64-bit Windows 7). The regular
  builds will not start on Windows 7: the modern Rust standard
  library statically imports Windows 8/10 APIs (e.g.
  `WaitOnAddress`, `GetSystemTimePreciseAsFileTime`,
  `ProcessPrng`). The legacy builds are compiled for the Rust
  `i686-win7-windows-msvc` / `x86_64-win7-windows-msvc` targets
  with `build-std`, and CI verifies their import tables contain
  none of those Windows 8/10-only APIs. They are otherwise the
  same program with the same features. Windows XP is still not
  supported.

## Architecture: resident from logon (autostart)

The watcher is designed to run resident from the moment you sign
in to Windows, built into the software rather than set up by hand:

- **Settings window** (every interactive launch, or `--settings`
  for window-only) with buttons (zh-TW labels):
  **安裝開機自動啟動** (install autostart), **移除自動啟動**
  (remove autostart), **測試排程** (test the schedule, PASS/FAIL
  per item), **重新選擇備份檔與資料夾** (re-pick files/folders,
  replacing file pairs; folder pairs are preserved),
  **新增一組備份檔與資料夾** (append new file pairs),
  **新增資料夾備份** (append folder backup pairs), **開啟 log
  資料夾** (open the log folder), 關閉 (close), and the
  繁體中文 / English / Deutsch language switch buttons. The
  window shows the current autostart status (installed or not,
  task name, exe path) and the configured pair count/list,
  refreshed after relevant changes. On Windows, closing it exits settings without starting a backup. After first-run configuration is saved, this window
  opens so you click install yourself — autostart is never
  installed silently.
- **Console equivalents** for scripting: `--install-autostart`,
  `--uninstall-autostart` (idempotent; never touches config, log,
  or backups), `--autostart-status`, and `--verify-autostart`.
- **Mechanism:** a Windows **Task Scheduler task** named
  `POS Backup Watcher`, triggered **at user logon**, running this
  exe with `--background` (console window hidden, log file
  unchanged), limited run level (no admin), restart on failure
  (every 1 minute, up to 3 times), ignore new instances, no
  execution time limit, start only if a network is available.
  The task definition contains only the exe path and
  `--background`; no credentials are stored anywhere.
- **Why a logon task, not a Windows Service:** SMB destination
  access relies on the signed-in user's saved Windows credentials
  and mapped drives, and first-run configuration needs interactive
  dialogs. A SYSTEM service runs in session 0 with neither, so it
  could not reach the NAS shares. Sign-in is therefore the
  correct "boot" point for this SMB design; the watcher does not
  run before logon.
- **Verify the schedule (`--verify-autostart` or the 測試排程
  button):** queries the task and checks, PASS/FAIL per item, that
  the task exists, the trigger is logon, the action executable is
  this exe, the arguments contain `--background`, and the working
  directory is the exe folder. Then, only if no watcher instance
  is currently resident, it runs the task on demand
  (`schtasks /Run`), confirms a new startup line appears in
  `pos-backup-watcher.log`, ends the task (`schtasks /End`), and
  confirms the test instance stopped. If an instance is already
  resident it is **not** killed: the definition is verified and
  the test run is reported as skipped with that reason. Overall
  PASS requires the definition checks plus a passed or
  legitimately skipped test run.
- **Stop / check a background instance:** end the task in Task
  Scheduler or end the process in Task Manager; check it is alive
  via the log timestamps in `pos-backup-watcher.log` and
  `--autostart-status`.

## General files, naming, and compression choice

Any regular file can be monitored: documents, spreadsheets,
images, archives, extensionless files, multi-dot names
(`report.2026.12.xlsx`), names with spaces or Unicode. The outer
ZIP name is `<prefix>-YYYYMMDD-HHMMSS.zip` from the source file's
modification time, where the prefix is the file stem (name minus
its final extension; an extensionless or dotfile name is its own
stem). Duplicate prefixes are disambiguated (`-2`, `-3`) and
keep-latest-10 retention applies per prefix in that file's own
folder, for any file type. The inner ZIP entry keeps the original
filename exactly.

Compression is chosen per file: already-compressed formats
(`zip`, `7z`, `rar`, `gz`, `bz2`, `xz`, `zst`, `jpg`, `jpeg`,
`png`, `gif`, `webp`, `mp4`, `mkv`, `mov`, `avi`, `mp3`, `flac`,
`ogg`, `pdf`, `docx`, `xlsx`, `pptx`, `epub`) are **Stored**
without Deflate to save CPU; everything else, including `.fdb`,
is **Deflated** as before.

> **POS2000 note:** a `.fdb` source stays Deflated, so POS2000 FDB
> Stats can read the outer ZIP directly. Backing up an
> already-zipped POS backup (`.zip` source) produces a
> zip-inside-zip that the exporter **cannot** read directly —
> for POS2000 use, monitor the `.fdb` file itself.

## How a sync works

1. Wait until the backup file is stable: size and modification
   time unchanged for 15 seconds (giving up after 600 seconds),
   so a half-written backup is never grabbed.
2. Stream the file into a ZIP containing only the original file
   at the root under its exact name (Deflate, or Stored for
   already-compressed formats — see above), so a `.fdb` ZIP stays
   directly readable by POS2000 FDB Stats. The whole backup file is never
   loaded into memory; the SHA-256 is streamed too.
3. Write the ZIP to that file's NAS folder under a temporary name
   first, then rename it to `<FileStem>-YYYYMMDD-HHMMSS.zip`, so
   the NAS never holds a half-written ZIP. Re-syncing the same
   backup produces the same filename and overwrites it.
4. Delete older ZIPs **for that prefix in that folder only** so
   its latest 10 versions remain, **plus** the last (newest)
   version of each of the most recent `KeepMonthlyMonths`
   calendar months (default 12, by the timestamp embedded in
   the filename). A version kept by either rule survives.
   Other files, and other pairs' folders, are untouched.
5. Log every sync (timestamp, final path, size, SHA-256) and
   every deletion to the console and to
   `pos-backup-watcher.log` next to the executable. A missing
   source file or an unreachable NAS is logged, not fatal: the
   watcher keeps running and retries on the next change.

## Timing: change-triggered, throttled, adaptive

Each file is independent and in one of two states:

| State | Check interval | Sync rule |
|---|---|---|
| **Active** (initial, and after any change) | Poll every 5 seconds | At most one sync per 15 minutes per file, with coalescing (below) |
| **Idle** (no change for 60 minutes) | Check every **5 minutes** | Nothing to sync while unchanged; a detected change wakes the file to Active and syncs immediately after the stability wait, bypassing the throttle |

How the balance works in Active:

- A detected change first waits for **stability**: size and mtime
  unchanged for 15 seconds, so a half-written backup is never
  synced.
- Then the **15-minute minimum sync interval** applies, measured
  from that file's last *successful* sync. If 15 minutes have
  passed, it syncs immediately. If the change arrives inside the
  window, it is **coalesced**: marked pending and scheduled for
  exactly last-sync + 15 minutes; further changes join the same
  pending sync, which syncs the latest stable version when it
  fires (stability is re-checked at fire time). A pending change
  always eventually syncs, even with no further changes
  (**trailing sync**). So a change waits at most ~15 minutes
  (bounded delay), and load is at most 4 syncs/hour/file
  (bounded load). With keep-latest-10, 10 versions therefore
  cover at least 2.5 hours, longer when changes are less
  frequent — and monthly retention stretches the horizon:
  syncing every 15 minutes, the latest 10 cover hours while
  the last-of-month representatives cover 12 months, so a
  problem discovered months later still has a restore point.
- A **failed** sync does not start a new throttle window. It is
  logged, stays pending, and retries after 60 seconds (or after
  the configured interval if that is shorter), so a failing SMB
  share is not hammered every 5 seconds. Retention cleanup runs
  only after a successful sync.
- Startup sync and `--once` bypass throttle and idle. On Ctrl+C,
  any pending unsynced change is logged as a warning naming the
  file; it is not synced on exit.

Idle trade-off, stated plainly: in Idle the worst-case
change-detection delay equals the idle check interval. The
default is **5 minutes** (`IdleCheckIntervalMinutes=5`), not 60:
polling file metadata is cheap, 5 minutes caps detection delay
well within the 15-minute sync throttle, and it still cuts
polling 60x versus Active (12 checks/hour vs 720/hour). Setting
`IdleCheckIntervalMinutes=60` is allowed if you prefer it, at the
cost of up to 1 hour detection delay in Idle.

Timing config keys (global, outside the per-pair sections, all
optional):

```
MinSyncIntervalMinutes=15
IdleAfterMinutes=60
IdleCheckIntervalMinutes=5
```

`MinSyncIntervalMinutes=0` means no throttle (sync on every
stable change). `IdleAfterMinutes=0` means never enter Idle.
Second-based overrides (`MinSyncIntervalSeconds`,
`IdleAfterSeconds`, `IdleCheckIntervalSeconds`) are accepted as
advanced/test keys and win over the minute keys. Invalid values
fall back to the defaults with a logged warning.

## Retention: latest 10 plus monthly representatives

Cleanup runs after each pair's successful sync and deletes only
that prefix's ZIPs in that pair's folder. A version survives if
either rule keeps it:

- **Latest 10** versions overall, or
- **Last version of the month**: for each of the most recent
  `KeepMonthlyMonths` calendar months (global config key,
  default `12`; `0` disables monthly retention), the newest
  version whose filename timestamp falls in that month. The
  filename timestamp decides the month, never file mtime (SMB
  copies can change mtime). When a monthly representative
  expires out of the window it is deleted at the next cleanup;
  the log records deletions and how many last-of-month
  versions monthly retention saved beyond the latest 10.

Example: a backup changing every 15 minutes produces versions
whose latest 10 cover about 2.5 hours, but the monthly
representatives still hold one restore point per month for a
year. Folder backups follow the same rule per folder prefix.

## Failure alerts

When a sync **ultimately fails** (after the built-in retries —
including a destination unreachable at startup sync), a visible
alert popup appears in the user session, even when the watcher
runs resident via `--background`. It names the source,
destination, and error summary in the configured language
(Traditional Chinese / English / Deutsch); full detail stays
in the log. The popup is non-blocking (separate thread, at
most one alert dialog open at a time) and never stalls the
watch loop.

Throttling: the first failure of a pair alerts, then at most
once per `AlertRepeatMinutes` (global config key, default
`60`; `0` alerts on every failure) while it keeps failing.
`AlertOnFailure=false` disables popups entirely. When a
previously failing pair syncs successfully again, recovery is
logged (no popup). The same mechanism alerts when a config
hot-reload is invalid and the previous configuration keeps
running. Transient retry attempts that eventually succeed,
skipped locked files inside a folder backup, and retention
deletion failures are log-only, never popups. The settings
window status area shows the last failure summary (time, pair,
error) when one is outstanding; it clears after that pair's
next success. Alert settings hot-reload like other global keys.

## Memory use

The resident watcher is small and does not grow with the number
of monitored pairs or the size of the backups. Measured locally
on 2026-12-14 (Linux release build, `--watch`, after startup
sync): **1 pair RSS 3,572 KiB, 10 pairs 4,316 KiB, 50 pairs
4,344 KiB** — the base process is about 3.5-4.5 MB and the
per-pair increment is negligible (a pair's state is a few
timestamps and flags). The Windows working set is expected to be
the same order of magnitude; it has not been measured on
Windows yet.

Sync peaks are bounded by fixed buffers, regardless of file or
folder size: zipping, SHA-256, and the NAS copy all stream
through 1 MiB buffers, syncs run sequentially (never in
parallel), and no whole file is ever loaded into memory. Folder
signature scans retain only aggregates (file count, total size,
newest mtime) and folder ZIPs stream entries as the tree walk
visits them, so a folder with 10,000+ files does not retain a
file list (covered by a unit test). The log is appended line by
line with no in-memory accumulation, and rotation streams.
Config hot-reload diffing frees removed pairs' state.

The one theoretical growth vector is directory listing: an
extremely large destination folder makes the retention listing
(and an extremely wide source directory makes one walk step)
allocate in proportion to that folder's entry count, and
extremely deep/long paths allocate in proportion to path
length. Both are bounded by the folder itself and freed after
each sync. There is no auto-restart or memory-trim hack; none
is needed.

## SMB / NAS share

Each destination folder is an SMB share (different pairs may use
different shares). In each folder picker you can browse
**Network** to the NAS, type a UNC path in the address bar, or
select a mapped drive letter that points at the share. Either
form is stored verbatim in the config file (see the two-section
example below).

The source backup file may also be reached over SMB; neither path
is assumed to be a local disk.

**Credentials:** this program does **not** handle SMB credentials
and never stores or prompts for an SMB password. Windows must
already be signed in to the share (saved credentials in Windows
Credential Manager, or a mapped drive) before the program runs,
including when it is started by Task Scheduler. If the share is
not reachable or access is denied, the sync is logged as failed
(with the SMB path) and the watcher keeps running.

**Writing to the share:** the ZIP is first written to a temporary
name in the *same* destination folder, then renamed within that
folder to `<FileStem>-YYYYMMDD-HHMMSS.zip`, so the rename stays
inside one SMB share and the NAS never holds a half-written ZIP.
A same-timestamp re-sync removes the existing file first, then
renames. The copy + rename is retried up to 3 times (a few seconds
apart) for transient SMB disconnects or locks; each failed attempt
is logged. Old-version cleanup (keep latest 10 per file plus monthly
representatives) runs only
after that pair's successful sync, and only deletes that prefix's
ZIPs in that pair's folder; a deletion failure (locked file,
permission) is logged and does not fail the sync. Only subfolders
below an existing share are created — the program never tries to
create the share root itself (`\\NAS\Share`).

## Config file

`pos-backup-watcher.config.txt` next to the executable, UTF-8,
one section per (source file, destination folder) pair. Section
names are informational; blank lines and `#`/`;` comments are
tolerated, paths may contain `=`, and UNC backslashes are stored
verbatim:

```
[BackupA]
SourceFile=D:\Backup\BackupA.fdb
NasFolder=\\NAS\Share\POS2000-A

[BackupB]
SourceFile=D:\Backup\BackupB.fdb
NasFolder=\\NAS\Share\POS2000-B
```

`SourceFile=` may point to a **folder** for folder backup (the
key name is kept for compatibility with 0.2 configs). Global keys
(throttle, idle, bandwidth, `VerifyNasHash`, `Language`,
`KeepMonthlyMonths`, `AlertOnFailure`, `AlertRepeatMinutes`) sit
above the sections and are preserved by append/reconfigure
writes.

The old format with no sections (one `SourceFile=` + one
`NasFolder=`, or repeated `SourceFile=` lines sharing one
`NasFolder=`) still loads. A pair missing either value is logged
as a config error and is not synced; the other pairs still run.

On non-Windows systems there are no selection dialogs; create
this file manually if it is missing.

## Network optimisation (SMB)

- **Compress locally, transfer once.** The ZIP is built in local
  staging first (Deflate at the default/balanced level — the
  exporter reads Stored/Deflate, so the format never changes),
  then copied to the NAS temp name in **one** network transfer
  and renamed inside the SMB share. The program never zips
  directly onto the NAS: many small compressed writes over SMB
  are slow and leave partial files. Trade-off: local CPU time for
  compression in exchange for far fewer network bytes and one
  sequential transfer.
- **1 MiB streaming buffers everywhere** (ZIP writing, SHA-256,
  NAS copy); the backup and ZIP are never loaded into memory.
  The ZIP SHA-256 is computed from one streaming read of the
  staged *local* ZIP. After the NAS copy, verification is by
  destination file size matching the local ZIP size — the ZIP is
  **not** re-read from the NAS, which would double read traffic.
  Set `VerifyNasHash=true` only if you want that full re-read
  hash check despite the extra traffic (default `false`).
- **Skip redundant transfer.** If the final ZIP name already
  exists in that pair's destination folder with the same size,
  the network copy is skipped entirely ("already on NAS, skipped
  transfer" is logged) and the sync counts as successful for
  throttle/retention. This mainly saves a full re-upload on
  every program startup. Same name but different size overwrites
  via temp-then-rename as usual.
- **Sequential multi-file sync.** Pairs sync one at a time, never
  in parallel, to avoid SMB contention and unpredictable
  bandwidth spikes.
- **Optional bandwidth cap.** `MaxBandwidthMbps` (global,
  default `0` = unlimited) paces the NAS copy loop to
  approximately that rate; the cap is logged at startup when
  active.
- **Failure handling.** NAS copy + rename retries 3 times with
  backoff, deleting the partial temp file where possible; old
  versions are never deleted after a failed sync. There is no
  resumable/chunked transfer: a failed transfer restarts the
  copy, which is acceptable at the expected file size and
  15-minute throttle. Block-level delta sync was deliberately
  not adopted because the NAS copy must remain a plain ZIP the
  exporter can read directly.

Environment recommendations (not program guarantees — the
program cannot control these): wired gigabit Ethernet for the
backup PC and NAS on the same switch; SMB3 (disable SMB1);
avoid Wi-Fi for large backups; NAS disk throughput sufficient
for the backup size; jumbo frames only if every device on the
path supports them.

## Log file

`pos-backup-watcher.log` in the same folder as the executable is
the audit trail for sync history. It is append-mode UTF-8, one
event per line prefixed with a local timestamp
`[YYYY-MM-DD HH:MM:SS]`, mirrored to the console, and flushed
after every write so it survives a crash or power loss as far as
possible. Log-write failures are reported to the console only and
never crash syncing. No credentials are ever logged (the program
stores none); SMB paths in the log are expected.

Logged events include: startup (version, each configured
source -> destination pair, timing settings, config file path);
configuration dialogs shown/cancelled, config saved/loaded;
change detected and change coalesced into a pending throttled
sync with its scheduled time (once per pending period); sync
start and sync success (source file, destination folder, final
ZIP filename, source size, ZIP size, SHA-256, elapsed time);
sync failures with retry attempt numbers and the final failure
after retries; each old ZIP deleted by retention (filename and
folder) and any deletion failure; entering Idle (with the idle
check interval) and waking to Active; shutdown/Ctrl+C, including
a warning for any pending unsynced change.

**Rotation:** when the log exceeds 10 MB (`LogRotateMB=10`,
checked at startup and after sync events), it is compressed
into `pos-backup-watcher-YYYYMMDD-HHMMSS.log.zip` next to the
executable, containing exactly the rotated log under its original
name `pos-backup-watcher.log` (plain Deflate, readable by any
unzip tool). The ZIP is verified (entry name and size) before
the original log is replaced with a fresh one whose first line
records the rotation (previous size, ZIP filename, ZIP size);
if compression or verification fails, the original log is kept
untouched and the error is reported to the console. The latest
10 rotated log ZIPs are kept; older ones are deleted after a
successful rotation (each deletion logged). This retention
applies only to the program's own `pos-backup-watcher-*.log.zip`
files. `LogRotateBytes` is an advanced/test override for the
threshold.

## Build

Rust 1.89+, edition 2021. Dependencies are pinned in
`Cargo.lock`; builds use `--locked`.

```
cargo test --locked
cargo build --release --locked
```

The Windows executable is built with MSVC on GitHub Actions
(`windows-latest`, target `x86_64-pc-windows-msvc`) with the CRT
statically linked (`-C target-feature=+crt-static`), so it is a
true single file with no Visual C++ runtime dependency. It is a
console program: the console window shows the log output, the
selection dialogs and the `--settings` window pop up from it, and
`--background` hides the console for resident logon operation.
The CI workflow also smoke-tests the schedule on the Windows
runner (install, status, verify with on-demand run and log-line
check, uninstall, status), proving the task definition and
on-demand run; an actual sign-in trigger still needs one real
logon test on the target PC.

## License

Dual-licensed under MIT or Apache-2.0, at your option. See
`LICENSE-MIT` and `LICENSE-APACHE`.
