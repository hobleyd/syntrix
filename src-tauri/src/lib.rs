pub mod config;
pub mod lock;
pub mod metadata;
pub mod parse;
pub mod paths;
pub mod runner;
pub mod scheduler;
pub mod ssh;
pub mod unison;

use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

use config::Profile;
use runner::{Choice, Mode, RunHandle, RunRecord, RunStatus, Trigger};

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Default)]
struct AppState {
    running: Mutex<HashMap<String, Arc<RunHandle>>>,
}

#[derive(Serialize)]
struct UnisonInfo {
    path: Option<String>,
    version: Option<String>,
    configured: Option<String>,
}

#[derive(Serialize)]
struct StateSnapshot {
    config: config::AppConfig,
    unison: UnisonInfo,
    running: Vec<String>,
    scheduler: String,
    platform: &'static str,
    config_file: String,
    data_dir: String,
    new_profile: Profile,
    /// Syntrix's own version, from Cargo.toml.
    app_version: &'static str,
}

#[derive(Serialize, Clone)]
struct OutputEvent {
    profile_id: String,
    line: String,
}

#[derive(Serialize)]
struct SaveResult {
    profile: Profile,
    schedule_error: Option<String>,
}

#[tauri::command]
fn get_state() -> CmdResult<StateSnapshot> {
    let cfg = config::load().map_err(err)?;
    let path = unison::resolve(&cfg);
    let version = path.as_deref().and_then(unison::version);
    Ok(StateSnapshot {
        unison: UnisonInfo {
            path: path.map(|p| p.to_string_lossy().into_owned()),
            version,
            configured: cfg.unison_path.clone(),
        },
        config: cfg,
        running: lock::running_ids(),
        scheduler: scheduler::backend_name(),
        platform: std::env::consts::OS,
        config_file: paths::config_file().to_string_lossy().into_owned(),
        data_dir: paths::data_dir().to_string_lossy().into_owned(),
        new_profile: Profile::default(),
        app_version: env!("CARGO_PKG_VERSION"),
    })
}

#[tauri::command]
fn save_profile(mut profile: Profile) -> CmdResult<SaveResult> {
    profile.name = profile.name.trim().to_string();
    profile.root1 = profile.root1.trim().to_string();
    profile.root2 = profile.root2.trim().to_string();
    profile.ignore.retain(|l| !l.trim().is_empty());
    profile.validate().map_err(err)?;

    let mut cfg = config::load().map_err(err)?;
    if profile.id.is_empty() {
        profile.id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        cfg.profiles.push(profile.clone());
    } else if let Some(existing) = cfg.profiles.iter_mut().find(|p| p.id == profile.id) {
        *existing = profile.clone();
    } else {
        cfg.profiles.push(profile.clone());
    }
    config::save(&cfg).map_err(err)?;
    let schedule_error = scheduler::sync_all(&cfg).err().map(|e| e.to_string());
    Ok(SaveResult {
        profile,
        schedule_error,
    })
}

#[tauri::command]
fn delete_profile(id: String) -> CmdResult<()> {
    let mut cfg = config::load().map_err(err)?;
    cfg.profiles.retain(|p| p.id != id);
    config::save(&cfg).map_err(err)?;
    scheduler::sync_all(&cfg).map_err(err)
}

#[tauri::command]
fn set_unison_path(path: Option<String>) -> CmdResult<()> {
    let mut cfg = config::load().map_err(err)?;
    let path = path.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    if let Some(p) = &path {
        if !PathBuf::from(p).is_file() {
            return Err(format!("No file at {p}"));
        }
    }
    cfg.unison_path = path;
    config::save(&cfg).map_err(err)
}

#[derive(Serialize, Clone)]
struct RunEvent<'a> {
    profile_id: &'a str,
    preview: bool,
    event: &'a parse::Event,
}

#[derive(Serialize, Clone)]
struct FinishedEvent<'a> {
    preview: bool,
    record: &'a RunRecord,
}

fn start_run(app: AppHandle, state: State<AppState>, id: String, mode: Mode) -> CmdResult<()> {
    let cfg = config::load().map_err(err)?;
    let profile = cfg
        .profile(&id)
        .cloned()
        .ok_or("That sync no longer exists.")?;
    let run_lock = lock::RunLock::acquire(&id).map_err(err)?;
    let handle = Arc::new(RunHandle::default());
    state
        .running
        .lock()
        .unwrap()
        .insert(id.clone(), handle.clone());
    let preview = matches!(mode, Mode::Preview);
    let trigger = if matches!(mode, Mode::Apply(_)) {
        Trigger::Reviewed
    } else {
        Trigger::Manual
    };

    std::thread::spawn(move || {
        let _lock = run_lock;
        let mut record = runner::run(
            &cfg,
            &profile,
            trigger,
            &mode,
            &handle,
            |line| {
                let _ = app.emit(
                    "sync-output",
                    OutputEvent {
                        profile_id: id.clone(),
                        line: line.to_string(),
                    },
                );
            },
            |event| {
                let _ = app.emit(
                    "sync-event",
                    RunEvent {
                        profile_id: &id,
                        preview,
                        event,
                    },
                );
            },
        );
        if preview {
            runner::suggest(&profile, &mut record.changes);
        } else {
            let _ = runner::append_history(&record);
        }
        app.state::<AppState>().running.lock().unwrap().remove(&id);
        drop(_lock);
        let _ = app.emit(
            "sync-finished",
            FinishedEvent {
                preview,
                record: &record,
            },
        );
    });
    Ok(())
}

/// Full sync using the profile's conflict rule.
#[tauri::command]
fn run_profile(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<()> {
    start_run(app, state, id, Mode::Sync)
}

/// Lists pending changes without touching either folder.
#[tauri::command]
fn preview_profile(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<()> {
    start_run(app, state, id, Mode::Preview)
}

/// Propagates the reviewed choices. Skipped paths are left alone.
#[tauri::command]
fn apply_changes(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    choices: Vec<Choice>,
) -> CmdResult<()> {
    let choices: Vec<Choice> = choices
        .into_iter()
        .filter(|c| c.direction != parse::Direction::Skip)
        .collect();
    if choices.is_empty() {
        return Err("Nothing to apply: every change is set to Skip.".into());
    }
    start_run(app, state, id, Mode::Apply(choices))
}

/// Compares the photo metadata of both copies of `path` in a sync.
#[tauri::command]
async fn compare_metadata(id: String, path: String) -> CmdResult<metadata::Comparison> {
    let cfg = config::load().map_err(err)?;
    let profile = cfg
        .profile(&id)
        .cloned()
        .ok_or("That sync no longer exists.")?;
    tauri::async_runtime::spawn_blocking(move || metadata::compare(&profile, &path))
        .await
        .map_err(err)
}

#[tauri::command]
fn cancel_run(state: State<AppState>, id: String) -> CmdResult<()> {
    match state.running.lock().unwrap().get(&id) {
        Some(h) => {
            h.cancel();
            Ok(())
        }
        None => Err("Only syncs started from this window can be stopped here.".into()),
    }
}

/// History without per-item changes (fetch one run's detail with `get_run`).
#[tauri::command]
fn get_history(profile_id: Option<String>, limit: Option<usize>) -> Vec<RunRecord> {
    let mut runs = runner::load_history(profile_id.as_deref(), limit.unwrap_or(200));
    for r in &mut runs {
        r.changes.clear();
    }
    runs
}

#[tauri::command]
fn get_run(profile_id: String, started: String) -> CmdResult<RunRecord> {
    runner::load_history(Some(&profile_id), usize::MAX)
        .into_iter()
        .find(|r| {
            serde_json::to_value(r.started)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                == Some(started.clone())
        })
        .ok_or_else(|| "That run is no longer in the history.".to_string())
}

#[tauri::command]
fn read_log(path: String) -> CmdResult<String> {
    let logs = paths::logs_dir().canonicalize().map_err(err)?;
    let file = PathBuf::from(&path).canonicalize().map_err(err)?;
    if !file.starts_with(&logs) {
        return Err("Not a Syntrix log file.".into());
    }
    std::fs::read_to_string(file).map_err(err)
}

#[tauri::command]
fn open_data_folder() -> CmdResult<()> {
    let dir = paths::data_dir();
    std::fs::create_dir_all(&dir).map_err(err)?;
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    unison::quiet_command(opener)
        .arg(dir)
        .spawn()
        .map_err(err)?;
    Ok(())
}

#[tauri::command]
fn detect_unison() -> Option<String> {
    unison::detect().map(|p| p.to_string_lossy().into_owned())
}

/// Headless entry point used by the OS scheduler. Returns the process exit code.
pub fn run_headless(profile_id: &str) -> i32 {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("syntrix: {e:#}");
            return 3;
        }
    };
    let Some(profile) = cfg.profile(profile_id).cloned() else {
        eprintln!("syntrix: no sync with id {profile_id}");
        return 3;
    };
    let _lock = match lock::RunLock::acquire(profile_id) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("syntrix: {e}");
            return 0;
        }
    };
    let record = runner::run(
        &cfg,
        &profile,
        Trigger::Scheduled,
        &Mode::Sync,
        &RunHandle::default(),
        |l| println!("{l}"),
        |_| {},
    );
    if let Err(e) = runner::append_history(&record) {
        eprintln!("syntrix: could not record history: {e}");
    }
    match record.status {
        RunStatus::Success => 0,
        RunStatus::Skipped => 1,
        RunStatus::Partial => 2,
        RunStatus::Failed | RunStatus::Cancelled => 3,
    }
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .setup(|_app| {
            // Re-point schedules at this executable (it may have moved since they were made).
            std::thread::spawn(|| {
                if let Ok(cfg) = config::load() {
                    if let Err(e) = scheduler::sync_all(&cfg) {
                        eprintln!("syntrix: schedule sync failed: {e:#}");
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_profile,
            delete_profile,
            set_unison_path,
            run_profile,
            preview_profile,
            apply_changes,
            cancel_run,
            compare_metadata,
            get_history,
            get_run,
            read_log,
            open_data_folder,
            detect_unison,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Syntrix");
}
