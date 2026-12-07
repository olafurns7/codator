#[cfg(target_os = "linux")]
use crate::Hello;
use crate::{Address, Reply, Request, STORE_MISMATCH};
use codator_core::cancel::Cancel;
use rustix::event::{PollFd, PollFlags, poll};
#[cfg(target_os = "linux")]
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};
#[cfg(target_os = "linux")]
use rustix::process::geteuid;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub const MAX_FRAME: usize = 1024 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum Error {
    Connect(io::Error),
    Io(io::Error),
    Protocol,
    StoreMismatch,
    LostReply,
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(err) => write!(out, "cannot connect to codatord: {err}"),
            Self::Io(err) => write!(out, "codatord IPC: {err}"),
            Self::Protocol => out.write_str("invalid codatord IPC frame"),
            Self::StoreMismatch => out.write_str(STORE_MISMATCH),
            Self::LostReply => out.write_str("lost codatord reply to PrepareLaunch"),
        }
    }
}

impl std::error::Error for Error {}

struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
    cancel: Cancel,
}

impl DeadlineStream {
    fn run<T>(
        &self,
        events: PollFlags,
        mut operation: impl FnMut(&UnixStream) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            if self.cancel.is_cancelled() {
                return Err(io::Error::other("operation cancelled"));
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match operation(&self.stream) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let wait = remaining.min(Duration::from_millis(50)).try_into().unwrap();
            match poll(&mut [PollFd::new(&self.stream, events)], Some(&wait)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.run(PollFlags::IN, |mut stream| stream.read(buf))
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.run(PollFlags::OUT, |mut stream| stream.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Wire(BufReader<DeadlineStream>);

impl Wire {
    #[cfg(target_os = "linux")]
    pub fn new(stream: UnixStream, deadline: Instant, cancel: &Cancel) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self(BufReader::new(DeadlineStream {
            stream,
            deadline,
            cancel: cancel.clone(),
        })))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new(_: UnixStream, _: Instant, _: &Cancel) -> io::Result<Self> {
        Err(crate::unsupported_platform())
    }

    pub fn set_deadline(&mut self, deadline: Instant) {
        self.0.get_mut().deadline = deadline;
    }

    pub fn send(&mut self, frame: &impl Serialize) -> Result<(), Error> {
        let mut bytes = serde_json::to_vec(frame).map_err(|_| Error::Protocol)?;
        if bytes.len() > MAX_FRAME || bytes.contains(&b'\n') {
            return Err(Error::Protocol);
        }
        bytes.push(b'\n');
        self.0.get_mut().write_all(&bytes).map_err(Error::Io)
    }

    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<T, Error> {
        let mut frame = Vec::new();
        let count = (&mut self.0)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut frame)
            .map_err(Error::Io)?;
        if count == 0 {
            return Err(Error::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        if frame.pop() != Some(b'\n') {
            return Err(Error::Protocol);
        }
        serde_json::from_slice(&frame).map_err(|_| Error::Protocol)
    }
}

pub struct Client(Wire);

impl Client {
    #[cfg(target_os = "linux")]
    pub fn connect(address: &Address, deadline: Instant, cancel: &Cancel) -> Result<Self, Error> {
        let socket =
            SocketAddrUnix::new(&address.socket).map_err(|err| Error::Connect(err.into()))?;
        let stream = loop {
            if deadline <= Instant::now() || cancel.is_cancelled() {
                return Err(Error::Connect(io::ErrorKind::TimedOut.into()));
            }
            let fd = socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                None,
            )
            .map_err(|err| Error::Connect(err.into()))?;
            match connect(&fd, &socket) {
                Ok(()) => break UnixStream::from(fd),
                // Linux returns EAGAIN for a full Unix listener backlog.
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(Error::Connect(err.into())),
            }
        };
        let peer = rustix::net::sockopt::socket_peercred(&stream)
            .map_err(|err| Error::Connect(err.into()))?;
        if peer.uid != geteuid() {
            return Err(Error::Connect(io::ErrorKind::PermissionDenied.into()));
        }
        let mut wire = Wire::new(stream, deadline, cancel).map_err(Error::Io)?;
        let hello = Hello::new(&address.store_root);
        wire.send(&hello)?;
        if wire.receive::<Hello>()? != hello {
            return Err(Error::StoreMismatch);
        }
        Ok(Self(wire))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn connect(_: &Address, _: Instant, _: &Cancel) -> Result<Self, Error> {
        Err(Error::Connect(crate::unsupported_platform()))
    }

    pub fn request(mut self, request: &Request, timeout: Duration) -> Result<Reply, Error> {
        self.0.set_deadline(Instant::now() + timeout);
        let prepare = matches!(request, Request::PrepareLaunch { .. });
        let reply = self.0.send(request).and_then(|()| self.0.receive());
        if prepare && reply.is_err() {
            return Err(Error::LostReply);
        }
        match reply? {
            Reply::Error { ref code, .. } if code == STORE_MISMATCH => Err(Error::StoreMismatch),
            reply => Ok(reply),
        }
    }
}
