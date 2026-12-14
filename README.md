# Syntrix

[![Release](https://github.com/hobleyd/syntrix/actions/workflows/release.yml/badge.svg)](https://github.com/hobleyd/syntrix/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/hobleyd/syntrix)](https://github.com/hobleyd/syntrix/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A friendly desktop front end for the [Unison](https://github.com/bcpierce00/unison) file synchroniser, with daily scheduled syncs.
Built with Rust and [Tauri 2](https://tauri.app). Runs on macOS, Windows and Linux.

Bundle identifier: `au.com.sharpblue.syntrix`

## Features

- **Syncs**: each sync pairs two folders. They can be local folders, external drives, or a remote root such as `ssh://user@host//home/me/Documents`.
- **Conflict handling** chosen up front: leave conflicts alone, newest copy wins, or one side always wins.
- **Ignore patterns** (`*.tmp`, `Name .DS_Store`, `Path build`, `Regex …`), modification-time preservation, fast change detection, and raw extra Unison arguments.
- **Daily schedule** through the operating system's own scheduler, so syncs run while Syntrix is closed:
  - macOS: a launchd agent per sync in `~/Library/LaunchAgents/au.com.sharpblue.syntrix.<id>.plist`
  - Linux: a systemd user timer `syntrix-<id>.timer` (`Persistent=true`), or crontab when systemd isn't available
  - Windows: a Task Scheduler task under `\Syntrix\` (runs late if the machine was off)
- **Review changes** before anything is copied: Syntrix asks Unison for every pending change (without touching either
  folder) and lists them as rows. Each row has **Keep first**, **Skip** and **Keep second** buttons (named by the copy that wins) and a plain-English
  description of what will happen ("Delete from second folder", "Overwrite the first folder's changes", "Restore the file…").
  Conflicts show both versions' dates and sizes, with a suggestion based on the sync's conflict rule. Filter, search and
  bulk-set choices, then apply: only your choices are carried out (`unison -path … -force …`).
- **Photo metadata**: each change shows both copies' state, date, size and permissions. For photos, Syntrix compares
  the EXIF and XMP tags of both copies (over SSH for remote folders) and lists the fields that differ.
  This runs automatically for every photo in conflict.
- **Date-only conflicts**: when both copies are identical apart from the modification time (and, for photos, the EXIF
  and XMP tags match), Syntrix suggests keeping the **older** date, assuming the newer one was changed by accident.
  Choices you make yourself are never overridden.
- **Added keywords**: when a photo's two copies have the same image and one copy's keywords (XMP `dc:subject` and
  IPTC Keywords) include all of the other's plus more, Syntrix suggests keeping that copy, since tags were added to it.
  The row names the new keywords and any other fields of the overwritten copy that will be replaced or removed.
- **Comma-separated keywords**: when one copy stores its keywords as a single comma-separated keyword
  ("Diane, David, Maya") and the other has them as separate keywords, Syntrix suggests keeping the copy with separate
  keywords. The row names any keyword from the string that the kept copy doesn't have.
- **Keywords changed on both sides**: when a photo's copies have the same image but each has keywords the other lacks
  (say "Diane" on one and "Disey" on the other), the row asks which keywords to keep: the first folder's, the second
  folder's, or both. With **Both**, Syntrix writes the combined keywords into the kept copy (XMP `dc:subject`, and IPTC
  Keywords if the file has them; nothing else in the file changes) and then copies it over the other. JPEG only. If the
  keywords can't be written, that photo is left alone and the run says why.
  A choice applies to every other photo with the same keyword difference: only the keywords that differ count, so
  Disey vs Diane matches whatever else the photos share, either way round. This includes photos compared later. Photos whose keywords you picked on their own row keep that choice.
- **Clear choices**: a change offers Keep first, Skip or Keep second. When the item exists on only one side, the
  buttons say what happens instead: Copy to first / Delete from second (or Copy to second / Delete from first).
  On a first sync (Unison has no record of these folders yet, so it can't tell a new file from one deleted on the
  other side), hiding one of these applies its choice to every other change that exists only on the same side
  (conflicts and changes you set by hand excepted) and hides them all, so one decision covers the lot. After a sync,
  Unison knows which items are new and which were deleted, and its suggestions are left as they are.
- **Hide what's decided**: the eye icon on a change hides it, and every other change decided the same way (same
  suggestion rule, same choice, same kind of change on each side), so the list shrinks to what still needs a look.
  Hidden changes keep their choice and are applied with the rest, but bulk buttons skip them. Changing a row so it
  matches a hidden group hides it too. "Show hidden changes" brings them all back. The list shows 400 changes at a
  time, not counting hidden ones; "Show more" and "Show all" reveal the rest. While anything is hidden, photos still
  waiting for their tag comparison stay out of the list, and each appears once compared unless it matches what you hid.
- **Sync now** runs everything with the conflict rule, showing live progress: phase steps, each item's result
  (done, conflict left alone, failed and why) and warnings, not raw text. The raw Unison output is still one click away.
- **History** of every run (manual, reviewed and scheduled) with the same per-item results and the full log.
- A run lock stops a manual and a scheduled run of the same sync overlapping.

## SSH connection sharing

On macOS and Linux, Syntrix shares one SSH connection per host (OpenSSH multiplexing): Unison's connection and
Syntrix's own photo-metadata fetches all run over it, so only the first one logs in. The connection closes
2 minutes after it was last used. Its control socket lives in `/tmp/syntrix-<uid>/`, a folder only you can open.
Any `-sshargs` you set yourself still apply and take precedence. (Windows' OpenSSH doesn't support this.)

## Requirements

- Unison installed on this machine (`brew install unison`, `apt install unison`, `winget install unison`), and the **same version** on any SSH remote.
- For SSH remotes, key-based login: scheduled runs can't type a password.

## Download

Get the latest version from the [Releases page](https://github.com/hobleyd/syntrix/releases/latest):

| Platform | File |
|---|---|
| macOS (Apple Silicon and Intel) | `syntrix-<version>.dmg` |
| Windows | `syntrix-<version>.exe` |
| Linux (Debian, Ubuntu) | `syntrix_<version>_amd64.deb` |
| Linux (any) | `syntrix_<version>_amd64.AppImage` |
| Linux (snap) | `syntrix_<version>_amd64.snap` |

The snap isn't from the Snap Store and uses classic confinement (Syntrix runs your system's `unison`, works on any
folder you choose and installs systemd timers), so install it with:

```bash
sudo snap install --classic --dangerous syntrix_<version>_amd64.snap
```

The snap and AppImage use the system's WebKitGTK 4.1; if Syntrix doesn't start, install it with `sudo apt install libwebkit2gtk-4.1-0`
(the .deb pulls it in automatically).

The builds aren't code-signed, so macOS Gatekeeper and Windows SmartScreen will warn on first launch.
On macOS, right-click the app and choose **Open** the first time.

## Releasing

Every push to `main` builds and publishes a release named `syntrix-<version>`, tagged `<version>`, with the version
taken from `src-tauri/Cargo.toml`. Bump that version to publish a new release; pushing without a bump rebuilds and
replaces the files on the current one. Pull requests only run the tests.

## Build from source

```bash
git clone https://github.com/hobleyd/syntrix.git
cd syntrix
cargo install tauri-cli --version "^2" --locked   # once
cd src-tauri
cargo tauri dev      # run in development
cargo tauri build    # .app/.dmg on macOS, .msi/.exe on Windows, .deb/.rpm/.AppImage on Linux
```

Each platform's bundle has to be built on that platform; see `.github/workflows/release.yml`.
Linux builds need the WebKitGTK development packages (`libwebkit2gtk-4.1-dev` and friends, as listed in the workflow).

## How scheduled runs work

The scheduler launches the app binary with `--run-profile <id>`. In that mode Syntrix opens no window: it runs
`unison <root1> <root2> -batch -auto -ui text …`, writes the log and appends to the history, then exits
with Unison's exit code (0 ok, 1 conflicts skipped, 2 some failures, 3 fatal).

Every time the app starts it reconciles the OS scheduler entries with the saved syncs, so moving the app updates them.

## Files

| | macOS | Linux | Windows |
|---|---|---|---|
| Settings | `~/Library/Application Support/au.com.sharpblue.syntrix/config.json` | `~/.config/au.com.sharpblue.syntrix/` | `%APPDATA%\au.com.sharpblue.syntrix\` |
| History, logs | `~/Library/Application Support/au.com.sharpblue.syntrix/` | `~/.local/share/au.com.sharpblue.syntrix/` | `%LOCALAPPDATA%\au.com.sharpblue.syntrix\` |

The last 60 logs are kept per sync.

## macOS privacy note

Scheduled syncs of protected locations (Documents, Desktop, iCloud Drive, external volumes) may need
**Full Disk Access** for Syntrix in System Settings › Privacy & Security.

## Layout

```
ui/                 HTML/CSS/JS front end (no build step)
src-tauri/src/
  main.rs           entry point; headless --run-profile mode
  lib.rs            Tauri commands
  parse.rs          Unison output -> structured changes and events
  config.rs         syncs and settings
  unison.rs         finding Unison, building its arguments
  runner.rs         sync / preview / apply runs, logs, history
  scheduler.rs      launchd / systemd / cron / Task Scheduler
  lock.rs           cross-process run locks
```

## Licence

[MIT](LICENSE) © Sharp Blue
