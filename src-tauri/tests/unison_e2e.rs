//! Runs real Unison against temporary folders. Skipped when Unison isn't installed.

use std::fs;
use std::path::Path;
use syntrix_lib::config::{AppConfig, ConflictPolicy, Profile};
use syntrix_lib::parse::{Direction, Outcome};
use syntrix_lib::runner::{self, Choice, Mode, RunHandle, RunStatus, Trigger};

fn write(p: &Path, s: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap();
}
fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_else(|_| "<missing>".into())
}

#[test]
fn preview_then_apply() {
    if syntrix_lib::unison::detect().is_none() {
        eprintln!("unison not installed; skipping");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("syntrix-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let (a, b) = (tmp.join("a"), tmp.join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    // Keep Unison archives and Syntrix logs out of the real home folder.
    std::env::set_var("HOME", tmp.join("home"));
    std::env::set_var("UNISON", tmp.join("unison"));
    fs::create_dir_all(tmp.join("unison")).unwrap();

    let cfg = AppConfig::default();
    let profile = Profile {
        id: "e2e".into(),
        name: "E2E".into(),
        root1: a.to_string_lossy().into(),
        root2: b.to_string_lossy().into(),
        conflict: ConflictPolicy::Skip,
        ..Default::default()
    };
    let run = |mode: &Mode| {
        runner::run(&cfg, &profile, Trigger::Manual, mode, &RunHandle::default(), |_| {}, |_| {})
    };

    write(&a.join("conf.txt"), "base");
    write(&a.join("mod.txt"), "base");
    let first = run(&Mode::Sync);
    assert_eq!(first.status, RunStatus::Success, "{first:?}");

    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&a.join("conf.txt"), "from a");
    write(&b.join("conf.txt"), "from b!");
    write(&b.join("mod.txt"), "b edit");
    write(&a.join("new a.txt"), "new");
    write(&a.join("skip me.txt"), "skip");

    let preview = run(&Mode::Preview);
    assert_eq!(preview.status, RunStatus::Success, "{preview:?}");
    assert_eq!(preview.changes.len(), 4, "{:#?}", preview.changes);
    let find = |p: &str| preview.changes.iter().find(|c| c.path == p).unwrap();
    assert!(find("conf.txt").conflict);
    assert_eq!(find("mod.txt").direction, Direction::ToFirst);
    assert_eq!(find("new a.txt").direction, Direction::ToSecond);
    // Preview must not touch anything.
    assert_eq!(read(&a.join("mod.txt")), "base");
    assert_eq!(read(&b.join("new a.txt")), "<missing>");

    let choices = vec![
        Choice { path: "conf.txt".into(), direction: Direction::ToFirst, keywords: None },
        Choice { path: "mod.txt".into(), direction: Direction::ToFirst, keywords: None },
        Choice { path: "new a.txt".into(), direction: Direction::ToSecond, keywords: None },
    ];
    let applied = run(&Mode::Apply(choices));
    assert_eq!(applied.status, RunStatus::Success, "{applied:#?}");
    assert!(applied.changes.iter().all(|c| c.outcome == Outcome::Done), "{:#?}", applied.changes);
    assert_eq!(read(&a.join("conf.txt")), "from b!");
    assert_eq!(read(&a.join("mod.txt")), "b edit");
    assert_eq!(read(&b.join("new a.txt")), "new");
    assert_eq!(read(&b.join("skip me.txt")), "<missing>");

    // The skipped file is still pending; nothing else is.
    let again = run(&Mode::Preview);
    let paths: Vec<_> = again.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, vec!["skip me.txt"]);

    let _ = fs::remove_dir_all(&tmp);
}
