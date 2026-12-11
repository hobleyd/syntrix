//! Sharing one SSH connection per host between Unison and Syntrix's own ssh
//! commands (OpenSSH connection multiplexing).
//!
//! The first `ssh` to a host becomes the master and stays up for
//! `PERSIST_SECS` after its last session closes; every other `ssh` to the same
//! host, user and port runs as an extra channel over it, skipping the TCP and
//! authentication handshake. Unison gets the same options through `-sshargs`,
//! so a review's preview opens the connection and the tag comparisons that
//! follow reuse it.
//!
//! Not on Windows: its OpenSSH doesn't support multiplexing.

/// How long an idle shared connection stays open.
#[cfg(unix)]
const PERSIST_SECS: u32 = 120;

/// `-o` options that turn on multiplexing, or nothing if it isn't available.
pub fn mux_options() -> Vec<String> {
    #[cfg(unix)]
    {
        if let Some(dir) = control_dir() {
            return vec![
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                // %C is a hash of local host, remote host, port and user.
                format!("ControlPath={}/%C", dir.display()),
                "-o".into(),
                format!("ControlPersist={PERSIST_SECS}"),
            ];
        }
    }
    vec![]
}

/// A private directory for the control sockets. It lives under /tmp, not the
/// app's data folder: socket paths are limited to ~104 bytes on macOS and the
/// data folder's path alone is about 75. Returns None, and so turns
/// multiplexing off, unless the directory belongs to us and nobody else can
/// get into it, since anyone who can reach a socket can use the connection.
#[cfg(unix)]
fn control_dir() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let uid = std::fs::metadata(dirs::home_dir()?).ok()?.uid();
    let dir = std::path::PathBuf::from(format!("/tmp/syntrix-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    let private = meta.is_dir() && meta.uid() == uid && meta.permissions().mode() & 0o077 == 0;
    private.then_some(dir)
}

/// Merges the multiplexing options into Unison's arguments when a root is
/// remote over ssh, keeping any `-sshargs` the user set themselves.
pub fn add_to_unison_args(args: &mut Vec<String>, roots: [&str; 2]) {
    if !roots.iter().any(|r| r.trim().starts_with("ssh://")) {
        return;
    }
    let mux = mux_options();
    if mux.is_empty() {
        return;
    }
    let mut combined = vec![];
    // Unison keeps only the last -sshargs, so fold any existing ones into ours.
    while let Some(i) = args.iter().position(|a| a == "-sshargs") {
        if i + 1 < args.len() {
            combined.push(args.remove(i + 1));
        }
        args.remove(i);
    }
    // Unison splits -sshargs on spaces without shell unquoting; none of these contain spaces.
    combined.push(mux.join(" "));
    args.extend(["-sshargs".to_string(), combined.join(" ")]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unison_args() {
        let mut local = vec!["/a".to_string(), "/b".to_string()];
        add_to_unison_args(&mut local, ["/a", "/b"]);
        assert_eq!(local, vec!["/a", "/b"], "local roots are left alone");

        let mut args: Vec<String> = ["/a", "ssh://h//b", "-sshargs", "-p 2222", "-batch"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        add_to_unison_args(&mut args, ["/a", "ssh://h//b"]);
        if cfg!(unix) {
            assert_eq!(&args[..3], &["/a", "ssh://h//b", "-batch"]);
            assert_eq!(args[3], "-sshargs");
            assert!(args[4].starts_with("-p 2222 -o ControlMaster=auto -o ControlPath=/tmp/syntrix-"), "{}", args[4]);
            assert!(args[4].ends_with("/%C -o ControlPersist=120"), "{}", args[4]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = control_dir().expect("control dir");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
}
