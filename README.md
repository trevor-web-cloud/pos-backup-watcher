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
