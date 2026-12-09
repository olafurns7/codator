#![cfg(target_os = "linux")]

use codator_core::cancel::Cancel;
use codator_ipc::{
    Address, CONNECT_TIMEOUT, Client, Error, Hello, LaunchCandidate, MAX_FRAME, QuotaSummary,
    Reply, Request, Wire,
};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn runtime_is_private_and_store_keyed() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    for path in [&a, &b] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let first = Address::new(&a, Some(temp.path())).unwrap();
    let second = Address::new(&b, Some(temp.path())).unwrap();
    let filename = first.socket.file_name().unwrap().to_str().unwrap();
    assert!(
        matches!(filename.strip_prefix("codatord-").and_then(|f| f.strip_suffix(".sock")), Some(hash) if hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    );
    assert_ne!(first.socket, second.socket);
    assert_eq!(
        first.socket.parent(),
        Some(temp.path().join("codator").as_path())
    );
    let first_lock = first.try_spawn_lock().unwrap().unwrap();
    assert!(first.try_spawn_lock().unwrap().is_none());
    assert!(second.try_spawn_lock().unwrap().is_some());
    drop(first_lock);
    let deadline = Instant::now() + Duration::from_secs(2);
    while first.try_spawn_lock().unwrap().is_none() {
        assert!(Instant::now() < deadline, "spawn lock remained busy");
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::set_permissions(
        temp.path().join("codator"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let fallback = Address::new(&a, Some(temp.path())).unwrap();
    assert_eq!(fallback.socket.parent(), Some(a.join(".runtime").as_path()));
    assert_eq!(fallback.socket.file_name(), first.socket.file_name());
}

#[test]
fn rejects_oversized_and_unterminated_frames() {
    for (length, newline, valid) in [
        (MAX_FRAME - 2, true, true),
        (MAX_FRAME - 1, true, false),
        (16, false, false),
    ] {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let cancel = Cancel::new();
        let mut wire = Wire::new(reader, Instant::now() + Duration::from_secs(2), &cancel).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut bytes = format!("\"{}\"", "x".repeat(length)).into_bytes();
                if newline {
                    bytes.push(b'\n');
                }
                writer.write_all(&bytes).unwrap();
            });
            let result = wire.receive::<String>();
            if valid {
                assert_eq!(result.unwrap().len(), length);
            } else {
                assert!(matches!(result, Err(Error::Protocol)));
            }
        });
    }
}

#[test]
fn launch_quota_numbers_round_trip() {
    let response = Reply::Select {
        candidates: vec![LaunchCandidate {
            account: "work".into(),
            native_dir: "/store/codex/work/native".into(),
            quota: QuotaSummary {
                known: true,
                on_credits: false,
                headroom_percent: Some(53.75),
            },
        }],
    };
    let bytes = serde_json::to_vec(&response).unwrap();
    let Reply::Select { candidates } = serde_json::from_slice(&bytes).unwrap() else {
        panic!("expected Select response")
    };
    assert_eq!(candidates[0].quota.headroom_percent, Some(53.75));
}

#[test]
fn distinguishes_wrong_store_lost_preparation_and_connect_deadline() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let address = Address::new(temp.path(), None).unwrap();
    let listener = UnixListener::bind(&address.socket).unwrap();
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (stream, _) = listener.accept().unwrap();
            let mut wire =
                Wire::new(stream, Instant::now() + Duration::from_secs(2), &cancel).unwrap();
            wire.receive::<Hello>().unwrap();
            wire.send(&Hello::new(Path::new("/another-store"))).unwrap();
        });
        assert!(matches!(
            Client::connect(&address, Instant::now() + CONNECT_TIMEOUT, &cancel),
            Err(Error::StoreMismatch)
        ));
    });
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (stream, _) = listener.accept().unwrap();
            let mut wire =
                Wire::new(stream, Instant::now() + Duration::from_secs(2), &cancel).unwrap();
            let hello: Hello = wire.receive().unwrap();
            wire.send(&hello).unwrap();
            assert!(matches!(
                wire.receive::<Request>().unwrap(),
                Request::PrepareLaunch { .. }
            ));
        });
        let client = Client::connect(&address, Instant::now() + CONNECT_TIMEOUT, &cancel).unwrap();
        assert!(matches!(
            client.request(
                &Request::PrepareLaunch {
                    account: "work".into()
                },
                CONNECT_TIMEOUT
            ),
            Err(Error::LostReply)
        ));
    });
    let started = Instant::now();
    assert!(
        matches!(Client::connect(&address, started + CONNECT_TIMEOUT, &cancel), Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::TimedOut)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn agy_status_request_has_a_fixed_shape() {
    use codator_ipc::AgyRead;
    for (read, word) in [
        (AgyRead::Cached, "cached"),
        (AgyRead::Read, "read"),
        (AgyRead::Refresh, "refresh"),
    ] {
        let wire = serde_json::to_string(&Request::AgyStatus { read }).unwrap();
        assert_eq!(wire, format!(r#"{{"type":"agy_status","read":"{word}"}}"#));
        let back = serde_json::from_str(&wire).unwrap();
        assert!(matches!(back, Request::AgyStatus { read: got } if got == read));
    }
    let poll = r#"{"type":"agy_status","read":"poll"}"#;
    assert!(serde_json::from_str::<Request>(poll).is_err());
}
