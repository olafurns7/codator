use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use codator_core::cancel::Cancel;
use codator_core::process::{WaitResult, probe_command, wait_probe};
use rustix::fs::{Access, access};

const GUIDE: &str = "https://learn.chatgpt.com/docs/sandboxing#prerequisites";
const TIMEOUT: Duration = Duration::from_secs(5);

pub fn doctor_linux_sandbox(out: &mut dyn Write, cancel: &Cancel) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    doctor_on_path(&path, out, cancel)
}

fn doctor_on_path(path: &OsStr, out: &mut dyn Write, cancel: &Cancel) -> bool {
    let bwrap = std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("bwrap"))
        .find(|path| path.is_file() && access(path, Access::EXEC_OK).is_ok());
    let Some(bwrap) = bwrap else {
        let _ = writeln!(
            out,
            "codex: sandbox blocked (bwrap is missing; install the bubblewrap package with your Linux distribution package manager: {GUIDE})"
        );
        return false;
    };
    check_bwrap(&bwrap, TIMEOUT, out, cancel)
}

fn check_bwrap(bwrap: &Path, timeout: Duration, out: &mut dyn Write, cancel: &Cancel) -> bool {
    let args = [
        "--unshare-user",
        "--unshare-net",
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "/bin/true",
    ]
    .map(OsString::from);
    let Ok(mut child) = probe_command(bwrap, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        let _ = writeln!(
            out,
            "codex: sandbox blocked (cannot start bwrap; see {GUIDE})"
        );
        return false;
    };
    let reason = match wait_probe(&mut child, Instant::now() + timeout, cancel) {
        WaitResult::Exited(status) if status.success() => {
            let _ = writeln!(
                out,
                "codex: sandbox ready (bwrap can create isolated user and network namespaces)"
            );
            return true;
        }
        WaitResult::Exited(_) => "bwrap could not create an isolated user and network namespace",
        WaitResult::TimedOut | WaitResult::Cancelled => "bwrap namespace check timed out",
    };
    let _ = writeln!(
        out,
        "codex: sandbox blocked ({reason}; on Ubuntu 24.04 install apparmor-profiles and apparmor-utils, copy /usr/share/apparmor/extra-profiles/bwrap-userns-restrict to /etc/apparmor.d/, and load it with apparmor_parser -r; see {GUIDE})"
    );
    false
}

#[cfg(test)]
#[path = "tests/doctor.rs"]
mod tests;
