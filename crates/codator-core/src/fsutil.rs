//! Descriptor-relative access to private profile files.

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{self, AtFlags, CWD, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use rustix::process::getuid;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub struct Dir {
    fd: OwnedFd,
    path: PathBuf,
}

/// The destination no longer matches the bytes or absence expected by the caller.
#[derive(Debug)]
pub struct PrivateFileChanged;

impl std::fmt::Display for PrivateFileChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private file changed before replacement")
    }
}

impl std::error::Error for PrivateFileChanged {}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(crate) fn absolute_clean(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute",
        ));
    }
    let mut clean = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => clean.push(name),
            Component::ParentDir => {
                clean.pop();
            }
            _ => {}
        }
    }
    Ok(clean)
}

pub fn open_path_root(path: &Path, create: bool, private_final: bool) -> io::Result<Dir> {
    let path = absolute_clean(path)?;
    if path == Path::new("/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state directory cannot be filesystem root",
        ));
    }

    let mut dir = Dir {
        fd: fs::openat(CWD, "/", DIR_FLAGS, Mode::empty())?,
        path: PathBuf::from("/"),
    };
    for name in path.iter().skip(1) {
        let next = dir.path.join(name);
        let fd = open_dir_at(&dir.fd, name, create)?;
        let stat = fs::fstat(&fd)?;
        if private_final && next == path {
            check_private_dir(&stat)?;
        } else {
            check_ancestor(&stat)?;
        }
        dir = Dir { fd, path: next };
    }
    Ok(dir)
}

impl Dir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn open_sub_dir(&self, name: &str, create: bool) -> io::Result<Dir> {
        check_component(name)?;
        let fd = open_dir_at(&self.fd, name.as_ref(), create)?;
        check_private_dir(&fs::fstat(&fd)?)?;
        Ok(Dir {
            fd,
            path: self.path.join(name),
        })
    }

    pub(crate) fn entries(&self) -> io::Result<fs::Dir> {
        Ok(fs::Dir::read_from(&self.fd)?)
    }

    /// Validate an existing entry without following or opening it.
    pub(crate) fn check_private_entry(&self, name: &str, mode: u32) -> io::Result<bool> {
        check_component(name)?;
        match fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                check_private_file(&stat, mode)?;
                Ok(true)
            }
            Err(Errno::NOENT) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub fn open_private_file(&self, name: &str, flags: OFlags, mode: u32) -> io::Result<File> {
        check_component(name)?;
        let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if flags.contains(OFlags::CREATE) {
            let permissions = raw_mode(mode);
            match fs::openat(&self.fd, name, flags | OFlags::EXCL, permissions) {
                Ok(fd) => {
                    fs::fchmod(&fd, permissions)?;
                    check_private_file(&fs::fstat(&fd)?, mode)?;
                    return Ok(File::from(fd));
                }
                Err(Errno::EXIST) if !flags.contains(OFlags::EXCL) => {}
                Err(err) => return Err(err.into()),
            }
        }
        if !self.check_private_entry(name, mode)? {
            return Err(Errno::NOENT.into());
        }
        let fd = fs::openat(
            &self.fd,
            name,
            flags - (OFlags::CREATE | OFlags::TRUNC),
            Mode::empty(),
        )
        .map_err(directory_error)?;
        check_private_file(&fs::fstat(&fd)?, mode)?;
        if flags.contains(OFlags::TRUNC) {
            fs::ftruncate(&fd, 0)?;
        }
        Ok(File::from(fd))
    }

    pub fn read_private_limited(
        &self,
        name: &str,
        mode: u32,
        max: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        let bytes = self.read_private_up_to(name, mode, (max as u64).saturating_add(1))?;
        if bytes.as_ref().is_some_and(|bytes| bytes.len() > max) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private file exceeds size limit",
            ));
        }
        Ok(bytes)
    }

    fn read_private_up_to(
        &self,
        name: &str,
        mode: u32,
        length: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_private_file(name, OFlags::RDONLY, mode) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(length).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    /// Callers serialize writers with the corresponding account or store lock.
    pub fn replace_private(
        &self,
        name: &str,
        temp: &str,
        data: &[u8],
        mode: u32,
    ) -> io::Result<()> {
        self.replace_private_checked(name, temp, data, mode, || {
            self.check_private_entry(name, mode).map(|_| ())
        })
    }

    /// Atomically install the replacement after checking the destination before writing the
    /// temporary file and again immediately before rename. `None` expects no file.
    ///
    /// A mismatch returns an I/O error wrapping [`PrivateFileChanged`]. Callers serialize their
    /// own writers with the corresponding account or store lock.
    pub fn replace_private_if_unchanged(
        &self,
        name: &str,
        temp: &str,
        expected: Option<&[u8]>,
        data: &[u8],
        mode: u32,
    ) -> io::Result<()> {
        self.replace_private_checked(name, temp, data, mode, || {
            self.check_private_contents(name, expected, mode)
        })
    }

    fn check_private_contents(
        &self,
        name: &str,
        expected: Option<&[u8]>,
        mode: u32,
    ) -> io::Result<()> {
        let matches = match expected {
            Some(bytes) => {
                let length = (bytes.len() as u64).saturating_add(1);
                self.read_private_up_to(name, mode, length)?.as_deref() == Some(bytes)
            }
            None => !self.check_private_entry(name, mode)?,
        };
        if matches {
            Ok(())
        } else {
            Err(io::Error::other(PrivateFileChanged))
        }
    }

    fn replace_private_checked(
        &self,
        name: &str,
        temp: &str,
        data: &[u8],
        mode: u32,
        mut check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        if name == temp {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "temporary name matches destination",
            ));
        }
        check()?;
        if self.check_private_entry(temp, mode)? {
            self.remove(temp)?;
        }
        let mut file =
            self.open_private_file(temp, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL, mode)?;
        let replaced = (|| {
            file.write_all(data)?;
            file.sync_all()?;
            check()?;
            fs::renameat(&self.fd, temp, &self.fd, name)?;
            Ok::<_, io::Error>(())
        })();
        if replaced.is_err() {
            let _ = self.remove(temp);
        }
        replaced?;
        Ok(fs::fsync(&self.fd)?)
    }

    pub fn remove(&self, name: &str) -> io::Result<()> {
        check_component(name)?;
        Ok(fs::unlinkat(&self.fd, name, AtFlags::empty())?)
    }
}

fn open_dir_at(parent: impl AsFd, name: &std::ffi::OsStr, create: bool) -> io::Result<OwnedFd> {
    match fs::openat(&parent, name, DIR_FLAGS, Mode::empty()) {
        Err(Errno::NOENT) if create => {
            match fs::mkdirat(&parent, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(err) => return Err(err.into()),
            }
            fs::openat(&parent, name, DIR_FLAGS, Mode::empty()).map_err(directory_error)
        }
        result => result.map_err(directory_error),
    }
}

fn check_component(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid path component",
        ));
    }
    Ok(())
}

fn check_private_dir(stat: &Stat) -> io::Result<()> {
    if stat.st_uid != getuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(unsafe_entry(
            "directory must be owned by this user with mode 0700",
        ));
    }
    Ok(())
}

fn check_ancestor(stat: &Stat) -> io::Result<()> {
    if stat.st_uid != 0 && stat.st_uid != getuid().as_raw() {
        return Err(unsafe_entry("directory is not owned by this user or root"));
    }
    if stat.st_mode & 0o022 != 0 && stat.st_mode & 0o1000 == 0 {
        return Err(unsafe_entry("directory is writable by other users"));
    }
    Ok(())
}

/// `mode_t` is 32-bit on Linux and 16-bit on macOS; permission bits always fit in 16.
#[allow(clippy::useless_conversion)]
fn mode_bits(stat: &Stat) -> u32 {
    u32::from(stat.st_mode) & 0o7777
}

#[allow(clippy::unnecessary_cast)]
fn raw_mode(mode: u32) -> Mode {
    Mode::from_raw_mode((mode & 0o7777) as rustix::fs::RawMode)
}

fn check_private_file(stat: &Stat, mode: u32) -> io::Result<()> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != getuid().as_raw()
        || mode_bits(stat) != mode
    {
        return Err(unsafe_entry(
            "must be a regular file owned by this user with private permissions",
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct UnsafeEntry(&'static str);

impl std::fmt::Display for UnsafeEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for UnsafeEntry {}

fn unsafe_entry(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, UnsafeEntry(message))
}

pub(crate) fn is_unsafe(err: &io::Error) -> bool {
    err.get_ref().is_some_and(|inner| inner.is::<UnsafeEntry>())
}

fn directory_error(err: Errno) -> io::Error {
    match err {
        Errno::LOOP | Errno::NOTDIR => {
            unsafe_entry("entry is not a real directory or regular file")
        }
        _ => err.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const NAME: &str = "config.json";
    const TEMP: &str = "config.json.tmp";
    const MODE: u32 = 0o600;

    fn private_dir() -> (tempfile::TempDir, Dir) {
        let temp = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = open_path_root(temp.path(), false, true).unwrap();
        (temp, dir)
    }

    fn assert_conflict(err: io::Error) {
        assert!(
            err.get_ref()
                .is_some_and(|inner| inner.is::<PrivateFileChanged>()),
            "{err:?}"
        );
    }

    #[test]
    fn conditional_replace_checks_for_changes_removal_and_creation_before_rename() {
        for (expected, intervening) in [
            (Some(&b"old"[..]), Some(&b"longer replacement"[..])),
            (Some(&b"old"[..]), None),
            (None, Some(&b""[..])),
        ] {
            let (_temp, dir) = private_dir();
            if let Some(bytes) = expected {
                dir.replace_private(NAME, TEMP, bytes, MODE).unwrap();
            }
            let mut checks = 0;
            let err = dir
                .replace_private_checked(NAME, TEMP, b"new", MODE, || {
                    checks += 1;
                    if checks == 2 {
                        assert_eq!(
                            dir.read_private_limited(TEMP, MODE, 3)?,
                            Some(b"new".to_vec())
                        );
                        if let Some(bytes) = intervening {
                            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC;
                            dir.open_private_file(NAME, flags, MODE)?.write_all(bytes)?;
                        } else {
                            dir.remove(NAME)?;
                        }
                    }
                    dir.check_private_contents(NAME, expected, MODE)
                })
                .unwrap_err();
            assert_conflict(err);
            assert_eq!(checks, 2);
            assert_eq!(
                dir.read_private_limited(NAME, MODE, 64).unwrap().as_deref(),
                intervening
            );
            assert!(!dir.check_private_entry(TEMP, MODE).unwrap());
        }
    }

    #[test]
    fn conditional_replace_succeeds_when_present_or_absent_as_expected() {
        let (_temp, dir) = private_dir();
        dir.replace_private_if_unchanged(NAME, TEMP, None, b"", MODE)
            .unwrap();
        assert_conflict(
            dir.replace_private_if_unchanged(NAME, TEMP, None, b"new", MODE)
                .unwrap_err(),
        );
        assert_eq!(
            dir.read_private_limited(NAME, MODE, 3).unwrap(),
            Some(Vec::new())
        );
        dir.replace_private_if_unchanged(NAME, TEMP, Some(b""), b"new", MODE)
            .unwrap();
        assert_eq!(
            dir.read_private_limited(NAME, MODE, 3).unwrap(),
            Some(b"new".to_vec())
        );
        assert!(!dir.check_private_entry(TEMP, MODE).unwrap());
    }
}
