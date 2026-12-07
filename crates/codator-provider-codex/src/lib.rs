//! Codex provider: isolated app-server probe, quota parsing, MCP login and sharing.

mod callback;
mod doctor;
mod mcp;
mod mcp_share;
mod probe;
mod rpc;
mod share;
mod usage;

pub use doctor::doctor_linux_sandbox;
pub use mcp::{McpInvocation, login_mcp, parse_mcp_invocation};
pub use mcp_share::{sync_shared_mcp, sync_shared_mcp_for_session};
pub use probe::{SnapshotMetrics, probe, probe_with_native, snapshot_account};
pub use share::{share_config, share_config_for_session};

use std::ffi::OsString;
use std::path::Path;

use codator_core::env::{build_env, current_env};

const AUTH_ENV: &[&str] = &[
    "CODEX_ACCESS_TOKEN",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
    "CODEX_APP_SERVER_LOGIN_CLIENT_ID",
    "CODEX_APP_SERVER_LOGIN_ISSUER",
];

pub fn env(native_dir: Option<&Path>, base: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    let overrides = native_dir
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| {
            [
                ("CODEX_HOME".into(), dir.as_os_str().to_owned()),
                ("CODEX_SQLITE_HOME".into(), dir.as_os_str().to_owned()),
            ]
        });
    build_env(
        base,
        AUTH_ENV,
        overrides.as_ref().map_or(&[], |items| items),
    )
}

pub fn args(native_dir: &Path, args: &[OsString]) -> Vec<OsString> {
    let Ok(home) = native_dir.canonicalize() else {
        return args.to_vec();
    };
    let source = home.join(".tmp/bundled-marketplaces/openai-bundled");
    if !source.is_dir() {
        return args.to_vec();
    }
    let mut setting = OsString::from("marketplaces.openai-bundled.source=");
    setting.push(source);
    // Codex treats the absolute path as a raw string. Later user settings win.
    let mut result = vec!["-c".into(), setting];
    result.extend_from_slice(args);
    result
}

/// The isolated probe environment: the allow-listed caller variables plus the forced Codex homes.
pub fn probe_env(native_dir: &Path, base: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    let allowed = base
        .iter()
        .filter(|(key, _)| {
            key.to_str().is_some_and(|key| {
                key.starts_with("LC_")
                    || matches!(
                        key,
                        "HOME"
                            | "PATH"
                            | "LANG"
                            | "TMPDIR"
                            | "TMP"
                            | "TEMP"
                            | "DBUS_SESSION_BUS_ADDRESS"
                            | "XDG_RUNTIME_DIR"
                            | "HTTP_PROXY"
                            | "HTTPS_PROXY"
                            | "ALL_PROXY"
                            | "NO_PROXY"
                            | "http_proxy"
                            | "https_proxy"
                            | "all_proxy"
                            | "no_proxy"
                            | "CODEX_CA_CERTIFICATE"
                            | "SSL_CERT_FILE"
                            | "SSL_CERT_DIR"
                            | "NODE_EXTRA_CA_CERTS"
                    )
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    env(Some(native_dir), &allowed)
}

fn isolated_env(native_dir: &Path) -> Vec<(OsString, OsString)> {
    probe_env(native_dir, &current_env())
}

fn timestamp(at: std::time::SystemTime) -> String {
    use time::format_description::well_known::Rfc3339;
    let at = time::OffsetDateTime::from(at)
        .replace_nanosecond(0)
        .expect("zero nanoseconds");
    at.format(&Rfc3339).expect("RFC 3339 timestamp")
}

fn with_sharing_deadline<T>(
    parent: &codator_core::cancel::Cancel,
    run: impl FnOnce(std::time::Instant, &codator_core::cancel::Cancel) -> T,
) -> T {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(30);
    let cancel = codator_core::cancel::Cancel::new();
    if parent.is_cancelled() {
        cancel.cancel();
    }
    std::thread::scope(|scope| {
        let (done, finished) = channel::<()>();
        let stop = cancel.clone();
        scope.spawn(move || {
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || parent.is_cancelled() {
                    stop.cancel();
                    break;
                }
                if finished.recv_timeout(remaining.min(Duration::from_millis(20)))
                    != Err(RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
        let result = run(deadline, &cancel);
        drop(done);
        result
    })
}

#[cfg(test)]
#[path = "tests/common.rs"]
mod test_support;
