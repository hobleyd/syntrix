//! Daily schedules via the operating system's own scheduler, so syncs run even
//! when the Syntrix window is closed:
//!
//! * macOS   – a launchd agent per profile in `~/Library/LaunchAgents`
//! * Linux   – a systemd user timer per profile, falling back to crontab
//! * Windows – a Task Scheduler task per profile under `\Syntrix\`
//!
//! Each entry launches `syntrix --run-profile <id>`.

use anyhow::Result;

use crate::config::{AppConfig, Profile};

pub const RUN_FLAG: &str = "--run-profile";

fn scheduled(cfg: &AppConfig) -> Vec<&Profile> {
    cfg.profiles.iter().filter(|p| p.schedule.enabled).collect()
}

/// Makes the OS scheduler match the config: adds, updates and removes entries.
pub fn sync_all(cfg: &AppConfig) -> Result<()> {
    imp::sync_all(&scheduled(cfg))
}

pub fn backend_name() -> String {
    imp::backend_name()
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::paths;
    use crate::unison::quiet_command;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Stdio;

    const PREFIX: &str = "au.com.sharpblue.syntrix.";

    pub fn backend_name() -> String {
        "launchd (macOS)".into()
    }

    fn agents_dir() -> PathBuf {
        dirs::home_dir().unwrap_or_default().join("Library/LaunchAgents")
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn uid() -> String {
        quiet_command("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    fn plist(label: &str, exe: &str, p: &Profile) -> String {
        let log = paths::logs_dir().join("launchd.log");
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>{flag}</string>
    <string>{id}</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>{hour}</integer>
    <key>Minute</key>
    <integer>{minute}</integer>
  </dict>
  <key>RunAtLoad</key>
  <false/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
            label = xml(label),
            exe = xml(exe),
            flag = RUN_FLAG,
            id = xml(&p.id),
            hour = p.schedule.hour,
            minute = p.schedule.minute,
            log = xml(&log.to_string_lossy()),
        )
    }

    fn launchctl(args: &[&str]) -> std::io::Result<std::process::Output> {
        quiet_command("launchctl")
            .args(args)
            .stdin(Stdio::null())
            .output()
    }

    pub fn sync_all(profiles: &[&Profile]) -> Result<()> {
        let dir = agents_dir();
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(paths::logs_dir())?;
        let exe = paths::scheduled_executable()?.to_string_lossy().into_owned();
        let domain = format!("gui/{}", uid());

        let wanted: HashMap<String, String> = profiles
            .iter()
            .map(|p| {
                let label = format!("{PREFIX}{}", p.id);
                let content = plist(&label, &exe, p);
                (label, content)
            })
            .collect();

        // Remove agents for deleted or unscheduled profiles.
        for entry in fs::read_dir(&dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(label) = name.strip_suffix(".plist") {
                if label.starts_with(PREFIX) && !wanted.contains_key(label) {
                    let _ = launchctl(&["bootout", &format!("{domain}/{label}")]);
                    let _ = fs::remove_file(entry.path());
                }
            }
        }

        let mut errors = vec![];
        for (label, content) in &wanted {
            let path = dir.join(format!("{label}.plist"));
            let unchanged = fs::read_to_string(&path).is_ok_and(|c| &c == content);
            let loaded = launchctl(&["print", &format!("{domain}/{label}")])
                .is_ok_and(|o| o.status.success());
            if unchanged && loaded {
                continue;
            }
            fs::write(&path, content)?;
            let _ = launchctl(&["bootout", &format!("{domain}/{label}")]);
            let out = launchctl(&["bootstrap", &domain, &path.to_string_lossy()])?;
            if !out.status.success() {
                errors.push(format!(
                    "{label}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        if !errors.is_empty() {
            anyhow::bail!("launchctl could not load: {}", errors.join("; "));
        }
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::*;
    use crate::paths;
    use crate::unison::quiet_command;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::Stdio;

    const UNIT_PREFIX: &str = "syntrix-";
    const CRON_BEGIN: &str = "# BEGIN syntrix (managed by Syntrix - do not edit)";
    const CRON_END: &str = "# END syntrix";

    fn systemd_available() -> bool {
        quiet_command("systemctl")
            .args(["--user", "show-environment"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn backend_name() -> String {
        if systemd_available() {
            "systemd user timers".into()
        } else {
            "cron".into()
        }
    }

    pub fn sync_all(profiles: &[&Profile]) -> Result<()> {
        let exe = paths::scheduled_executable()?.to_string_lossy().into_owned();
        if systemd_available() {
            sync_systemd(profiles, &exe)
        } else {
            sync_cron(profiles, &exe)
        }
    }

    fn units_dir() -> PathBuf {
        dirs::config_dir().unwrap_or_default().join("systemd/user")
    }

    fn one_line(s: &str) -> String {
        s.replace(['\n', '\r'], " ")
    }

    fn systemctl(args: &[&str]) -> std::io::Result<std::process::Output> {
        quiet_command("systemctl").arg("--user").args(args).output()
    }

    fn sync_systemd(profiles: &[&Profile], exe: &str) -> Result<()> {
        let dir = units_dir();
        fs::create_dir_all(&dir)?;
        // systemd expands % specifiers; escape them in paths.
        let exe_unit = exe.replace('%', "%%").replace('"', "\\\"");

        let wanted: HashMap<String, (String, String)> = profiles
            .iter()
            .map(|p| {
                let base = format!("{UNIT_PREFIX}{}", p.id);
                let service = format!(
                    "[Unit]\nDescription=Syntrix sync: {name}\n\n[Service]\nType=oneshot\nExecStart=\"{exe_unit}\" {RUN_FLAG} {id}\n",
                    name = one_line(&p.name),
                    id = p.id,
                );
                let timer = format!(
                    "[Unit]\nDescription=Daily Syntrix sync: {name}\n\n[Timer]\nOnCalendar=*-*-* {h:02}:{m:02}:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n",
                    name = one_line(&p.name),
                    h = p.schedule.hour,
                    m = p.schedule.minute,
                );
                (base, (service, timer))
            })
            .collect();

        for entry in fs::read_dir(&dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(base) = name.strip_suffix(".timer") {
                if base.starts_with(UNIT_PREFIX) && !wanted.contains_key(base) {
                    let _ = systemctl(&["disable", "--now", &name]);
                    let _ = fs::remove_file(entry.path());
                    let _ = fs::remove_file(dir.join(format!("{base}.service")));
                }
            }
        }

        for (base, (service, timer)) in &wanted {
            fs::write(dir.join(format!("{base}.service")), service)?;
            fs::write(dir.join(format!("{base}.timer")), timer)?;
        }
        systemctl(&["daemon-reload"])?;
        let mut errors = vec![];
        for base in wanted.keys() {
            let out = systemctl(&["enable", "--now", &format!("{base}.timer")])?;
            if !out.status.success() {
                errors.push(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        }
        if !errors.is_empty() {
            anyhow::bail!("systemctl failed: {}", errors.join("; "));
        }
        Ok(())
    }

    fn sync_cron(profiles: &[&Profile], exe: &str) -> Result<()> {
        let existing = quiet_command("crontab")
            .arg("-l")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        let mut kept = vec![];
        let mut inside = false;
        for line in existing.lines() {
            if line == CRON_BEGIN {
                inside = true;
            } else if line == CRON_END {
                inside = false;
            } else if !inside {
                kept.push(line.to_string());
            }
        }
        if !profiles.is_empty() {
            kept.push(CRON_BEGIN.into());
            let quoted = shell_words::quote(exe);
            for p in profiles {
                kept.push(format!(
                    "{} {} * * * {quoted} {RUN_FLAG} {}",
                    p.schedule.minute, p.schedule.hour, p.id
                ));
            }
            kept.push(CRON_END.into());
        }
        let mut text = kept.join("\n");
        text.push('\n');

        let mut child = quiet_command("crontab")
            .arg("-")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(text.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            anyhow::bail!("crontab failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::paths;
    use crate::unison::quiet_command;

    pub fn backend_name() -> String {
        "Windows Task Scheduler".into()
    }

    fn ps_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    pub fn sync_all(profiles: &[&Profile]) -> Result<()> {
        let exe = paths::scheduled_executable()?.to_string_lossy().into_owned();
        let keep = profiles
            .iter()
            .map(|p| ps_quote(&p.id))
            .collect::<Vec<_>>()
            .join(",");
        let mut script = format!(
            "$ErrorActionPreference = 'Stop'\n\
             $keep = @({keep})\n\
             Get-ScheduledTask -TaskPath '\\Syntrix\\' -ErrorAction SilentlyContinue | \
             Where-Object {{ $keep -notcontains $_.TaskName }} | \
             Unregister-ScheduledTask -Confirm:$false\n"
        );
        for p in profiles {
            script.push_str(&format!(
                "$a = New-ScheduledTaskAction -Execute {exe} -Argument {arg}\n\
                 $t = New-ScheduledTaskTrigger -Daily -At {at}\n\
                 $s = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries\n\
                 Register-ScheduledTask -TaskName {name} -TaskPath '\\Syntrix\\' -Action $a -Trigger $t -Settings $s -Description {desc} -Force | Out-Null\n",
                exe = ps_quote(&exe),
                arg = ps_quote(&format!("{RUN_FLAG} {}", p.id)),
                at = ps_quote(&format!("{:02}:{:02}", p.schedule.hour, p.schedule.minute)),
                name = ps_quote(&p.id),
                desc = ps_quote(&format!("Syntrix sync: {}", p.name)),
            ));
        }
        let out = quiet_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "Task Scheduler update failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}
