use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind, classify_native_error};
use codator_core::process::{WaitResult, kill_group, probe_command, wait_probe};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::environment::{probe_env, probe_env_from};
use crate::usage::MAX_FRAME;

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const REFRESH_GRACE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputError {
    Start,
    Io,
    Cancelled,
    TimedOut,
    TooLarge,
    Exit,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NativeProbeError {
    Cancelled,
    Failed(ProbeFailure),
}

impl From<ProbeFailure> for NativeProbeError {
    fn from(failure: ProbeFailure) -> Self {
        Self::Failed(failure)
    }
}

struct Reader {
    stdout: BufReader<ChildStdout>,
    exited: Option<ExitStatus>,
    refresh_grace: Option<std::path::PathBuf>,
}

impl Reader {
    fn new(child: &mut Child) -> Result<Self, OutputError> {
        let stdout = child.stdout.take().ok_or(OutputError::Io)?;
        let flags = fcntl_getfl(&stdout).map_err(|_| OutputError::Io)?;
        fcntl_setfl(&stdout, flags | OFlags::NONBLOCK).map_err(|_| OutputError::Io)?;
        Ok(Self {
            stdout: BufReader::new(stdout),
            exited: None,
            refresh_grace: None,
        })
    }

    /// The nonblocking pipe keeps the deadline enforceable even if a detached child
    /// inherits stdout. When the parent exits, kill its process group before draining.
    fn read(
        &mut self,
        child: &mut Child,
        max: usize,
        line: bool,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<Option<Vec<u8>>, OutputError> {
        let mut bytes = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return Err(OutputError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(OutputError::TimedOut);
            }
            match self.stdout.fill_buf() {
                Ok([]) => return Ok((!line || !bytes.is_empty()).then_some(bytes)),
                Ok(buffer) => {
                    let end = if line {
                        buffer.iter().position(|&byte| byte == b'\n')
                    } else {
                        None
                    };
                    let take = end.unwrap_or(buffer.len());
                    if bytes.len() + take > max {
                        return Err(OutputError::TooLarge);
                    }
                    bytes.extend_from_slice(&buffer[..take]);
                    self.stdout.consume(take + usize::from(end.is_some()));
                    if end.is_some() {
                        return Ok(Some(bytes));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if self.exited.is_none()
                        && let Some(status) = child.try_wait().map_err(|_| OutputError::Io)?
                    {
                        cleanup_probe(child, self.refresh_grace.as_deref(), REFRESH_GRACE);
                        self.exited = Some(status);
                        continue;
                    }
                    std::thread::sleep(remaining.min(POLL_INTERVAL));
                }
                Err(_) => return Err(OutputError::Io),
            }
        }
    }
}

fn cleanup(child: &mut Child) {
    kill_group(child);
    let _ = child.wait();
}

pub(crate) fn collect_output(
    native: &Path,
    args: &[&str],
    directory: &Path,
    profile: Option<&Path>,
    max: usize,
    timeout: Duration,
    cancel: &Cancel,
) -> Result<Vec<u8>, OutputError> {
    if cancel.is_cancelled() {
        return Err(OutputError::Cancelled);
    }
    let deadline = Instant::now() + timeout;
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let mut child = probe_command(native, &args)
        .current_dir(directory)
        .env_clear()
        .envs(probe_env(profile))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| OutputError::Start)?;
    let Ok(mut reader) = Reader::new(&mut child) else {
        cleanup(&mut child);
        return Err(OutputError::Io);
    };
    let output = reader
        .read(&mut child, max, false, deadline, cancel)
        .map(Option::unwrap_or_default);
    let status = match reader.exited {
        Some(status) => WaitResult::Exited(status),
        None if output.is_ok() => wait_probe(&mut child, deadline, cancel),
        None => {
            cleanup(&mut child);
            return output;
        }
    };
    match status {
        WaitResult::Exited(status) if status.success() => output,
        WaitResult::Exited(_) => output.and(Err(OutputError::Exit)),
        WaitResult::TimedOut => Err(OutputError::TimedOut),
        WaitResult::Cancelled => Err(OutputError::Cancelled),
    }
}

#[derive(Deserialize)]
struct ControlFrame {
    #[serde(rename = "type")]
    kind: Option<String>,
    response: Option<ControlReply>,
}

#[derive(Deserialize)]
struct ControlReply {
    subtype: Option<String>,
    request_id: Option<String>,
    #[serde(default)]
    response: Value,
    #[serde(default)]
    error: Value,
}

fn decode(frame: &[u8], id: &str, now: SystemTime) -> Result<Option<Value>, ProbeFailure> {
    let frame: Option<ControlFrame> = serde_json::from_slice(frame)
        .map_err(|_| ProbeFailure::new(ProbeFailureKind::Malformed))?;
    let Some(reply) = frame
        .filter(|frame| frame.kind.as_deref() == Some("control_response"))
        .and_then(|frame| frame.response)
        .filter(|reply| reply.request_id.as_deref() == Some(id))
    else {
        return Ok(None);
    };
    match reply.subtype.as_deref() {
        Some("success") => Ok(Some(reply.response)),
        Some("error") => Err(classify_native_error(&reply.error, now)),
        _ => Err(ProbeFailure::new(ProbeFailureKind::Malformed)),
    }
}

fn write_request(writer: &mut impl Write, id: &str, subtype: &str) -> io::Result<()> {
    let request = if subtype == "get_usage" {
        json!({"subtype": subtype, "skip_behaviors": true})
    } else {
        json!({"subtype": subtype})
    };
    serde_json::to_writer(
        &mut *writer,
        &json!({
            "type": "control_request", "request_id": id, "request": request,
        }),
    )?;
    writer.write_all(b"\n")
}

fn request(
    child: &mut Child,
    reader: &mut Reader,
    input: &mut impl Write,
    id: &str,
    subtype: &str,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<Value, NativeProbeError> {
    write_request(input, id, subtype)
        .map_err(|_| ProbeFailure::new(ProbeFailureKind::Transport))?;
    loop {
        let frame = reader
            .read(child, MAX_FRAME, true, deadline, cancel)
            .map_err(|error| match error {
                OutputError::Cancelled => NativeProbeError::Cancelled,
                OutputError::TooLarge => ProbeFailure::new(ProbeFailureKind::Malformed).into(),
                _ => ProbeFailure::new(ProbeFailureKind::Transport).into(),
            })?;
        let frame = frame.ok_or_else(|| ProbeFailure::new(ProbeFailureKind::Transport))?;
        if let Some(payload) = decode(&frame, id, SystemTime::now())? {
            return Ok(payload);
        }
    }
}

pub(crate) fn probe_usage(
    native: &Path,
    profile: &Path,
    cancel: &Cancel,
) -> Result<Value, NativeProbeError> {
    probe_usage_with_env(native, profile, cancel, probe_env(Some(profile)), false)
}

pub(crate) fn probe_usage_for_daemon(
    native: &Path,
    profile: &Path,
    cancel: &Cancel,
    base: &[(OsString, OsString)],
) -> Result<Value, NativeProbeError> {
    probe_usage_with_env(
        native,
        profile,
        cancel,
        probe_env_from(Some(profile), base),
        true,
    )
}

fn cleanup_probe(child: &mut Child, profile: Option<&Path>, grace: Duration) {
    if let Some(profile) = profile {
        let deadline = Instant::now() + grace;
        while crate::v2::locks::fresh_refresh_lock(profile) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }
    cleanup(child);
}

fn probe_usage_with_env(
    native: &Path,
    profile: &Path,
    cancel: &Cancel,
    env: Vec<(OsString, OsString)>,
    refresh_grace: bool,
) -> Result<Value, NativeProbeError> {
    let transport = || ProbeFailure::new(ProbeFailureKind::Transport);
    if cancel.is_cancelled() {
        return Err(NativeProbeError::Cancelled);
    }
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--safe-mode",
        "--no-session-persistence",
        "--tools",
        "",
    ]
    .map(OsString::from);
    let mut child = probe_command(native, &args)
        .current_dir(profile)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| transport())?;
    let grace_profile = refresh_grace.then_some(profile);
    let (Some(mut input), Ok(mut reader)) = (child.stdin.take(), Reader::new(&mut child)) else {
        cleanup_probe(&mut child, grace_profile, REFRESH_GRACE);
        return Err(transport().into());
    };
    reader.refresh_grace = grace_profile.map(Path::to_owned);
    let result = request(
        &mut child,
        &mut reader,
        &mut input,
        "init-1",
        "initialize",
        deadline,
        cancel,
    )
    .and_then(|_| {
        request(
            &mut child,
            &mut reader,
            &mut input,
            "usage-1",
            "get_usage",
            deadline,
            cancel,
        )
    });
    drop(input);
    if reader.exited.is_none() {
        cleanup_probe(&mut child, grace_profile, REFRESH_GRACE);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_control_response_and_classifies_safely() {
        let now = SystemTime::now();
        for other in [
            br#"{"type":"control_response","response":{"request_id":"other","subtype":"success"}}"#
                .as_slice(),
            br#"{"type":"system","subtype":"init"}"#,
            b"null",
        ] {
            assert!(decode(other, "init-1", now).unwrap().is_none());
        }
        let good = br#"{"type":"control_response","response":{"request_id":"usage-1","subtype":"success","response":{"subscription_type":"max"}}}"#;
        assert_eq!(
            decode(good, "usage-1", now).unwrap(),
            Some(json!({"subscription_type":"max"}))
        );
        let failed = br#"{"type":"control_response","response":{"request_id":"usage-1","subtype":"error","error":{"code":429,"retry_after":15,"message":"fixture-untrusted"}}}"#;
        let error = decode(failed, "usage-1", now).unwrap_err();
        assert_eq!(error.kind, ProbeFailureKind::RateLimit);
        assert_eq!(error.retry_at, Some(now + Duration::from_secs(915)));
        assert!(!error.to_string().contains("fixture"));
        for malformed in [b"".as_slice(), b"{", br#"{"type":"control_response","response":{"request_id":"usage-1","subtype":"unknown"}}"#] {
            assert_eq!(decode(malformed,"usage-1",now).unwrap_err().kind, ProbeFailureKind::Malformed);
        }
    }
}
