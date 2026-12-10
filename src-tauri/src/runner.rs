//! Running one sync and recording the result.

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;

use crate::config::{AppConfig, Profile};
use crate::paths;
use crate::unison::{self, quiet_command};

/// Logs kept per profile.
const LOGS_TO_KEEP: usize = 60;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Scheduled,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Exit 0: everything synced.
    Success,
    /// Exit 1: completed, but some items (usually conflicts) were skipped.
    Skipped,
    /// Exit 2: completed with non-fatal failures.
    Partial,
    /// Exit 3 or could not start.
    Failed,
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RunRecord {
    pub profile_id: String,
    pub profile_name: String,
    pub trigger: Trigger,
    pub started: DateTime<Local>,
    pub finished: DateTime<Local>,
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub summary: String,
    pub log_path: Option<String>,
}

/// Lets another thread cancel a run in progress.
#[derive(Default)]
pub struct RunHandle {
    pub pid: AtomicU32,
    pub cancelled: AtomicBool,
}

impl RunHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let pid = self.pid.load(Ordering::SeqCst);
        if pid == 0 {
            return;
        }
        #[cfg(unix)]
        let _ = quiet_command("kill").args(["-TERM", &pid.to_string()]).status();
        #[cfg(windows)]
        let _ = quiet_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }
}

/// Splits a byte stream on `\n` and `\r` (Unison redraws progress with `\r`).
fn pump(mut reader: impl Read, tx: mpsc::Sender<String>) {
    let mut buf = [0u8; 8192];
    let mut line = Vec::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !line.is_empty() {
                            let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
                            line.clear();
                        }
                    } else {
                        line.push(b);
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
    }
}

fn is_progress_line(line: &str) -> bool {
    line.contains(" ETA") && line.contains('%')
}

fn is_summary_line(line: &str) -> bool {
    let l = line.trim_start();
    l.starts_with("Synchronization complete")
        || l.starts_with("Synchronization incomplete")
        || l.starts_with("Nothing to do")
        || l.starts_with("Fatal error")
}

/// "Synchronization complete at 09:20:05  (3 items …)" -> "Synchronization complete (3 items …)"
fn tidy_summary(line: &str) -> String {
    let line = line.trim();
    if let (Some(at), Some(paren)) = (line.find(" at "), line.find('(')) {
        if at < paren {
            return format!("{} {}", &line[..at], &line[paren..]);
        }
    }
    line.to_string()
}

fn open_log(profile: &Profile, started: &DateTime<Local>) -> Option<(PathBuf, File)> {
    let dir = paths::logs_dir().join(&profile.id);
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}.log", started.format("%Y%m%d-%H%M%S")));
    let file = File::create(&path).ok()?;
    prune_logs(&dir);
    Some((path, file))
}

fn prune_logs(dir: &PathBuf) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    logs.sort();
    if logs.len() > LOGS_TO_KEEP {
        for old in &logs[..logs.len() - LOGS_TO_KEEP] {
            let _ = fs::remove_file(old);
        }
    }
}

/// Runs Unison for `profile`, calling `on_line` with each line of output.
pub fn run(
    cfg: &AppConfig,
    profile: &Profile,
    trigger: Trigger,
    handle: &RunHandle,
    mut on_line: impl FnMut(&str),
) -> RunRecord {
    let started = Local::now();
    let log = open_log(profile, &started);
    let log_path = log.as_ref().map(|(p, _)| p.to_string_lossy().into_owned());
    let mut log_file = log.map(|(_, f)| f);

    let mut emit = |line: &str, on_line: &mut dyn FnMut(&str)| {
        if let Some(f) = log_file.as_mut() {
            let _ = writeln!(f, "{line}");
        }
        on_line(line);
    };

    let finish = |status: RunStatus, exit_code: Option<i32>, summary: String| RunRecord {
        profile_id: profile.id.clone(),
        profile_name: profile.name.clone(),
        trigger,
        started,
        finished: Local::now(),
        status,
        exit_code,
        summary,
        log_path: log_path.clone(),
    };

    let Some(binary) = unison::resolve(cfg) else {
        let msg = "Unison was not found. Install it, or set its location in Preferences.";
        emit(msg, &mut on_line);
        return finish(RunStatus::Failed, None, msg.into());
    };
    let args = match unison::build_args(profile) {
        Ok(a) => a,
        Err(e) => {
            let msg = format!("Invalid settings: {e}");
            emit(&msg, &mut on_line);
            return finish(RunStatus::Failed, None, msg);
        }
    };

    emit(
        &format!(
            "▶ {} sync \"{}\" started {}",
            match trigger {
                Trigger::Manual => "Manual",
                Trigger::Scheduled => "Scheduled",
            },
            profile.name,
            started.format("%Y-%m-%d %H:%M:%S")
        ),
        &mut on_line,
    );
    emit(
        &format!("$ {} {}", binary.display(), shell_words::join(&args)),
        &mut on_line,
    );

    let mut child = match quiet_command(&binary)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Could not start Unison: {e}");
            emit(&msg, &mut on_line);
            return finish(RunStatus::Failed, None, msg);
        }
    };
    handle.pid.store(child.id(), Ordering::SeqCst);

    let (tx, rx) = mpsc::channel();
    let readers = [
        child.stdout.take().map(|s| {
            let tx = tx.clone();
            thread::spawn(move || pump(s, tx))
        }),
        child.stderr.take().map(|s| {
            let tx = tx.clone();
            thread::spawn(move || pump(s, tx))
        }),
    ];
    drop(tx);

    let mut summary: Option<String> = None;
    let mut last_line = String::new();
    for line in rx {
        if is_progress_line(&line) || line.trim().is_empty() {
            continue;
        }
        if is_summary_line(&line) {
            summary = Some(tidy_summary(&line));
        }
        if !line.trim().is_empty() {
            last_line = line.trim().to_string();
        }
        emit(&line, &mut on_line);
    }
    for r in readers.into_iter().flatten() {
        let _ = r.join();
    }

    let status = child.wait();
    handle.pid.store(0, Ordering::SeqCst);
    let code = status.as_ref().ok().and_then(|s| s.code());

    let run_status = if handle.cancelled.load(Ordering::SeqCst) {
        RunStatus::Cancelled
    } else {
        match code {
            Some(0) => RunStatus::Success,
            Some(1) => RunStatus::Skipped,
            Some(2) => RunStatus::Partial,
            _ => RunStatus::Failed,
        }
    };
    let summary = match run_status {
        RunStatus::Cancelled => "Cancelled".to_string(),
        _ => summary.unwrap_or(last_line),
    };
    emit(
        &format!("■ Finished: {summary} (exit code {})", code.map_or("none".into(), |c| c.to_string())),
        &mut on_line,
    );
    finish(run_status, code, summary)
}

pub fn append_history(record: &RunRecord) -> anyhow::Result<()> {
    fs::create_dir_all(paths::data_dir())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::history_file())?;
    // One write per record keeps concurrent appends from interleaving.
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// Most recent first.
pub fn load_history(profile_id: Option<&str>, limit: usize) -> Vec<RunRecord> {
    let Ok(f) = File::open(paths::history_file()) else {
        return vec![];
    };
    let mut records: Vec<RunRecord> = BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<RunRecord>(&l).ok())
        .filter(|r| profile_id.is_none_or(|id| r.profile_id == id))
        .collect();
    records.reverse();
    records.truncate(limit);
    records
}
