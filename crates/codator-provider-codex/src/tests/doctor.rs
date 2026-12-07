use super::*;
use crate::test_support::{assert_stopped, executable, wait_for_file};

#[test]
fn sandbox_reports_missing_bwrap_without_starting_codex() {
    let dir = tempfile::tempdir().unwrap();
    executable(&dir.path().join("codex"), "#!/bin/sh\nexit 99\n");
    let mut output = Vec::new();
    assert!(!doctor_on_path(
        dir.path().as_os_str(),
        &mut output,
        &Cancel::new()
    ));
    assert!(String::from_utf8_lossy(&output).contains("bwrap is missing"));
}

#[test]
fn sandbox_reports_ready_denied_and_timed_out_and_stops_descendants() {
    let dir = tempfile::tempdir().unwrap();
    for (name, exit, reason) in [
        ("ready", "exit 0", "sandbox ready"),
        ("denied", "exit 1", "sandbox blocked"),
        ("timeout", "wait", "timed out"),
    ] {
        let bwrap = dir.path().join(name).join("bwrap");
        let pid = bwrap.with_file_name("pid");
        executable(
            &bwrap,
            &format!(
                "#!/bin/sh\n/bin/sleep 30 &\nprintf '%s' \"$!\" > '{}'\n{exit}\n",
                pid.display()
            ),
        );
        let mut output = Vec::new();
        assert_eq!(
            check_bwrap(
                &bwrap,
                Duration::from_millis(100),
                &mut output,
                &Cancel::new()
            ),
            exit == "exit 0"
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains(reason), "{text}");
        if exit != "exit 0" {
            assert!(text.contains("Ubuntu 24.04"));
        }
        assert_stopped(&wait_for_file(&pid));
    }
}

#[test]
fn cancelling_doctor_stops_the_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let bwrap = dir.path().join("bwrap");
    let pid = dir.path().join("pid");
    executable(
        &bwrap,
        &format!(
            "#!/bin/sh\n/bin/sleep 30 &\nprintf '%s' \"$!\" > '{}'\nwait\n",
            pid.display()
        ),
    );
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| check_bwrap(&bwrap, TIMEOUT, &mut Vec::new(), &cancel));
        let pid = wait_for_file(&pid);
        cancel.cancel();
        assert!(!running.join().unwrap());
        assert_stopped(&pid);
    });
}
