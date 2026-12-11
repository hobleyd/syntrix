//! Locations of Syntrix's config, history and logs.

use std::path::PathBuf;

pub const APP_ID: &str = "au.com.sharpblue.syntrix";

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// e.g. `~/Library/Application Support/au.com.sharpblue.syntrix` on macOS,
/// `~/.config/au.com.sharpblue.syntrix` on Linux, `%APPDATA%\au.com.sharpblue.syntrix` on Windows.
pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| home().join(".config")).join(APP_ID)
}

/// Run history, logs and locks.
pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| home().join(".local/share"))
        .join(APP_ID)
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn history_file() -> PathBuf {
    data_dir().join("history.jsonl")
}

pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

pub fn locks_dir() -> PathBuf {
    data_dir().join("locks")
}

/// The executable the OS scheduler should launch for headless runs.
pub fn scheduled_executable() -> anyhow::Result<PathBuf> {
    // Inside an AppImage, current_exe() points into a temporary mount.
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        return Ok(PathBuf::from(appimage));
    }
    // Inside a snap, current_exe() is under /snap/<name>/<revision>/, which
    // disappears once the snap is refreshed a couple of times. /snap/bin/<name>
    // always launches the current revision.
    if let Some(name) = std::env::var_os("SNAP_NAME") {
        let launcher = PathBuf::from("/snap/bin").join(name);
        if launcher.exists() {
            return Ok(launcher);
        }
    }
    Ok(std::env::current_exe()?)
}
