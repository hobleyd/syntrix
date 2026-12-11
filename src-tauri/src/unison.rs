//! Finding the Unison binary and building its command line.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{AppConfig, ConflictPolicy, Profile};

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A `Command` that never flashes a console window on Windows.
pub fn quiet_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "unison.exe"
    } else {
        "unison"
    }
}

/// Searches PATH plus well-known install locations. Scheduled runs start with a
/// minimal PATH (launchd especially), so the fixed locations matter.
pub fn detect() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let extra: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\Unison",
            r"C:\Program Files\Unison\bin",
            r"C:\Program Files (x86)\Unison",
            r"C:\ProgramData\chocolatey\bin",
        ]
    } else {
        &[
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/local/bin",
            "/usr/bin",
            "/bin",
            "/snap/bin",
            "/home/linuxbrew/.linuxbrew/bin",
        ]
    };
    dirs.extend(extra.iter().map(PathBuf::from));
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("bin"));
        if cfg!(windows) {
            dirs.push(home.join(r"scoop\shims"));
        }
    }
    dirs.into_iter()
        .map(|d| d.join(exe_name()))
        .find(|p| p.is_file())
}

/// The configured binary if it exists, otherwise an auto-detected one.
pub fn resolve(cfg: &AppConfig) -> Option<PathBuf> {
    match cfg.unison_path.as_deref().map(str::trim) {
        Some(p) if !p.is_empty() => {
            let path = PathBuf::from(p);
            path.is_file().then_some(path)
        }
        _ => detect(),
    }
}

pub fn version(binary: &Path) -> Option<String> {
    let out = quiet_command(binary)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty())
}

/// Accepts `Name x`, `Path x`, `Regex x`, `BelowPath x` etc.; bare patterns are treated as `Name`.
pub fn normalise_ignore(pattern: &str) -> Option<String> {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern.starts_with('#') {
        return None;
    }
    const KINDS: &[&str] = &["Name ", "Path ", "Regex ", "BelowPath ", "BelowRegex "];
    if KINDS.iter().any(|k| pattern.starts_with(k)) {
        Some(pattern.to_string())
    } else {
        Some(format!("Name {pattern}"))
    }
}

/// Non-interactive arguments for one sync of `profile`. `with_policy` adds the
/// profile's conflict rule (left out when the user has chosen directions themselves).
pub fn build_args(profile: &Profile, with_policy: bool) -> Result<Vec<String>> {
    let root1 = profile.root1.trim().to_string();
    let root2 = profile.root2.trim().to_string();
    let mut args = vec![
        root1.clone(),
        root2.clone(),
        "-batch".into(),
        "-auto".into(),
        "-ui".into(),
        "text".into(),
    ];
    match profile.conflict {
        _ if !with_policy => {}
        ConflictPolicy::Skip => {}
        ConflictPolicy::Newer => args.extend(["-prefer".into(), "newer".into()]),
        ConflictPolicy::Root1 => args.extend(["-prefer".into(), root1]),
        ConflictPolicy::Root2 => args.extend(["-prefer".into(), root2]),
    }
    if profile.preserve_times {
        args.push("-times".into());
    }
    if profile.fastcheck {
        args.extend(["-fastcheck".into(), "true".into()]);
    }
    for pattern in profile.ignore.iter().filter_map(|p| normalise_ignore(p)) {
        args.extend(["-ignore".into(), pattern]);
    }
    args.extend(shell_words::split(&profile.extra_args)?);
    crate::ssh::add_to_unison_args(&mut args, [&profile.root1, &profile.root2]);
    Ok(args)
}
