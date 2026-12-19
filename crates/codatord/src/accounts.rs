use codator_cli::selection::{automatic_candidate, explicit_candidate, profile, validate_profile};
use codator_cli::status_report::{build_row, empty_row, gather_accounts, new_report, timestamp};
use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::quota::{Candidate, ModelFamily, quota_rank};
use codator_core::status::{ProbeOutcome, StatusReport};
use codator_core::store::{LockError, Store};
use codator_ipc::{Config, LaunchCandidate, Models, Natives, QuotaSummary, account_model};
use codator_provider_claude::{self as claude, v2};
use codator_provider_codex as codex;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

type AccountWork = Arc<Mutex<Work>>;

pub struct Accounts {
    pub store: Store,
    pub config: Config,
    pub cancel: Cancel,
    endpoints: v2::Endpoints,
    natives: Mutex<Natives>,
    work: Mutex<HashMap<(Provider, String), AccountWork>>,
}

#[derive(Default)]
struct Work {
    flight: Option<Arc<Flight>>,
    next_poll: Option<Instant>,
}

struct Flight {
    model: Option<ModelFamily>,
    force: bool,
    codex_context: Option<Natives>,
    result: Mutex<Option<Observation>>,
    finished: Condvar,
}

#[derive(Clone)]
enum Observation {
    Busy,
    LockError(String),
    Unsafe,
    Probed(Box<ProbeOutcome>),
}

impl Accounts {
    pub fn new(store: Store, config: Config, cancel: Cancel) -> Self {
        Self {
            store,
            config,
            cancel,
            endpoints: endpoints(),
            natives: Mutex::default(),
            work: Mutex::default(),
        }
    }

    fn policy(&self, name: &str) -> v2::Policy {
        v2::Policy {
            refresh_enabled: self
                .config
                .claude_refresh
                .iter()
                .any(|account| account == name),
        }
    }

    pub fn recover(&self) {
        for entry in self.store.accounts(Provider::Claude).unwrap_or_default() {
            if self.cancel.is_cancelled() {
                break;
            }
            if let Ok(account) = entry.account
                && let Ok(_lock) = self.store.lock(Provider::Claude, &account.name)
                && self.store.native_dir(&account).is_ok()
                && v2::recover(
                    &self.store,
                    &self.store.state_io(),
                    &account,
                    SystemTime::now(),
                )
                .is_err()
            {
                eprintln!(
                    "codatord: could not recover Claude account {}",
                    account.name
                );
            }
        }
    }

    pub fn prepare(&self, name: &str) -> Result<(), String> {
        let policy = self.policy(name);
        if !policy.refresh_enabled {
            return Ok(());
        }
        let provider = Provider::Claude;
        let account = profile(self.store.accounts(provider)?, provider, name)?;
        let _lock = self
            .store
            .lock(provider, name)
            .map_err(|err| err.to_string())?;
        validate_profile(&self.store, &account)?;
        v2::prepare_launch(
            &self.store,
            &self.store.state_io(),
            &account,
            &policy,
            &v2::UreqHttp,
            &self.endpoints,
            SystemTime::now(),
            &self.cancel,
        )
    }

    pub fn status(
        &self,
        provider: Option<Provider>,
        model: Option<&str>,
        refresh: bool,
        natives: &Natives,
        models: &Models,
    ) -> StatusReport {
        *self.natives.lock().unwrap() = natives.clone();
        let explicit = model.and_then(ModelFamily::for_name);
        let mut report = new_report(explicit);
        for &provider in provider
            .as_ref()
            .map_or(Provider::ALL.as_slice(), std::slice::from_ref)
        {
            let (summary, accounts) = gather_accounts(&self.store, provider);
            report.providers.push(summary);
            for entry in accounts {
                let mut row = empty_row(
                    provider,
                    entry.name,
                    explicit.filter(|_| provider == Provider::Claude),
                );
                if let Ok(account) = entry.account {
                    let model = if provider == Provider::Claude {
                        row.login_expires_at =
                            claude::login_expiry(&self.store, &account, &self.cancel)
                                .map(timestamp);
                        account_model(models, &account.name, model)
                    } else {
                        None
                    };
                    match self
                        .observe(&account, model, refresh, natives, false)
                        .unwrap()
                    {
                        Observation::Busy => row.state = "busy",
                        Observation::LockError(_) => {
                            row.reason = Some("cannot lock profile".into())
                        }
                        Observation::Unsafe => row.reason = Some("unsafe profile directory".into()),
                        Observation::Probed(outcome) => {
                            row = build_row(
                                row,
                                &account,
                                &self.store,
                                *outcome,
                                model,
                                SystemTime::now(),
                            );
                        }
                    }
                } else {
                    row.reason = Some("unsafe profile directory".into());
                }
                report.accounts.push(row);
            }
        }
        report
    }

    pub fn select(
        &self,
        provider: Provider,
        model: Option<ModelFamily>,
        name: Option<&str>,
        exclude: &[String],
        natives: &Natives,
        models: &Models,
    ) -> Result<Vec<LaunchCandidate>, String> {
        *self.natives.lock().unwrap() = natives.clone();
        let accounts = self.store.accounts(provider)?;
        if accounts.is_empty() {
            return Err(format!(
                "no {provider} accounts enrolled; run codator login {provider} NAME"
            ));
        }
        let probe = |account: &Account| {
            let model = (provider == Provider::Claude)
                .then(|| account_model(models, &account.name, model.map(ModelFamily::as_str)))
                .flatten();
            self.observe(account, model, false, natives, false).unwrap()
        };
        if let Some(name) = name {
            if exclude.iter().any(|label| label == name) {
                return Err("account is busy".into());
            }
            let account = profile(accounts, provider, name)?;
            return match probe(&account) {
                Observation::Busy => Err("account is busy".into()),
                Observation::LockError(err) => Err(err),
                Observation::Unsafe => {
                    Err("selected profile has an unsafe native directory".into())
                }
                Observation::Probed(outcome) => explicit_candidate(account, *outcome)
                    .map(|candidate| vec![launch_candidate(candidate)]),
            };
        }
        let mut skipped = Vec::new();
        let mut candidates = Vec::new();
        for entry in accounts {
            if self.cancel.is_cancelled() {
                return Err("operation cancelled".into());
            }
            let name = entry.name;
            if exclude.contains(&name) {
                continue;
            }
            let Ok(account) = entry.account else {
                skipped.push(format!("{name}: unsafe profile"));
                continue;
            };
            match probe(&account) {
                Observation::Busy => skipped.push(format!("{name}: busy")),
                Observation::LockError(_) => skipped.push(format!("{name}: lock failed")),
                Observation::Unsafe => skipped.push(format!("{name}: unsafe profile")),
                Observation::Probed(outcome) => match automatic_candidate(account, *outcome) {
                    Ok(candidate) => candidates.push(candidate),
                    Err(reason) => skipped.push(reason),
                },
            }
        }
        if candidates.is_empty() {
            return Err(format!(
                "no eligible {provider} accounts ({})",
                skipped.join("; ")
            ));
        }
        candidates.sort_by(|a, b| {
            quota_rank(&b.quota)
                .iter()
                .zip(quota_rank(&a.quota))
                .filter_map(|(b, a)| b.partial_cmp(&a))
                .find(|ordering| !ordering.is_eq())
                .unwrap_or_else(|| a.account.name.cmp(&b.account.name))
        });
        Ok(candidates.into_iter().map(launch_candidate).collect())
    }

    /// Register a leader before touching the account flock so local callers can join it. The
    /// registry mutex is released before acquiring the flock and never held during provider work.
    fn observe(
        &self,
        account: &Account,
        model: Option<ModelFamily>,
        force: bool,
        natives: &Natives,
        background: bool,
    ) -> Option<Observation> {
        let work = self
            .work
            .lock()
            .unwrap()
            .entry((account.provider, account.name.clone()))
            .or_default()
            .clone();
        let flight = loop {
            let mut work = work.lock().unwrap();
            if background
                && (work.flight.is_some() || work.next_poll.is_some_and(|at| at > Instant::now()))
            {
                return None;
            }
            if let Some(existing) = &work.flight {
                let existing = existing.clone();
                drop(work);
                let result = existing
                    .finished
                    .wait_while(existing.result.lock().unwrap(), |result| result.is_none())
                    .unwrap();
                if existing.model == model
                    && (!force || existing.force)
                    && existing
                        .codex_context
                        .as_ref()
                        .is_none_or(|context| context == natives)
                {
                    return result.clone();
                }
            } else {
                let flight = Arc::new(Flight {
                    model,
                    force,
                    codex_context: (account.provider == Provider::Codex).then(|| natives.clone()),
                    result: Mutex::new(None),
                    finished: Condvar::new(),
                });
                work.flight = Some(flight.clone());
                break flight;
            }
        };
        let observation = self.probe(account, model, force, natives);
        let mut work = work.lock().unwrap();
        if account.provider == Provider::Claude {
            work.next_poll = Some(Instant::now() + poll_delay(account, &observation));
        }
        *flight.result.lock().unwrap() = Some(observation.clone());
        work.flight = None;
        flight.finished.notify_all();
        Some(observation)
    }

    fn probe(
        &self,
        account: &Account,
        model: Option<ModelFamily>,
        force: bool,
        natives: &Natives,
    ) -> Observation {
        let _lock = match self.store.lock(account.provider, &account.name) {
            Ok(lock) => lock,
            Err(LockError::Busy) => return Observation::Busy,
            Err(LockError::Other(err)) => return Observation::LockError(err),
        };
        if self.store.native_dir(account).is_err() {
            return Observation::Unsafe;
        }
        let state = self.store.state_io();
        let outcome = match account.provider {
            Provider::Codex => codex::probe_with_native(
                &self.store,
                &state,
                account,
                force,
                &self.cancel,
                absolute(&natives.codex),
                &natives.base_env,
            ),
            Provider::Claude => v2::observe_with_native(
                &self.store,
                &state,
                account,
                model,
                force,
                &self.policy(&account.name),
                &v2::UreqHttp,
                &self.endpoints,
                SystemTime::now(),
                &self.cancel,
                absolute(&natives.claude),
                &natives.base_env,
            ),
        };
        Observation::Probed(Box::new(outcome))
    }

    pub fn poll(&self) {
        while !self.cancel.is_cancelled() {
            let natives = self.natives.lock().unwrap().clone();
            for entry in self.store.accounts(Provider::Claude).unwrap_or_default() {
                if self.cancel.is_cancelled() {
                    return;
                }
                if let Ok(account) = entry.account {
                    self.observe(&account, None, false, &natives, true);
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn absolute(path: &Option<PathBuf>) -> Option<&std::path::Path> {
    path.as_deref().filter(|path| path.is_absolute())
}

fn launch_candidate(candidate: Candidate) -> LaunchCandidate {
    let quota = candidate.quota;
    LaunchCandidate {
        account: candidate.account.name,
        native_dir: candidate.account.native_dir,
        quota: QuotaSummary {
            known: quota.known,
            on_credits: quota.on_credits,
            headroom_percent: quota.known.then_some(quota.headroom),
        },
    }
}

fn poll_delay(account: &Account, observation: &Observation) -> Duration {
    let Observation::Probed(outcome) = observation else {
        return Duration::from_secs(10);
    };
    let now = SystemTime::now();
    let mut hash = DefaultHasher::new();
    account.name.hash(&mut hash);
    now.hash(&mut hash);
    // 120–140 seconds, with jitter applied before respecting the provider's final deadline.
    let interval = Duration::from_secs(120 + hash.finish() % 21);
    let deadline = outcome
        .details
        .next_probe_at
        .and_then(|at| at.duration_since(now).ok())
        .unwrap_or_default();
    interval.max(deadline)
}

fn endpoints() -> v2::Endpoints {
    let endpoints = v2::Endpoints::production();
    #[cfg(all(feature = "test-endpoints", debug_assertions))]
    let endpoints = v2::Endpoints {
        usage: std::env::var("CODATOR_TEST_USAGE_URL").unwrap_or(endpoints.usage),
        profile: std::env::var("CODATOR_TEST_PROFILE_URL").unwrap_or(endpoints.profile),
        token: std::env::var("CODATOR_TEST_TOKEN_URL").unwrap_or(endpoints.token),
    };
    endpoints
}
