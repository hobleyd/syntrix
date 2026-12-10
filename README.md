# Syntrix

[![Build](https://github.com/hobleyd/syntrix/actions/workflows/build.yml/badge.svg)](https://github.com/hobleyd/syntrix/actions/workflows/build.yml)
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
- **Sync now** with live output and a Stop button. **History** of every run with its status and full log.
- A run lock stops a manual and a scheduled run of the same sync overlapping.

## Requirements

- Unison installed on this machine (`brew install unison`, `apt install unison`, `winget install unison`), and the **same version** on any SSH remote.
- For SSH remotes, key-based login: scheduled runs can't type a password.

## Download

Every push to `main` is built for macOS, Windows and Linux by GitHub Actions. Download the installers from the
**Artifacts** section of the latest successful [Build run](https://github.com/hobleyd/syntrix/actions/workflows/build.yml).

The builds aren't code-signed, so macOS Gatekeeper and Windows SmartScreen will warn on first launch.
On macOS, right-click the app and choose **Open** the first time.

## Build from source

```bash
git clone https://github.com/hobleyd/syntrix.git
cd syntrix
cargo install tauri-cli --version "^2" --locked   # once
cd src-tauri
cargo tauri dev      # run in development
cargo tauri build    # .app/.dmg on macOS, .msi/.exe on Windows, .deb/.rpm/.AppImage on Linux
```

Each platform's bundle has to be built on that platform; see `.github/workflows/build.yml`.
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
  config.rs         syncs and settings
  unison.rs         finding Unison, building its arguments
  runner.rs         running a sync, logs, history
  scheduler.rs      launchd / systemd / cron / Task Scheduler
  lock.rs           cross-process run locks
```

## Licence

[MIT](LICENSE) © Sharp Blue
