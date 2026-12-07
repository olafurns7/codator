use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use codator_core::cancel::Cancel;
use rustix::fs::{Mode, OFlags};

pub(super) const NATIVE_STALE: Duration = Duration::from_secs(60);
pub(super) const CONFIG_STALE: Duration = Duration::from_secs(10);
pub(super) const STORAGE_STALE: Duration = Duration::from_secs(15);
const REFRESH_HEARTBEAT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(25);

pub(super) fn oauth_lock(native: &Path) -> PathBuf {
    native.join(".oauth_refresh.lock")
}

pub(super) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn directory(path: &Path) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other("unsafe Claude lock directory"));
    }
    Ok(meta)
}

fn stale(meta: &Metadata, age: Duration) -> io::Result<bool> {
    Ok(SystemTime::now()
        .duration_since(meta.modified()?)
        .is_ok_and(|elapsed| elapsed > age))
}

pub(super) fn legacy_refresh_lock(native: &Path) -> io::Result<PathBuf> {
    Ok(sibling(&native.canonicalize()?, ".lock"))
}

pub(crate) fn fresh_refresh_lock(native: &Path) -> bool {
    let fresh = |path: &Path| {
        directory(path).is_ok_and(|meta| matches!(stale(&meta, NATIVE_STALE), Ok(false)))
    };
    fresh(&oauth_lock(native)) || legacy_refresh_lock(native).is_ok_and(|path| fresh(&path))
}

fn same_directory(first: &Metadata, second: &Metadata) -> bool {
    (first.dev(), first.ino()) == (second.dev(), second.ino())
}

fn still_held(path: &Path, file: &File, max_age: Duration) -> bool {
    matches!((file.metadata(), directory(path)), (Ok(held), Ok(current))
        if same_directory(&held, &current) && matches!(stale(&current, max_age), Ok(false)))
}

struct LockDir {
    path: PathBuf,
    file: File,
}

impl LockDir {
    fn create(path: &Path) -> io::Result<Self> {
        fs::create_dir(path)?;
        let result = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        );
        match result {
            Ok(fd) => Ok(Self {
                path: path.into(),
                file: fd.into(),
            }),
            Err(err) => {
                let _ = fs::remove_dir(path);
                Err(err.into())
            }
        }
    }
}

impl Drop for LockDir {
    fn drop(&mut self) {
        if let (Ok(held), Ok(current)) = (self.file.metadata(), directory(&self.path))
            && same_directory(&held, &current)
        {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

#[must_use]
pub(super) struct NativeLock {
    stop: Sender<()>,
    heartbeat: Option<JoinHandle<()>>,
    directory: LockDir,
    compromised: Arc<AtomicBool>,
    max_age: Duration,
}

impl NativeLock {
    pub(super) fn acquire(
        path: &Path,
        max_age: Duration,
        deadline: Instant,
        cancel: &Cancel,
    ) -> io::Result<Self> {
        let update = if max_age == NATIVE_STALE {
            REFRESH_HEARTBEAT
        } else {
            max_age / 2
        };
        let mut retries = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if let Some(dir) = try_acquire(path, max_age)? {
                let file = dir.file.try_clone()?;
                let path = dir.path.clone();
                let mut mtime = file.metadata()?.modified()?;
                let compromised = Arc::new(AtomicBool::new(false));
                let lost = Arc::clone(&compromised);
                let (stop, receiver) = mpsc::channel();
                let heartbeat = thread::Builder::new()
                    .name("claude-lock-heartbeat".into())
                    .spawn(move || {
                        while receiver.recv_timeout(update) == Err(mpsc::RecvTimeoutError::Timeout)
                        {
                            if !still_held(&path, &file, max_age)
                                || file.metadata().and_then(|meta| meta.modified()).ok()
                                    != Some(mtime)
                            {
                                lost.store(true, Ordering::Release);
                                break;
                            }
                            let next = SystemTime::now();
                            if let Ok(actual) = file
                                .set_modified(next)
                                .and_then(|()| file.metadata()?.modified())
                            {
                                mtime = actual;
                            } else {
                                lost.store(true, Ordering::Release);
                                break;
                            }
                        }
                    })?;
                return Ok(Self {
                    stop,
                    heartbeat: Some(heartbeat),
                    directory: dir,
                    compromised,
                    max_age,
                });
            }
            // Native storage writes retry ten times, 100 ms exponentially
            // increasing to 1 s. Refresh and config use caller deadlines.
            let delay = if max_age == STORAGE_STALE {
                if retries == 10 {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let delay = Duration::from_millis((100 << retries).min(1000));
                retries += 1;
                delay
            } else {
                POLL
            };
            let retry = deadline.min(Instant::now() + delay);
            while Instant::now() < retry && !cancel.is_cancelled() {
                thread::sleep(POLL.min(retry.saturating_duration_since(Instant::now())));
            }
        }
    }

    pub(super) fn held(&self) -> bool {
        !self.compromised.load(Ordering::Acquire)
            && still_held(&self.directory.path, &self.directory.file, self.max_age)
    }
}

impl Drop for NativeLock {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
    }
}

fn create_unless_busy(path: &Path) -> io::Result<Option<LockDir>> {
    match LockDir::create(path) {
        Ok(lock) => Ok(Some(lock)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(err) => Err(err),
    }
}

fn try_acquire(path: &Path, max_age: Duration) -> io::Result<Option<LockDir>> {
    if let Some(lock) = create_unless_busy(path)? {
        return Ok(Some(lock));
    }
    match directory(path) {
        Ok(meta) if !stale(&meta, max_age)? => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return create_unless_busy(path),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    let takeover = sibling(path, ".takeover");
    let _takeover = match create_unless_busy(&takeover)? {
        Some(lock) => lock,
        None => {
            remove_stale(&takeover, max_age)?;
            let Some(lock) = create_unless_busy(&takeover)? else {
                return Ok(None);
            };
            lock
        }
    };
    if remove_stale(path, max_age)? {
        return create_unless_busy(path);
    }
    Ok(None)
}

fn remove_stale(path: &Path, max_age: Duration) -> io::Result<bool> {
    let stale_now = match directory(path) {
        Ok(meta) => stale(&meta, max_age)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    if stale_now {
        match fs::remove_dir(path) {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(err) => return Err(err),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn age(path: &Path, elapsed: Duration) {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - elapsed)
            .unwrap();
    }

    #[test]
    fn one_contender_takes_over_stale_locks_and_neither_takes_fresh_locks() {
        for max_age in [CONFIG_STALE, NATIVE_STALE] {
            let temp = crate::tests::tempdir();
            let path = temp.path().join("native.lock");
            fs::create_dir(&path).unwrap();
            assert!(try_acquire(&path, max_age).unwrap().is_none());
            age(&path, max_age + Duration::from_secs(5));
            let barrier = Barrier::new(2);
            thread::scope(|scope| {
                let compete = || {
                    barrier.wait();
                    let owned = try_acquire(&path, max_age).unwrap();
                    barrier.wait();
                    owned.is_some()
                };
                let first = scope.spawn(compete);
                let second = scope.spawn(compete);
                assert_ne!(first.join().unwrap(), second.join().unwrap());
            });
            assert!(!sibling(&path, ".takeover").exists());
            assert!(!path.exists());
        }
    }

    #[test]
    fn active_takeover_claim_blocks_contenders_and_refreshed_lock_survives() {
        let temp = crate::tests::tempdir();
        let path = temp.path().join("native.lock");
        fs::create_dir(&path).unwrap();
        age(&path, NATIVE_STALE + Duration::from_secs(5));
        let takeover = LockDir::create(&sibling(&path, ".takeover")).unwrap();
        assert!(try_acquire(&path, NATIVE_STALE).unwrap().is_none());
        age(&path, Duration::ZERO);
        drop(takeover);
        assert!(try_acquire(&path, NATIVE_STALE).unwrap().is_none());
        assert!(path.exists());
    }

    #[test]
    fn stale_takeover_marker_does_not_block_recovery() {
        let temp = crate::tests::tempdir();
        let path = temp.path().join(".storage-write.lock");
        let takeover = sibling(&path, ".takeover");
        fs::create_dir(&path).unwrap();
        fs::create_dir(&takeover).unwrap();
        age(&path, STORAGE_STALE + Duration::from_secs(1));
        assert!(try_acquire(&path, STORAGE_STALE).unwrap().is_none());
        age(&takeover, STORAGE_STALE + Duration::from_secs(1));
        let owned = try_acquire(&path, STORAGE_STALE).unwrap().unwrap();
        assert!(!takeover.exists());
        drop(owned);
        assert!(!path.exists());
    }

    #[test]
    fn heartbeat_touches_held_lock() {
        let temp = crate::tests::tempdir();
        let path = temp.path().join("native.lock");
        let lock = NativeLock::acquire(
            &path,
            NATIVE_STALE,
            Instant::now() + Duration::from_secs(1),
            &Cancel::new(),
        )
        .unwrap();
        let first = directory(&path).unwrap().modified().unwrap();
        let deadline = Instant::now() + REFRESH_HEARTBEAT + Duration::from_secs(2);
        while directory(&path).unwrap().modified().unwrap() <= first {
            assert!(
                Instant::now() < deadline,
                "heartbeat did not refresh the lock"
            );
            thread::sleep(POLL);
        }
        assert!(try_acquire(&path, NATIVE_STALE).unwrap().is_none());
        drop(lock);
        assert!(!path.exists());
    }
}
