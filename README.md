# POS Backup Watcher 0.1 (Rust)

A single-executable watcher for **two or more** POS2000 database
**backup files**, each with **its own destination folder**. When a
backup file changes, it zips that file (exactly one `.fdb` per ZIP)
and syncs it to that file's NAS folder as
`<FileStem>-YYYYMMDD-HHMMSS.zip` (e.g. `BackupA-20261212-161530.zip`;
the date/time is that source file's local modification time),
keeping only the **latest 10 versions per file** in its folder.
Each file is handled independently: its own change detection,
wait-stable check, ZIP, destination, and retention. One file
failing never blocks the others. If two source files share the
same stem (same name in different folders), their ZIP prefixes are
disambiguated in config order (`Backup`, `Backup-2`, ...) with a
logged warning, so their ZIPs and retention never collide. This is the Rust version of the earlier PowerShell
script (`Watch-POS2000-Backup-To-NAS-r4.ps1`) and behaves the same.

> **Warning: monitor a backup file, not the live running database
> file.** Copying a Firebird database while it is running can
> produce an inconsistent copy. Let your existing backup process
> produce the backup file first; this program then zips and syncs
> that file to the NAS.

## Usage

```
pos-backup-watcher [--once] [--configure]
pos-backup-watcher --help
pos-backup-watcher --version
```

- **First run:** a native Windows multi-select dialog asks for the
  database backup file(s) (`.fdb`, Ctrl/Shift click for two or
  more; a single file is fine), then **one folder dialog per
  selected file** asks for that file's NAS destination folder
  (the dialog title names the file, e.g. "Select the NAS folder
  for BackupA.fdb"). The pairs are saved to
  `pos-backup-watcher.config.txt` next to the executable; later
  runs reuse them without dialogs. Cancelling any dialog aborts
  configuration without writing a partial config. When
  reconfiguring, each folder dialog is pre-filled with that file's
  previously configured folder.
- **`--configure`** re-opens the selection dialogs (starting from
  the previously saved locations).
- **`--once`** syncs every configured pair once and exits (exit
  code 0 only if every pair succeeded).
- With no arguments it syncs every pair once at startup, then
  polls all files every 5 seconds and re-syncs only the file that
  changed. Stop it with Ctrl+C. To run it at logon, add it to
  Windows Task Scheduler.

## How a sync works

1. Wait until the backup file is stable: size and modification
   time unchanged for 15 seconds (giving up after 600 seconds),
   so a half-written backup is never grabbed.
2. Stream the file into a ZIP (Deflate) containing only the
   original `.fdb` at the root, so POS2000 FDB Stats can read the
   ZIP directly. The whole backup (it can be ~424 MB) is never
   loaded into memory; the SHA-256 is streamed too.
3. Write the ZIP to that file's NAS folder under a temporary name
   first, then rename it to `<FileStem>-YYYYMMDD-HHMMSS.zip`, so
   the NAS never holds a half-written ZIP. Re-syncing the same
   backup produces the same filename and overwrites it.
4. Delete older ZIPs **for that prefix in that folder only** so
   only its latest 10 versions remain. Other files, and other
   pairs' folders, are untouched.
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
  cover at least 2.5 hours, longer when changes are less frequent.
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
is logged. Old-version cleanup (keep latest 10 per file) runs only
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
console program: the console window shows the log output and the
selection dialogs pop up from it.

## License

Dual-licensed under MIT or Apache-2.0, at your option. See
`LICENSE-MIT` and `LICENSE-APACHE`.
