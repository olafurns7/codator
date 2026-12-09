//! The read-only agy quota observer (COD-12). It runs only the designated `agy usage --json`,
//! with a fixed environment, and keeps only what `codator_core::agy` decodes.

use codator_cli::status_report::new_report;
use codator_core::agy::{self, Cache, Outcome};
use codator_core::cancel::Cancel;
use codator_core::fsutil::Dir;
use codator_core::process::{Bounded, run_bounded};
use codator_core::status::StatusReport;
use codator_ipc::AgyRead;
use serde::Deserialize;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

const DESIGNATION: &str = "codatord-agy.json";
const STATE: &str = "codatord-agy-state.json";
const STATE_TEMP: &str = "codatord-agy-state.json.tmp";
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_EVERY: u64 = 5 * 60;
const REFRESH_FENCE: u64 = 60;
const OFF: &str = "agy reading is off";
const INVALID: &str = "invalid agy designation";
const NOT_SAVED: &str = "agy reading not saved";

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Once,
    Poll,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Designation {
    mode: Mode,
    agy: PathBuf,
    home: PathBuf,
}

pub struct Agy {
    dir: Dir,
    /// Each read runs in a new private directory `<work>-<pid>-<n>`, removed afterwards.
    work: PathBuf,
    reads: AtomicU64,
    /// The latest reading could not be saved.
    unsaved: AtomicBool,
    designation: Result<Designation, &'static str>,
    cache: Mutex<Cache>,
    reading: Mutex<Schedule>,
    cancel: Cancel,
}

/// `poll` timing, held while a read runs. `next: None` holds reads until a refresh.
struct Schedule {
    next: Option<Instant>,
    refreshed: Option<Instant>,
}

impl Schedule {
    /// `poll` timing from the saved reading: a verification hold stays held, the next read is
    /// due one interval after the last, and a refresh fence still applies.
    fn restore(cache: &Cache) -> Self {
        let now = Instant::now();
        let ago = |at: &Option<String>| {
            let at = at.as_deref().and_then(agy::parse_time)?;
            Some(SystemTime::now().duration_since(at).unwrap_or_default())
        };
        let cancelled = (cache.agy_check.as_ref()).is_some_and(|check| check.exit == "cancelled");
        let next = match ago(&cache.read_at) {
            // The last read was cancelled (plan 2.6): read at start, even in a hold.
            _ if cancelled => Some(now),
            _ if cache.verify() => None,
            Some(ago) => Some(now + seconds(POLL_EVERY).saturating_sub(ago)),
            None => Some(now),
        };
        let refreshed = ago(&cache.refreshed_at).and_then(|ago| now.checked_sub(ago));
        Self { next, refreshed }
    }
}

/// Seconds as a duration; debug builds may scale them down for the daemon tests.
fn seconds(seconds: u64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CODATOR_TEST_AGY_SECOND_MS")
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
    {
        return Duration::from_millis(seconds * ms);
    }
    Duration::from_secs(seconds)
}

impl Agy {
    /// Read the designation and the saved reading once, at daemon start.
    pub fn load(dir: Dir, work: PathBuf, cancel: Cancel) -> Self {
        let designation = match dir.read_private_limited(DESIGNATION, 0o600, 64 << 10) {
            Ok(None) => Err(OFF),
            Ok(Some(bytes)) => serde_json::from_slice::<Designation>(&bytes)
                .ok()
                .filter(|it| it.agy.is_absolute() && it.home.is_absolute())
                .ok_or(INVALID),
            Err(_) => Err(INVALID),
        }
        .and_then(|it| {
            if it.mode == Mode::Off {
                Err(OFF)
            } else {
                Ok(it)
            }
        });
        // An unreadable state counts as a spent attempt, so it can never cause a second read.
        let now = agy::timestamp(SystemTime::now());
        let spent = |cache| Cache {
            once_attempted_at: Some(now.clone()),
            ..cache
        };
        let cache = match designation.as_ref().ok().map(|designation| {
            let state = dir.read_private_limited(STATE, 0o600, codator_ipc::MAX_FRAME);
            (designation.mode, state)
        }) {
            None | Some((_, Ok(None))) => Cache::default(),
            Some((mode, Ok(Some(bytes)))) => match serde_json::from_slice::<Cache>(&bytes) {
                // A saved `once` record always holds its attempt. Only a `poll` record, with a
                // reading and an explicit null attempt, may lack it; any other is damaged.
                Ok(cache)
                    if mode == Mode::Once
                        && cache.once_attempted_at.is_none()
                        && !(cache.agy_check.is_some()
                            && serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(
                                |record| {
                                    record.get("once_attempted_at")
                                        == Some(&serde_json::Value::Null)
                                },
                            )) =>
                {
                    spent(cache)
                }
                Ok(cache) => cache,
                Err(_) => spent(Cache::default()),
            },
            Some((_, Err(_))) => spent(Cache::default()),
        };
        let reading = Mutex::new(Schedule::restore(&cache));
        Self {
            dir,
            work,
            reads: AtomicU64::new(0),
            unsaved: AtomicBool::new(false),
            designation,
            cache: Mutex::new(cache),
            reading,
            cancel,
        }
    }

    /// The agy panel; `None` when a read was cancelled because the daemon is stopping.
    pub fn status(&self, read: AgyRead) -> Option<StatusReport> {
        let mut report = new_report(None);
        let designation = match &self.designation {
            Ok(designation) => designation,
            Err(reason) => {
                report
                    .providers
                    .push(agy::provider("unavailable", Some(reason)));
                return Some(report);
            }
        };
        let mut schedule = (read != AgyRead::Cached).then(|| self.reading.lock().unwrap());
        if let Some(schedule) = &mut schedule
            && self.due(designation.mode, read, schedule)
        {
            match self.read(designation) {
                Outcome::Cancelled => return None,
                Outcome::Verify => schedule.next = None,
                _ => schedule.next = Some(Instant::now() + seconds(POLL_EVERY)),
            }
        }
        drop(schedule);
        let cache = self.cache.lock().unwrap();
        let idle = match cache.once_attempted_at {
            Some(_) => "single read used",
            None => "no reading yet",
        };
        let unsaved = self.unsaved.load(Ordering::Relaxed).then_some(NOT_SAVED);
        report.providers.push(agy::provider("ok", unsaved));
        report.accounts = cache.rows(SystemTime::now(), idle);
        report.agy_check = cache.agy_check.clone();
        Some(report)
    }

    pub fn polling(&self) -> bool {
        self.designation
            .as_ref()
            .is_ok_and(|designation| designation.mode == Mode::Poll)
    }

    /// The background reader of `poll` mode: a read whenever one is due.
    pub fn poll(&self) {
        while !self.cancel.is_cancelled() {
            let _ = self.status(AgyRead::Read);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Whether this request may run agy now; `once` spends its one attempt here, on disk first.
    fn due(&self, mode: Mode, read: AgyRead, schedule: &mut Schedule) -> bool {
        let now = Instant::now();
        match (mode, read) {
            (Mode::Once, AgyRead::Read) => {
                let mut cache = self.cache.lock().unwrap();
                if cache.once_attempted_at.is_some() {
                    return false;
                }
                cache.once_attempted_at = Some(agy::timestamp(SystemTime::now()));
                self.saved(self.save(&cache))
            }
            (Mode::Poll, AgyRead::Read) => schedule.next.is_some_and(|at| now >= at),
            (Mode::Poll, AgyRead::Refresh) => {
                let fenced = schedule
                    .refreshed
                    .is_some_and(|at| now < at + seconds(REFRESH_FENCE));
                if fenced {
                    return false;
                }
                // The admission is on disk before agy starts, so a kill cannot reopen the fence.
                // If it cannot be saved, agy does not run and the fence stays open.
                let mut cache = self.cache.lock().unwrap();
                let previous = cache.refreshed_at.replace(agy::precise(SystemTime::now()));
                if !self.saved(self.save(&cache)) {
                    cache.refreshed_at = previous;
                    return false;
                }
                schedule.refreshed = Some(now);
                true
            }
            _ => false,
        }
    }

    fn read(&self, designation: &Designation) -> Outcome {
        // A new private empty working directory, or no read at all.
        let n = self.reads.fetch_add(1, Ordering::Relaxed);
        let work = format!("{}-{}-{n}", self.work.display(), std::process::id());
        let (outcome, check) = match std::fs::DirBuilder::new().mode(0o700).create(&work) {
            Ok(()) => {
                let mut command = Command::new(&designation.agy);
                command
                    .args(["usage", "--json"])
                    .env_clear()
                    .env("HOME", &designation.home)
                    .env("PATH", "/usr/bin:/bin")
                    .env("LANG", "C.UTF-8")
                    .current_dir(&work);
                let run = run_bounded(command, READ_TIMEOUT, &self.cancel);
                let _ = std::fs::remove_dir_all(&work);
                agy::decode(&run)
            }
            Err(_) => (
                Outcome::Failed(agy::FAILED),
                agy::decode(&Bounded::SpawnFailed).1,
            ),
        };
        let classes = serde_json::to_string(&check).unwrap_or_default();
        eprintln!("codatord: agy read {classes}");
        let mut cache = self.cache.lock().unwrap();
        cache.record(outcome.clone(), check, SystemTime::now());
        let saved = self.save(&cache);
        self.unsaved.store(!saved, Ordering::Relaxed);
        outcome
    }

    /// Record whether a save before a read worked, so the reply carries the write error.
    fn saved(&self, saved: bool) -> bool {
        self.unsaved.store(!saved, Ordering::Relaxed);
        saved
    }

    fn save(&self, cache: &Cache) -> bool {
        serde_json::to_vec(cache).is_ok_and(|bytes| {
            self.dir
                .replace_private(STATE, STATE_TEMP, &bytes, 0o600)
                .is_ok()
        })
    }
}
