use codator_ipc::Activation;
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};
use std::fs;
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::{fs::FileTypeExt, net::UnixListener};
use std::path::{Path, PathBuf};

pub struct Listener {
    pub socket: UnixListener,
    cleanup: Option<PathBuf>,
}

impl Listener {
    /// Call while holding the store singleton lock.
    pub fn open(path: &Path, activated: Option<UnixListener>) -> io::Result<Self> {
        let listener = if let Some(socket) = activated {
            if socket.local_addr()?.as_pathname() != Some(path) {
                return Err(io::Error::other(
                    "activation socket path does not match the store",
                ));
            }
            Self {
                socket,
                cleanup: None,
            }
        } else {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() && stale(path)? => fs::remove_file(path)?,
                Ok(_) => return Err(io::Error::other("runtime socket path is already in use")),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            Self {
                socket: UnixListener::bind(path)?,
                cleanup: Some(path.to_owned()),
            }
        };
        listener.socket.set_nonblocking(true)?;
        Ok(listener)
    }

    pub fn activated(&self) -> bool {
        self.cleanup.is_none()
    }

    pub fn activation(&self) -> Activation {
        if self.activated() {
            Activation::SocketActivated
        } else {
            Activation::Spawned
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(path) = &self.cleanup {
            let _ = fs::remove_file(path);
        }
    }
}

fn stale(path: &Path) -> io::Result<bool> {
    let addr = SocketAddrUnix::new(path)?;
    let probe = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    Ok(connect(&probe, &addr) == Err(rustix::io::Errno::CONNREFUSED))
}

/// Take the inherited descriptor before opening anything that could reuse fd 3.
pub fn activation_socket() -> io::Result<Option<UnixListener>> {
    let pid = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|pid| pid.parse().ok());
    if pid != Some(std::process::id()) {
        return Ok(None);
    }
    match std::env::var("LISTEN_FDS").as_deref() {
        Ok("0") => return Ok(None),
        Ok("1") => {}
        _ => {
            return Err(io::Error::other(
                "expected exactly one systemd activation socket",
            ));
        }
    }
    let socket = take_activation_fd()?;
    if !rustix::net::sockopt::socket_acceptconn(&socket)? {
        return Err(io::Error::other(
            "systemd activation descriptor is not listening",
        ));
    }
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    Ok(Some(socket))
}

#[allow(unsafe_code)]
fn take_activation_fd() -> io::Result<UnixListener> {
    let fd = fs::read_link("/proc/self/fd/3")?;
    if !fd.as_os_str().as_encoded_bytes().starts_with(b"socket:[") {
        return Err(io::Error::other(
            "systemd activation descriptor is not a socket",
        ));
    }
    // SAFETY: fd 3 is open and reserved for the daemon by LISTEN_PID/LISTEN_FDS.
    // This runs before other descriptors are opened or any threads are started.
    Ok(unsafe { UnixListener::from_raw_fd(3) })
}
