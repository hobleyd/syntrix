//! Running Unison (sync, preview, or applying reviewed choices) and recording the result.

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::config::{AppConfig, Profile};
use crate::parse::{Change, Direction, Event, Level, Message, Outcome, Parser};
use crate::paths;
use crate::unison::{self, quiet_command};

/// Logs kept per profile.
const LOGS_TO_KEEP: usize = 60;
/// Changes stored per history record (the log file always has everything).
const CHANGES_TO_STORE: usize = 1000;
/// `-path` arguments per Unison invocation when applying choices.
const PATHS_PER_RUN: usize = 200;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// "Sync now": everything, using the profile's conflict rule.
    Manual,
    Scheduled,
    /// Choices made in "Review changes".
    Reviewed,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Everything synced.
    Success,
    /// Completed, but some items (usually conflicts) were left alone.
    Skipped,
    /// Completed with some failures.
    Partial,
    /// Fatal error or could not start.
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
    #[serde(default)]
    pub changes: Vec<Change>,
    /// Total before truncation to `CHANGES_TO_STORE`.
    #[serde(default)]
    pub changes_total: usize,
    #[serde(default)]
    pub messages: Vec<Message>,
    /// Unison had never synced these folders before this run (no archive).
    #[serde(default)]
    pub first_sync: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Choice {
    pub path: String,
    pub direction: Direction,
    /// For photos: the keywords to give the kept copy before it is copied over.
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
}

pub enum Mode {
    /// Full non-interactive sync using the profile's conflict rule.
    Sync,
    /// List what would change without touching either folder.
    Preview,
    /// Propagate exactly these paths in these directions.
    Apply(Vec<Choice>),
}

/// How long a cancelled run gets to exit after SIGTERM before it is killed outright.
#[cfg(unix)]
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Lets another thread cancel a run in progress.
#[derive(Default)]
pub struct RunHandle {
    pub pid: AtomicU32,
    pub cancelled: AtomicBool,
}

impl RunHandle {
    /// Stops Unison and everything it started. With an `ssh://` root Unison has
    /// an `ssh` child sharing our output pipes; killing only Unison orphans it,
    /// the pipes never close, and the run never finishes. So on Unix Unison
    /// runs in its own process group and the whole group is signalled.
    pub fn cancel(self: &Arc<Self>) {
        self.cancelled.store(true, Ordering::SeqCst);
        let pid = self.pid.load(Ordering::SeqCst);
        if pid == 0 {
            return;
        }
        #[cfg(unix)]
        {
            signal_group(pid, "-TERM");
            let handle = Arc::clone(self);
            thread::spawn(move || {
                thread::sleep(CANCEL_GRACE);
                // `pid` is cleared once that Unison run has fully finished.
                if handle.pid.load(Ordering::SeqCst) == pid {
                    signal_group(pid, "-KILL");
                }
            });
        }
        #[cfg(windows)]
        let _ = quiet_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: &str) {
    let _ = quiet_command("kill")
        .args([signal, "--", &format!("-{pgid}")])
        .stderr(Stdio::null())
        .status();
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

/// Progress-bar redraws, unless a `[BGN]`/`[END]` marker shares the line.
fn is_noise(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || (t.contains(" ETA") && t.contains('%') && !t.contains("] ")) || t == "Starting..."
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

/// The Unison argument lists this mode needs, run in order.
fn invocations(profile: &Profile, mode: &Mode) -> anyhow::Result<Vec<Vec<String>>> {
    match mode {
        Mode::Sync => Ok(vec![unison::build_args(profile, true)?]),
        Mode::Preview => {
            let mut args = unison::build_args(profile, false)?;
            for root in [profile.root1.trim(), profile.root2.trim()] {
                for flag in ["-noupdate", "-nodeletion", "-nocreation"] {
                    args.extend([flag.to_string(), root.to_string()]);
                }
            }
            Ok(vec![args])
        }
        Mode::Apply(choices) => {
            let base = unison::build_args(profile, false)?;
            let mut runs = vec![];
            for (direction, from_root) in [
                (Direction::ToSecond, profile.root1.trim()),
                (Direction::ToFirst, profile.root2.trim()),
            ] {
                let paths: Vec<&str> = choices
                    .iter()
                    .filter(|c| c.direction == direction)
                    .map(|c| c.path.as_str())
                    .collect();
                for chunk in paths.chunks(PATHS_PER_RUN) {
                    let mut args = base.clone();
                    args.extend(["-force".to_string(), from_root.to_string()]);
                    for p in chunk {
                        args.extend(["-path".to_string(), p.to_string()]);
                    }
                    runs.push(args);
                }
            }
            Ok(runs)
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A plain-English one-liner for the history list.
fn summarise(status: RunStatus, preview: bool, changes: &[Change], messages: &[Message]) -> String {
    if status == RunStatus::Cancelled {
        return "Cancelled".into();
    }
    if let Some(err) = messages.iter().find(|m| m.level == Level::Error) {
        return err.text.clone();
    }
    if changes.is_empty() {
        return "Already in step: nothing to do".into();
    }
    if preview {
        let conflicts = changes.iter().filter(|c| c.conflict).count();
        let mut s = plural(changes.len(), "change", "changes");
        if conflicts > 0 {
            s.push_str(&format!(", {}", plural(conflicts, "conflict", "conflicts")));
        }
        return s;
    }
    let count = |o: Outcome| changes.iter().filter(|c| c.outcome == o).count();
    let mut parts = vec![plural(count(Outcome::Done), "item synced", "items synced")];
    for (o, one, many) in [
        (Outcome::Conflict, "conflict left alone", "conflicts left alone"),
        (Outcome::Failed, "failed", "failed"),
    ] {
        if count(o) > 0 {
            parts.push(plural(count(o), one, many));
        }
    }
    parts.join(", ")
}

/// Runs Unison for `profile`. `on_line` gets raw output; `on_event` gets parsed events.
pub fn run(
    cfg: &AppConfig,
    profile: &Profile,
    trigger: Trigger,
    mode: &Mode,
    handle: &RunHandle,
    mut on_line: impl FnMut(&str),
    mut on_event: impl FnMut(&Event),
) -> RunRecord {
    let preview = matches!(mode, Mode::Preview);
    let started = Local::now();
    let log = if preview { None } else { open_log(profile, &started) };
    let log_path = log.as_ref().map(|(p, _)| p.to_string_lossy().into_owned());
    let mut log_file = log.map(|(_, f)| f);
    let mut parser = Parser::new(preview);

    let mut raw = |line: &str, on_line: &mut dyn FnMut(&str)| {
        if let Some(f) = log_file.as_mut() {
            let _ = writeln!(f, "{line}");
        }
        on_line(line);
    };

    let mut exit_code: Option<i32> = None;
    let mut fatal: Option<String> = None;

    raw(
        &format!(
            "▶ {} \"{}\" started {}",
            match (preview, trigger) {
                (true, _) => "Preview of",
                (_, Trigger::Manual) => "Manual sync",
                (_, Trigger::Scheduled) => "Scheduled sync",
                (_, Trigger::Reviewed) => "Reviewed sync",
            },
            profile.name,
            started.format("%Y-%m-%d %H:%M:%S")
        ),
        &mut on_line,
    );

    // Merged keywords are written into the kept copy first. If that fails, the
    // path is left out: copying the unmerged version would lose keywords.
    let merged_mode;
    let mode = match mode {
        Mode::Apply(choices) if choices.iter().any(|c| c.keywords.is_some()) => {
            let mut kept = vec![];
            for c in choices {
                let Some(keywords) = &c.keywords else {
                    kept.push(c.clone());
                    continue;
                };
                let (root, side) = match c.direction {
                    Direction::ToSecond => (profile.root1.as_str(), "first"),
                    Direction::ToFirst => (profile.root2.as_str(), "second"),
                    Direction::Skip => continue,
                };
                let message = match crate::metadata::set_copy_keywords(profile, root.trim(), &c.path, keywords) {
                    Ok(()) => {
                        kept.push(c.clone());
                        Message {
                            level: Level::Info,
                            text: format!(
                                "Set the keywords of {} in the {side} folder to {}.",
                                c.path,
                                keywords.join(", ")
                            ),
                        }
                    }
                    Err(e) => Message {
                        level: Level::Warning,
                        text: format!("Left {} alone: couldn't merge its keywords ({e:#}).", c.path),
                    },
                };
                raw(&message.text, &mut on_line);
                on_event(&Event::Message { message: message.clone() });
                parser.messages.push(message);
            }
            merged_mode = Mode::Apply(kept);
            &merged_mode
        }
        _ => mode,
    };

    let runs = match (unison::resolve(cfg), invocations(profile, mode)) {
        (None, _) => {
            fatal = Some("Unison was not found. Install it, or set its location in Preferences.".into());
            vec![]
        }
        (_, Err(e)) => {
            fatal = Some(format!("Invalid settings: {e}"));
            vec![]
        }
        (Some(binary), Ok(runs)) => runs.into_iter().map(|a| (binary.clone(), a)).collect(),
    };


    for (binary, args) in runs {
        if handle.is_cancelled() {
            break;
        }
        raw(&format!("$ {} {}", binary.display(), shell_words::join(&args)), &mut on_line);
        let mut cmd = quiet_command(&binary);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group (id = Unison's pid) so cancel also reaches its ssh child.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd.spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                fatal = Some(format!("Could not start Unison: {e}"));
                break;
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

        for line in rx {
            for ev in parser.feed(&line) {
                on_event(&ev);
            }
            if !is_noise(&line) {
                raw(&line, &mut on_line);
            }
        }
        for r in readers.into_iter().flatten() {
            let _ = r.join();
        }
        let code = child.wait().ok().and_then(|s| s.code());
        handle.pid.store(0, Ordering::SeqCst);
        exit_code = Some(exit_code.unwrap_or(0).max(code.unwrap_or(3)));
        if code.unwrap_or(3) >= 3 {
            break;
        }
    }

    let cancelled = handle.is_cancelled();
    if let Some(text) = fatal {
        raw(&text, &mut on_line);
        let ev = Event::Message { message: Message { level: Level::Error, text: text.clone() } };
        parser.messages.push(Message { level: Level::Error, text });
        on_event(&ev);
    }
    let completed = !cancelled && exit_code.is_some_and(|c| c < 3);
    for ev in parser.finish(completed) {
        on_event(&ev);
    }

    let status = if cancelled {
        RunStatus::Cancelled
    } else if preview {
        if completed { RunStatus::Success } else { RunStatus::Failed }
    } else {
        match exit_code {
            Some(0) => RunStatus::Success,
            Some(1) => RunStatus::Skipped,
            Some(2) => RunStatus::Partial,
            _ => RunStatus::Failed,
        }
    };
    // A failed run with no message from Unison still needs an explanation.
    if status == RunStatus::Failed && !parser.messages.iter().any(|m| m.level == Level::Error) {
        let msg = Message {
            level: Level::Error,
            text: format!(
                "Unison stopped with an error (exit code {}). See the raw output for details.",
                exit_code.map_or("none".into(), |c| c.to_string())
            ),
        };
        on_event(&Event::Message { message: msg.clone() });
        parser.messages.push(msg);
    }

    let summary = summarise(status, preview, &parser.changes, &parser.messages);
    raw(
        &format!("■ Finished: {summary} (exit code {})", exit_code.map_or("none".into(), |c| c.to_string())),
        &mut on_line,
    );

    let changes_total = parser.changes.len();
    let mut changes = parser.changes;
    if !preview {
        changes.truncate(CHANGES_TO_STORE);
    }
    RunRecord {
        profile_id: profile.id.clone(),
        profile_name: profile.name.clone(),
        trigger,
        started,
        finished: Local::now(),
        status,
        exit_code,
        summary,
        log_path,
        changes,
        changes_total,
        messages: parser.messages,
        first_sync: parser.first_sync,
    }
}

/// Fills in each previewed change's suggested direction from the profile's conflict rule.
pub fn suggest(profile: &Profile, changes: &mut [Change]) {
    use crate::config::ConflictPolicy;
    for c in changes.iter_mut().filter(|c| c.conflict) {
        c.direction = match profile.conflict {
            ConflictPolicy::Skip => Direction::Skip,
            ConflictPolicy::Root1 => Direction::ToSecond,
            ConflictPolicy::Root2 => Direction::ToFirst,
            ConflictPolicy::Newer => match (&c.first.modified, &c.second.modified) {
                (Some(a), Some(b)) if a > b => Direction::ToSecond,
                (Some(a), Some(b)) if b > a => Direction::ToFirst,
                (Some(_), None) => Direction::ToSecond,
                (None, Some(_)) => Direction::ToFirst,
                _ => Direction::Skip,
            },
        };
    }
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
