//! Cross-process "this profile is syncing" locks, shared by the GUI and
//! headless scheduled runs so the two never sync the same profile at once.

use anyhow::{bail, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use crate::paths;
use crate::unison::quiet_command;

pub struct RunLock {
    path: PathBuf,
}

fn lock_path(profile_id: &str) -> PathBuf {
    paths::locks_dir().join(format!("{profile_id}.lock"))
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        quiet_command("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        quiet_command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
            .unwrap_or(false)
    }
}

/// True if a live process holds the lock. Stale locks are removed.
fn held(path: &PathBuf) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    match text.trim().parse::<u32>() {
        Ok(pid) if pid == std::process::id() || pid_alive(pid) => true,
        _ => {
            let _ = fs::remove_file(path);
            false
        }
    }
}

impl RunLock {
    pub fn acquire(profile_id: &str) -> Result<RunLock> {
        fs::create_dir_all(paths::locks_dir())?;
        let path = lock_path(profile_id);
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    write!(f, "{}", std::process::id())?;
                    return Ok(RunLock { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if held(&path) {
                        bail!("This sync is already running.");
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("Could not take the run lock for this sync.")
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Profile ids currently being synced by any Syntrix process.
pub fn running_ids() -> Vec<String> {
    let Ok(entries) = fs::read_dir(paths::locks_dir()) else {
        return vec![];
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "lock"))
        .filter(held)
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect()
}
