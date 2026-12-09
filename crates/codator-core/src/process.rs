//! Native lookup and isolated probe process groups.

use crate::account::Provider;
use crate::cancel::Cancel;
use rustix::fs::{Access, access};
use rustix::process::{Pid, Signal, kill_process_group};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub fn probe_command(path: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(path);
    command.args(args).process_group(0);
    command
}

pub fn kill_group(child: &Child) {
    let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
}

/// The result of [`run_bounded`]; only `Exited` carries the streams.
#[derive(Debug)]
pub enum Bounded {
    Exited {
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    Overflow,
    SpawnFailed,
    Cancelled,
}

#[derive(Debug)]
pub enum WaitResult {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

pub fn wait_probe(child: &mut Child, deadline: Instant, cancel: &Cancel) -> WaitResult {
    let result = loop {
        if cancel.is_cancelled() {
            break WaitResult::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => break WaitResult::Exited(status),
            Ok(None) => {}
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // There is no separate wait-error variant in the provider seam.
            Err(_) => break WaitResult::TimedOut,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break WaitResult::TimedOut;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    kill_group(child);
    let _ = child.wait();
    result
}

pub fn find_native(provider: Provider) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let running = std::env::current_exe()
        .ok()
        .and_then(|path| path.metadata().ok());
    find_in_path(provider, &path, running.as_ref())
}

fn find_in_path(
    provider: Provider,
    path: &std::ffi::OsStr,
    running: Option<&std::fs::Metadata>,
) -> Result<PathBuf, String> {
    for directory in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
        let candidate = directory.join(provider.as_str());
        let Ok(resolved) = candidate.canonicalize() else {
            continue;
        };
        if resolved.file_name().is_some_and(|name| name == "codator") {
            continue;
        }
        let Ok(info) = candidate.metadata() else {
            continue;
        };
        if !info.is_file()
            || info.mode() & 0o111 == 0
            || access(&candidate, Access::EXEC_OK).is_err()
        {
            continue;
        }
        if running.is_some_and(|ours| ours.dev() == info.dev() && ours.ino() == info.ino()) {
            continue;
        }
        return Ok(candidate);
    }
    Err(format!("cannot find native {provider} CLI on PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn write_executable(path: &Path, contents: &str) {
        // A fork in another test cannot inherit the fixture's writable descriptor.
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                r#"set -C; umask 077; printf '%s' "$2" > "$1""#,
                "write-native-fixture",
            ])
            .arg(path)
            .arg(contents)
            .status()
            .unwrap();
        assert!(status.success(), "writing executable {}", path.display());
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn native_lookup_requires_absolute_executable_files_and_skips_codator() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = (0..5).map(|i| tmp.path().join(i.to_string())).collect();
        for dir in &dirs {
            fs::create_dir(dir).unwrap();
        }
        let codator = tmp.path().join("codator");
        write_executable(&codator, "");
        symlink(codator, dirs[0].join("codex")).unwrap();
        fs::create_dir(dirs[1].join("codex")).unwrap();
        fs::write(dirs[2].join("codex"), "").unwrap();
        fs::set_permissions(dirs[2].join("codex"), fs::Permissions::from_mode(0o600)).unwrap();
        for dir in &dirs[3..] {
            write_executable(&dir.join("codex"), "#!/bin/sh\n");
        }
        let running = dirs[3].join("codex").metadata().unwrap();
        let path = std::env::join_paths(
            [Path::new("relative")]
                .into_iter()
                .chain(dirs.iter().map(PathBuf::as_path)),
        )
        .unwrap();
        assert_eq!(
            find_in_path(Provider::Codex, &path, Some(&running)),
            Ok(dirs[4].join("codex"))
        );
        assert!(find_in_path(Provider::Claude, &path, None).is_err());
    }
}
