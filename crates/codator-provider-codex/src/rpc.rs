use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind, classify_native_error};
use codator_core::process::kill_group;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_FRAME: usize = 1 << 20;
pub(crate) const APP_SERVER: [&str; 3] = ["app-server", "--listen", "stdio://"];

pub(crate) enum RpcError {
    Timeout,
    Cancelled,
    Closed,
    Io,
    Malformed,
    Native(Value),
}

impl RpcError {
    pub(crate) fn failure(&self, now: SystemTime) -> ProbeFailure {
        match self {
            Self::Malformed => ProbeFailure::new(ProbeFailureKind::Malformed),
            Self::Native(value) => classify_native_error(value, now),
            _ => ProbeFailure::new(ProbeFailureKind::Transport),
        }
    }

    pub(crate) fn rpc_code(&self) -> Option<i64> {
        match self {
            Self::Native(value) => Some(
                value
                    .get("code")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
            ),
            _ => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Message {
    pub(crate) id: Value,
    pub(crate) method: Value,
    pub(crate) params: Value,
    result: Value,
    error: Value,
}

impl Message {
    pub(crate) fn response(self) -> Result<Value, RpcError> {
        if !self.error.is_null() {
            Err(RpcError::Native(self.error))
        } else if self.result.is_null() {
            Err(RpcError::Malformed)
        } else {
            Ok(self.result)
        }
    }
}

pub(crate) struct Rpc {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    frame: Vec<u8>,
}

impl Rpc {
    pub(crate) fn start(command: &mut Command) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let rpc = Self {
            child,
            input,
            output: BufReader::new(output),
            frame: Vec::new(),
        };
        set_nonblocking(&rpc.input)?;
        set_nonblocking(rpc.output.get_ref())?;
        Ok(rpc)
    }

    pub(crate) fn send(
        &mut self,
        method: &str,
        id: Option<u64>,
        params: Option<Value>,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<(), RpcError> {
        let mut request = json!({ "method": method });
        if let Some(id) = id {
            request["id"] = id.into();
        }
        if let Some(params) = params {
            request["params"] = params;
        }
        let mut bytes = serde_json::to_vec(&request).map_err(|_| RpcError::Malformed)?;
        bytes.push(b'\n');
        let mut remaining = bytes.as_slice();
        while !remaining.is_empty() {
            check_deadline(deadline, cancel)?;
            match self.input.write(remaining) {
                Ok(0) => return Err(RpcError::Closed),
                Ok(written) => remaining = &remaining[written..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    wait_ready(
                        &mut [PollFd::new(&self.input, PollFlags::OUT)],
                        deadline,
                        cancel,
                    )?;
                }
                Err(_) => return Err(RpcError::Io),
            }
        }
        Ok(())
    }

    pub(crate) fn request(
        &mut self,
        method: &str,
        id: u64,
        params: Option<Value>,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<Value, RpcError> {
        self.send(method, Some(id), params, deadline, cancel)?;
        self.read_response(id, deadline, cancel)
    }

    pub(crate) fn read_response(
        &mut self,
        id: u64,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<Value, RpcError> {
        loop {
            check_deadline(deadline, cancel)?;
            if let Some(message) = self.try_message()? {
                if message.id.as_u64() == Some(id) {
                    return message.response();
                }
            } else {
                wait_ready(&mut [self.poll_read()], deadline, cancel)?;
            }
        }
    }

    pub(crate) fn poll_read(&self) -> PollFd<'_> {
        PollFd::new(self.output.get_ref(), PollFlags::IN)
    }

    pub(crate) fn try_message(&mut self) -> Result<Option<Message>, RpcError> {
        loop {
            let buffer = match self.output.fill_buf() {
                Ok([]) if self.frame.is_empty() => return Err(RpcError::Closed),
                Ok([]) => return self.finish_message().map(Some),
                Ok(buffer) => buffer,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(RpcError::Io),
            };
            let newline = buffer.iter().position(|&byte| byte == b'\n');
            let length = newline.map_or(buffer.len(), |index| index + 1);
            if self.frame.len() + length > MAX_FRAME {
                return Err(RpcError::Io);
            }
            self.frame.extend_from_slice(&buffer[..length]);
            self.output.consume(length);
            if newline.is_some() {
                return self.finish_message().map(Some);
            }
        }
    }

    fn finish_message(&mut self) -> Result<Message, RpcError> {
        let result = serde_json::from_slice(&self.frame).map_err(|_| RpcError::Malformed);
        self.frame.clear();
        result
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        kill_group(&self.child);
        let _ = self.child.wait();
    }
}

fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

pub(crate) fn check_deadline(deadline: Instant, cancel: &Cancel) -> Result<(), RpcError> {
    if cancel.is_cancelled() {
        return Err(RpcError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(RpcError::Timeout);
    }
    Ok(())
}

pub(crate) fn wait_ready(
    fds: &mut [PollFd<'_>],
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(), RpcError> {
    check_deadline(deadline, cancel)?;
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(20));
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: remaining.subsec_nanos().into(),
    };
    match poll(fds, Some(&timeout)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
        Err(_) => Err(RpcError::Io),
    }
}
