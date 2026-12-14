//! Turns Unison's text output into structured changes and events for the UI.
//!
//! The lines we understand (Unison 2.5x text UI):
//!
//! ```text
//! new file <-?-> new file   docs/a.txt          change line: status, arrow, status, path
//! a            : changed file  modified on 2026-12-11 at 10:14:17  size 6  rw-r--r--   detail line
//! [BGN] Copying docs/a.txt from /x to /y         propagation started
//! [END] Copying docs/a.txt                       propagation finished
//! [CONFLICT] Skipping docs/a.txt                 conflict, reason on the next line
//! Failed [docs/a.txt]: reason                    per-item failure
//!   skipped: docs/a.txt (reason)                 end-of-run summary
//!   failed: docs/a.txt (reason)
//! ```

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Skip,
    ToSecond,
    ToFirst,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    #[default]
    Pending,
    Running,
    Done,
    /// Left alone because both sides changed.
    Conflict,
    Skipped,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Side {
    /// Short status from the change line: "new file", "changed", "deleted", "props", or "".
    pub status: String,
    /// Longer description from the detail line, e.g. "changed file".
    pub detail: String,
    /// "2026-12-11 10:14:17"
    pub modified: Option<String>,
    pub size: Option<u64>,
    /// Unix permissions as Unison prints them, e.g. "rw-r--r--".
    pub perms: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Change {
    pub path: String,
    pub first: Side,
    pub second: Side,
    pub conflict: bool,
    /// What Unison planned (sync) or what Syntrix suggests (preview).
    pub direction: Direction,
    pub outcome: Outcome,
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warning,
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Message {
    pub level: Level,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Scanning,
    Reconciling,
    Propagating,
    Saving,
}

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Phase { phase: Phase },
    Change { change: Box<Change> },
    Update { path: String, outcome: Outcome, reason: Option<String> },
    Message { message: Message },
}

enum Pending {
    None,
    /// Next lines are detail lines for this change (first, then second root).
    Details(usize, u8),
    /// Next line is the reason for this conflict / failure.
    Reason(usize),
    /// Next line continues this error message.
    ErrorText(usize),
    /// Next line continues this item's failure reason.
    FailText(usize),
}

pub struct Parser {
    preview: bool,
    pub changes: Vec<Change>,
    pub messages: Vec<Message>,
    /// Unison had no archive for these roots: it has never synced them, so it
    /// can't tell a file new on one side from one deleted on the other.
    pub first_sync: bool,
    index: HashMap<String, usize>,
    pending: Pending,
}

fn parse_change_line(line: &str) -> Option<(String, String, String, String)> {
    let b = line.as_bytes();
    if b.len() < 26 || b[8] != b' ' || b[14] != b' ' || b[23] != b' ' || !line.is_char_boundary(24) {
        return None;
    }
    let left = &line[0..8];
    let arrow = &line[9..14];
    let right = &line[15..23];
    let path = line[24..].trim();
    let is_status = |s: &str| s.chars().all(|c| c.is_ascii_lowercase() || c == ' ');
    let is_arrow = arrow.chars().all(|c| "<>-=?M".contains(c))
        && (arrow.starts_with('<') || arrow.ends_with('>'));
    if !is_arrow || !is_status(left) || !is_status(right) || path.is_empty() {
        return None;
    }
    Some((left.trim().into(), arrow.into(), right.trim().into(), path.into()))
}

/// Zero-pads Unison's date and time ("2023-09-29", "8:34:40" -> "2023-09-29 08:34:40")
/// so stamps sort and parse reliably.
fn normalise_stamp(date: &str, time: &str) -> String {
    let pad = |s: &str, sep: char| {
        s.split(sep)
            .map(|p| if p.len() == 1 { format!("0{p}") } else { p.to_string() })
            .collect::<Vec<_>>()
            .join(&sep.to_string())
    };
    format!("{} {}", pad(date, '-'), pad(time, ':'))
}

/// "a   : changed file   modified on 2026-12-11 at 10:14:17  size 6   rw-r--r--"
fn parse_detail_line(line: &str) -> Option<Side> {
    let colon = line.find(" : ")?;
    if colon > 60 || line.starts_with(' ') {
        return None;
    }
    let text = line[colon + 3..].trim();
    let (status, rest) = match text.find("modified on ") {
        Some(i) => (text[..i].trim(), Some(&text[i + 12..])),
        None => (text, None),
    };
    let mut side = Side { detail: status.to_string(), ..Default::default() };
    if let Some(rest) = rest {
        let mut words = rest.split_whitespace();
        if let (Some(date), Some("at"), Some(time)) = (words.next(), words.next(), words.next()) {
            side.modified = Some(normalise_stamp(date, time));
        }
        let mut words = rest.split_whitespace().skip_while(|w| *w != "size");
        words.next();
        side.size = words.next().and_then(|n| n.parse().ok());
        // Permissions follow the size, e.g. "rw-r--r--" (Unison omits them on some systems).
        side.perms = words
            .next()
            .filter(|w| w.len() >= 9 && w.chars().all(|c| "rwxstST-".contains(c)))
            .map(String::from);
    }
    Some(side)
}

/// Text after a `[TAG] ` marker, wherever it sits on the line (progress text can precede it).
fn after_marker<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    line.find(tag).map(|i| line[i + tag.len()..].trim_end())
}

/// "path (reason)" -> (path, Some(reason))
fn split_reason(s: &str) -> (String, Option<String>) {
    let s = s.trim();
    if s.ends_with(')') {
        if let Some(i) = s.rfind(" (") {
            return (s[..i].to_string(), Some(s[i + 2..s.len() - 1].to_string()));
        }
    }
    (s.to_string(), None)
}

impl Parser {
    pub fn new(preview: bool) -> Self {
        Parser {
            preview,
            changes: vec![],
            messages: vec![],
            first_sync: false,
            index: HashMap::new(),
            pending: Pending::None,
        }
    }

    /// Longest known path that `text` starts with, followed by `terminator` (or end of text).
    fn find_path(&self, text: &str, terminator: &str) -> Option<usize> {
        if let Some(&i) = self.index.get(text.trim()) {
            return Some(i);
        }
        self.changes
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                text.starts_with(&c.path) && text[c.path.len()..].starts_with(terminator)
            })
            .max_by_key(|(_, c)| c.path.len())
            .map(|(i, _)| i)
    }

    fn update(&mut self, i: usize, outcome: Outcome, reason: Option<String>, out: &mut Vec<Event>) {
        let c = &mut self.changes[i];
        // Don't let a generic summary line downgrade a more specific result.
        if matches!(c.outcome, Outcome::Conflict | Outcome::Failed) && outcome == Outcome::Skipped {
            if c.reason.is_none() {
                c.reason = reason;
            }
        } else {
            c.outcome = outcome;
            if reason.is_some() {
                c.reason = reason;
            }
        }
        out.push(Event::Update { path: c.path.clone(), outcome: c.outcome, reason: c.reason.clone() });
    }

    fn message(&mut self, level: Level, text: String, out: &mut Vec<Event>) {
        let m = Message { level, text };
        self.messages.push(m.clone());
        out.push(Event::Message { message: m });
    }

    pub fn feed(&mut self, raw: &str) -> Vec<Event> {
        let mut out = vec![];
        let line = raw.trim_end();
        if line.trim().is_empty() {
            return out;
        }

        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::Details(i, n) if n < 2 && parse_change_line(line).is_none() => {
                if let Some(side) = parse_detail_line(line) {
                    let c = &mut self.changes[i];
                    let target = if n == 0 { &mut c.first } else { &mut c.second };
                    // Keep the short status from the change line; take everything else.
                    *target = Side { status: std::mem::take(&mut target.status), ..side };
                    if n == 0 {
                        self.pending = Pending::Details(i, 1);
                    } else {
                        out.push(Event::Change { change: Box::new(self.changes[i].clone()) });
                    }
                    return out;
                }
            }
            Pending::Reason(i) if line.starts_with(' ') && !line.contains('[') => {
                let reason = line.trim().to_string();
                let outcome = self.changes[i].outcome;
                self.update(i, outcome, Some(reason), &mut out);
                return out;
            }
            Pending::FailText(i)
                if !line.trim_start().starts_with('[')
                    && !line.starts_with("Unison ")
                    && !line.starts_with("Synchronization")
                    && parse_change_line(line).is_none() =>
            {
                let c = &mut self.changes[i];
                let reason = match c.reason.take() {
                    Some(r) if !r.is_empty() => format!("{r}: {}", line.trim()),
                    _ => line.trim().to_string(),
                };
                self.update(i, Outcome::Failed, Some(reason), &mut out);
                return out;
            }
            Pending::ErrorText(i) if !line.contains('[') && !line.starts_with("Unison ") => {
                self.messages[i].text.push(' ');
                self.messages[i].text.push_str(line.trim());
                self.pending = Pending::ErrorText(i);
                return out;
            }
            _ => {}
        }

        if let Some((left, arrow, right, path)) = parse_change_line(line) {
            let mut change = Change {
                path: path.clone(),
                first: Side { status: left.clone(), ..Default::default() },
                second: Side { status: right.clone(), ..Default::default() },
                ..Default::default()
            };
            if arrow.contains('?') || arrow.contains('M') {
                match (left.is_empty(), right.is_empty()) {
                    (false, true) => change.direction = Direction::ToSecond,
                    (true, false) => change.direction = Direction::ToFirst,
                    _ => change.conflict = true,
                }
                if !self.preview && arrow.contains('?') {
                    change.direction = Direction::Skip;
                    change.outcome = Outcome::Conflict;
                }
            } else if arrow.ends_with('>') {
                change.direction = Direction::ToSecond;
            } else {
                change.direction = Direction::ToFirst;
            }
            let i = match self.index.get(&path) {
                Some(&i) => {
                    self.changes[i] = change;
                    i
                }
                None => {
                    self.changes.push(change);
                    self.index.insert(path, self.changes.len() - 1);
                    self.changes.len() - 1
                }
            };
            self.pending = Pending::Details(i, 0);
            out.push(Event::Change { change: Box::new(self.changes[i].clone()) });
            return out;
        }

        let t = line.trim_start();
        if t.starts_with("Looking for changes") {
            out.push(Event::Phase { phase: Phase::Scanning });
        } else if t.starts_with("Reconciling changes") {
            out.push(Event::Phase { phase: Phase::Reconciling });
        } else if t.starts_with("Propagating updates") {
            out.push(Event::Phase { phase: Phase::Propagating });
        } else if t.starts_with("Saving synchronizer state") {
            out.push(Event::Phase { phase: Phase::Saving });
        } else if t.starts_with("Warning: No archive files were found") {
            self.first_sync = true;
            self.message(
                Level::Info,
                "First sync of these folders: Unison is comparing everything, so this run may take longer. \
                 Files that differ on both sides are treated as conflicts."
                    .into(),
                &mut out,
            );
        } else if t.starts_with("Nothing to do") {
            self.message(Level::Info, "Nothing to do: both folders are already in step.".into(), &mut out);
        } else if t.starts_with("Fatal error") || t.starts_with("Error:") || t.starts_with("Error in") {
            let text = t.trim_start_matches("Fatal error:").trim().to_string();
            self.message(Level::Error, text, &mut out);
            self.pending = Pending::ErrorText(self.messages.len() - 1);
        } else if let Some(text) = t.strip_prefix("Warning:") {
            self.message(Level::Warning, text.trim().into(), &mut out);
        } else if self.preview {
            // Preview blocks every write, so per-item results are meaningless; keep conflict reasons only.
            if let Some(rest) = t.strip_prefix("skipped: ") {
                let (path, reason) = split_reason(rest);
                if let Some(&i) = self.index.get(&path) {
                    if self.changes[i].conflict {
                        self.changes[i].reason = reason;
                        out.push(Event::Change { change: Box::new(self.changes[i].clone()) });
                    }
                }
            }
        } else if let Some(rest) = after_marker(line, "[BGN] ") {
            if let Some(i) = Self::strip_action(rest).and_then(|p| self.find_path(p, " from ")) {
                self.update(i, Outcome::Running, None, &mut out);
            }
        } else if let Some(rest) = after_marker(line, "[END] ") {
            if let Some(i) = Self::strip_action(rest).and_then(|p| self.find_path(p, "")) {
                self.update(i, Outcome::Done, None, &mut out);
            }
        } else if let Some(rest) = after_marker(line, "[CONFLICT] Skipping ") {
            if let Some(i) = self.find_path(rest, "") {
                self.update(i, Outcome::Conflict, None, &mut out);
                self.pending = Pending::Reason(i);
            }
        } else if let Some(rest) = after_marker(line, "Failed [") {
            if let Some(i) = self.find_path(rest, "]") {
                let reason = rest[self.changes[i].path.len()..]
                    .trim_start_matches(']')
                    .trim_start_matches(':')
                    .trim()
                    .trim_end_matches(':')
                    .to_string();
                self.update(i, Outcome::Failed, Some(reason), &mut out);
                self.pending = Pending::FailText(i);
            }
        } else if let Some(rest) = t.strip_prefix("skipped: ") {
            let (path, reason) = split_reason(rest);
            if let Some(&i) = self.index.get(&path) {
                let outcome =
                    if self.changes[i].conflict { Outcome::Conflict } else { Outcome::Skipped };
                self.update(i, outcome, reason, &mut out);
            }
        } else if let Some(rest) = t.strip_prefix("failed: ") {
            let (path, reason) = split_reason(rest);
            if let Some(&i) = self.index.get(&path) {
                self.update(i, Outcome::Failed, reason, &mut out);
            }
        }
        out
    }

    fn strip_action(rest: &str) -> Option<&str> {
        const ACTIONS: &[&str] = &[
            "Copying properties for ",
            "Updating properties of ",
            "Updating file ",
            "Copying ",
            "Deleting ",
            "Moving ",
            "Merging ",
        ];
        ACTIONS.iter().find_map(|a| rest.strip_prefix(a))
    }

    /// Settles items left pending or running when Unison stops.
    pub fn finish(&mut self, completed: bool) -> Vec<Event> {
        let mut out = vec![];
        for i in 0..self.changes.len() {
            match self.changes[i].outcome {
                Outcome::Running => {
                    self.update(i, Outcome::Failed, Some("Interrupted".into()), &mut out)
                }
                Outcome::Pending if !self.preview => {
                    let reason = if completed { "Not changed" } else { "Not synced: the run stopped" };
                    self.update(i, Outcome::Skipped, Some(reason.into()), &mut out)
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREVIEW: &str = "Reconciling changes
new file <-?-> new file   bothnew.txt
a            : new file           modified on 2026-12-11 at 10:14:17  size 6         rw-r--r--
b            : new file           modified on 2026-12-11 at 10:14:18  size 7         rw-r--r--
         <=?=> deleted    delb.txt
a            : unchanged file     modified on 2026-12-11 at 10:14:15  size 2         rw-r--r--
b            : deleted
props    <-?-> props      old photo.jpg
a            : changed props      modified on 2023-09-29 at  8:34:40  size 230605    rw-rw-r--
b            : changed props      modified on 2013-04-21 at 21:13:17  size 230605    rw-rw-r--
new file <=?=>            my file é.txt
a            : new file           modified on 2026-12-11 at 10:14:17  size 4         rw-r--r--
b            : absent
  skipped: bothnew.txt (contents changed on both sides)
  skipped: delb.txt (would update a file with noupdate or noupdatepartial set)
";

    #[test]
    fn preview_changes() {
        let mut p = Parser::new(true);
        for l in PREVIEW.lines() {
            p.feed(l);
        }
        assert_eq!(p.changes.len(), 4);
        let props = p.changes.iter().find(|c| c.path == "old photo.jpg").unwrap();
        assert_eq!(props.first.modified.as_deref(), Some("2023-09-29 08:34:40"));
        assert_eq!(props.second.modified.as_deref(), Some("2013-04-21 21:13:17"));
        assert_eq!(props.first.perms.as_deref(), Some("rw-rw-r--"));
        let c = &p.changes[0];
        assert!(c.conflict);
        assert_eq!(c.reason.as_deref(), Some("contents changed on both sides"));
        assert_eq!(c.second.modified.as_deref(), Some("2026-12-11 10:14:18"));
        assert_eq!(c.second.size, Some(7));
        assert_eq!(c.second.perms.as_deref(), Some("rw-r--r--"));
        assert_eq!(p.changes[1].direction, Direction::ToFirst);
        assert_eq!(p.changes[1].second.status, "deleted");
        assert_eq!(p.changes[1].reason, None);
        assert_eq!(p.changes[1].first.detail, "unchanged file");
        assert_eq!(p.changes[1].second.detail, "deleted");
        assert_eq!(p.changes[1].second.modified, None);
        assert_eq!(p.changes[3].path, "my file é.txt");
        assert_eq!(p.changes[3].direction, Direction::ToSecond);
    }

    #[test]
    fn sync_outcomes() {
        let out = "Reconciling changes
new file <-?-> new file   both.txt
a            : new file           modified on 2026-12-11 at 10:14:17  size 6         rw-r--r--
b            : new file           modified on 2026-12-11 at 10:14:17  size 6         rw-r--r--
new file ---->            a b from c.txt
         <---- deleted    gone.txt
new file ---->            locked/n.txt
Propagating updates
[CONFLICT] Skipping both.txt
  contents changed on both sides
Starting...   66%  0/1  ETA      [BGN] Copying a b from c.txt from /x/a to /x/b
Starting...   66%  0/1  ETA      [END] Copying a b from c.txt
[BGN] Deleting gone.txt from /x/a
[END] Deleting gone.txt
[BGN] Copying locked/n.txt from /x/a to /x/b
Failed [locked/n.txt]: Error in copying locally:
Permission denied [open(/x/b/locked/tmp)]
Synchronization incomplete at 10:15:11  (2 items transferred, 1 skipped, 1 failed)
  skipped: both.txt (contents changed on both sides)
  failed: locked/n.txt
";
        let mut p = Parser::new(false);
        for l in out.lines() {
            p.feed(l);
        }
        p.finish(true);
        let get = |path: &str| p.changes.iter().find(|c| c.path == path).unwrap().clone();
        assert_eq!(get("both.txt").outcome, Outcome::Conflict);
        assert_eq!(get("both.txt").reason.as_deref(), Some("contents changed on both sides"));
        assert_eq!(get("a b from c.txt").outcome, Outcome::Done);
        assert_eq!(get("gone.txt").outcome, Outcome::Done);
        assert_eq!(get("gone.txt").direction, Direction::ToFirst);
        let failed = get("locked/n.txt");
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(failed.reason.as_deref(), Some("Error in copying locally: Permission denied [open(/x/b/locked/tmp)]"));
    }

    #[test]
    fn messages() {
        let mut p = Parser::new(false);
        p.feed("Warning: No archive files were found for these roots, whose canonical names are:");
        p.feed("Fatal error: Server: Filesystem problem:");
        p.feed("cannot open /nope");
        assert!(p.first_sync);
        assert_eq!(p.messages[0].level, Level::Info);
        assert_eq!(p.messages[1].level, Level::Error);
        assert_eq!(p.messages[1].text, "Server: Filesystem problem: cannot open /nope");
    }
}
