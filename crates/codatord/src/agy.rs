//! The read-only agy quota observer (COD-12). It runs only the designated `agy usage --json`,
//! with a fixed environment, and keeps only what `codator_core::agy` decodes.

use codator_cli::status_report::new_report;
use codator_core::agy::{self, Cache, Outcome};
use codator_core::cancel::Cancel;
use codator_core::fsutil::Dir;
use codator_core::process::run_bounded;
use codator_core::status::StatusReport;
use codator_ipc::AgyRead;
use serde::Deserialize;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const DESIGNATION: &str = "codatord-agy.json";
const STATE: &str = "codatord-agy-state.json";
const STATE_TEMP: &str = "codatord-agy-state.json.tmp";
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_EVERY: u64 = 5 * 60;
const REFRESH_FENCE: u64 = 60;
const OFF: &str = "agy reading is off";
const INVALID: &str = "invalid agy designation";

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
    work: PathBuf,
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
        let spent = || Cache {
            once_attempted_at: Some(agy::timestamp(SystemTime::now())),
            ..Cache::default()
        };
        let cache = match designation
            .is_ok()
            .then(|| dir.read_private_limited(STATE, 0o600, codator_ipc::MAX_FRAME))
        {
            None | Some(Ok(None)) => Cache::default(),
            Some(Ok(Some(bytes))) => serde_json::from_slice(&bytes).unwrap_or_else(|_| spent()),
            Some(Err(_)) => spent(),
        };
        Self {
            dir,
            work,
            designation,
            cache: Mutex::new(cache),
            reading: Mutex::new(Schedule {
                next: Some(Instant::now()),
                refreshed: None,
            }),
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
        report.providers.push(agy::provider("ok", None));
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
                self.save(&cache)
            }
            (Mode::Poll, AgyRead::Read) => schedule.next.is_some_and(|at| now >= at),
            (Mode::Poll, AgyRead::Refresh) => {
                let fenced = schedule
                    .refreshed
                    .is_some_and(|at| now < at + seconds(REFRESH_FENCE));
                if !fenced {
                    schedule.refreshed = Some(now);
                }
                !fenced
            }
            _ => false,
        }
    }

    fn read(&self, designation: &Designation) -> Outcome {
        // A private empty working directory; it may exist from an earlier read.
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&self.work);
        let mut command = Command::new(&designation.agy);
        command
            .args(["usage", "--json"])
            .env_clear()
            .env("HOME", &designation.home)
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .current_dir(&self.work);
        let (outcome, check) = agy::decode(&run_bounded(command, READ_TIMEOUT, &self.cancel));
        let classes = serde_json::to_string(&check).unwrap_or_default();
        eprintln!("codatord: agy read {classes}");
        let mut cache = self.cache.lock().unwrap();
        cache.record(outcome.clone(), check, SystemTime::now());
        self.save(&cache);
        outcome
    }

    fn save(&self, cache: &Cache) -> bool {
        serde_json::to_vec(cache).is_ok_and(|bytes| {
            self.dir
                .replace_private(STATE, STATE_TEMP, &bytes, 0o600)
                .is_ok()
        })
    }
}
