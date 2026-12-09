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
use std::time::{Duration, SystemTime};

const DESIGNATION: &str = "codatord-agy.json";
const STATE: &str = "codatord-agy-state.json";
const STATE_TEMP: &str = "codatord-agy-state.json.tmp";
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const OFF: &str = "agy reading is off";
const INVALID: &str = "invalid agy designation";

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Once,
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
    reading: Mutex<()>,
    cancel: Cancel,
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
            reading: Mutex::default(),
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
        let reading = (read != AgyRead::Cached).then(|| self.reading.lock().unwrap());
        if reading.is_some() && self.due(read) && self.read(designation) == Outcome::Cancelled {
            return None;
        }
        drop(reading);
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

    /// Whether this request may run agy now; `once` spends its one attempt here, on disk first.
    fn due(&self, read: AgyRead) -> bool {
        let mut cache = self.cache.lock().unwrap();
        if read != AgyRead::Read || cache.once_attempted_at.is_some() {
            return false;
        }
        cache.once_attempted_at = Some(agy::timestamp(SystemTime::now()));
        self.save(&cache)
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
