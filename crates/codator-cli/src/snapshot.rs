use crate::status_report::timestamp;
use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::state::{AuthStatus, Loaded, StateIo, StateV2};
use codator_core::status::{StatusAccount, StatusWindow};
use codator_core::store::{LockError, Store};
use codator_provider_claude as claude;
use codator_provider_codex as codex;
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

const VERSION: u32 = 1;
const FRESHNESS: Duration = Duration::from_secs(300);
const CLOCK_TOLERANCE: Duration = Duration::from_secs(120);
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;
const STATE_KEY: &str = "imported_snapshot";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    schema_version: u32,
    accounts: Vec<Row>,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    email: String,
    // Codex app-server's account/read returns email but no organization UUID.
    org_uuid: Option<String>,
}

impl Identity {
    fn valid(&self, provider: Provider) -> bool {
        let clean = |text: &str| {
            !text.is_empty() && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        };
        clean(&self.email)
            && self.email.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !domain.is_empty() && !domain.contains('@')
            })
            && match provider {
                Provider::Claude => self.org_uuid.as_deref().is_some_and(clean),
                Provider::Codex => self.org_uuid.is_none(),
            }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Row {
    provider: String,
    identity: Identity,
    observed_at: String,
    resets_at: Option<String>,
    windows: Vec<Window>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Window {
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<claude::SnapshotWindowKind>,
    used_percent: f64,
    resets_at: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Imported {
    row: Row,
    fresh_until: String,
}

fn state_time(at: SystemTime) -> String {
    OffsetDateTime::from(at)
        .format(&Rfc3339)
        .expect("snapshot timestamp")
}

fn parse_time(at: &str) -> Option<SystemTime> {
    let utc = OffsetDateTime::parse(at, &Rfc3339)
        .ok()?
        .checked_to_offset(UtcOffset::UTC)?;
    (utc.year() >= 0).then(|| utc.into())
}

fn optional_time(at: Option<&str>) -> Result<Option<SystemTime>, &'static str> {
    at.map(|at| parse_time(at).ok_or("invalid timestamp"))
        .transpose()
}

impl Row {
    fn new(
        provider: Provider,
        identity: Identity,
        observed: SystemTime,
        windows: Vec<Window>,
    ) -> Self {
        Self {
            provider: provider.as_str().into(),
            identity,
            observed_at: state_time(observed),
            resets_at: windows
                .iter()
                .filter_map(|window| parse_time(window.resets_at.as_deref()?))
                .min()
                .map(state_time),
            windows,
        }
    }

    fn validate(&self, now: SystemTime) -> Result<SystemTime, &'static str> {
        let observed = parse_time(&self.observed_at).ok_or("invalid observation time")?;
        if observed > now + CLOCK_TOLERANCE || self.windows.is_empty() {
            return Err("unusable observation");
        }
        let mut earliest = None;
        for window in &self.windows {
            if !(0.0..=100.0).contains(&window.used_percent) {
                return Err("invalid window utilization");
            }
            if let Some(reset) = optional_time(window.resets_at.as_deref())? {
                if reset <= observed {
                    return Err("window reset precedes the observation");
                }
                earliest = Some(earliest.map_or(reset, |at: SystemTime| at.min(reset)));
            }
        }
        if optional_time(self.resets_at.as_deref())? != earliest {
            return Err("incorrect earliest reset");
        }
        if self.provider == Provider::Claude.as_str() {
            let windows = self
                .windows
                .iter()
                .map(|window| {
                    Some(claude::SnapshotWindow {
                        kind: window.kind?,
                        used_percent: window.used_percent,
                        resets_at: window.resets_at.as_deref().and_then(parse_time),
                    })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("Claude windows need a usage kind")?;
            if !claude::snapshot_windows_usable(windows, observed) {
                return Err("incomplete or unusable Claude windows");
            }
        } else if self.windows.iter().any(|window| window.kind.is_some()) {
            return Err("unexpected Claude window kind");
        }
        Ok(observed)
    }

    fn deadline(&self, observed: SystemTime, hold: Option<Duration>) -> SystemTime {
        let max = observed + hold.unwrap_or(FRESHNESS).min(FRESHNESS);
        parse_time(self.resets_at.as_deref().unwrap_or_default())
            .map_or(max, |reset| max.min(reset))
    }
}

fn identity(store: &Store, account: &Account, cancel: &Cancel) -> Option<Identity> {
    let identity = match account.provider {
        Provider::Claude => {
            let identity = claude::identity(store, account);
            Identity {
                email: identity.email?,
                org_uuid: identity.org_uuid,
            }
        }
        Provider::Codex => {
            if store.native_dir(account).ok()?.path() != account.native_dir {
                return None;
            }
            let (email, _) = codex::snapshot_account(account, false, cancel)?;
            Identity {
                email,
                org_uuid: None,
            }
        }
    };
    identity.valid(account.provider).then_some(identity)
}

fn enrolled(store: &Store, provider: Provider) -> Result<impl Iterator<Item = Account>, String> {
    Ok(store
        .accounts(provider)
        .map_err(|_| format!("cannot list enrolled {provider} accounts"))?
        .into_iter()
        .filter_map(|entry| entry.account.ok()))
}

fn guarded(file: &StateV2, now: SystemTime) -> Option<&'static str> {
    if file
        .auth
        .as_ref()
        .is_some_and(|auth| auth.status != AuthStatus::Ok || auth.pending_refresh_fp.is_some())
        || file
            .probe
            .as_ref()
            .is_some_and(|probe| probe["outcome"] == "auth")
    {
        return Some("rejected:auth_guard");
    }
    if file.probe.as_ref().is_some_and(|probe| {
        probe["outcome"] == "reserved"
            && probe["next_probe_at"]
                .as_str()
                .and_then(parse_time)
                .is_none_or(|until| now < until)
    }) {
        return Some("skipped:reserved");
    }
    None
}

fn read_imported(file: &StateV2, identity: &Identity) -> Option<Imported> {
    let imported: Imported = serde_json::from_value(file.extra.get(STATE_KEY)?.clone()).ok()?;
    (imported.row.identity == *identity && imported.row.provider == file.provider)
        .then_some(imported)
}

impl Imported {
    fn fresh_observation_time(&self, now: SystemTime) -> Option<SystemTime> {
        let observed = self.row.validate(now).ok()?;
        let until = parse_time(&self.fresh_until)?;
        (observed <= now && now < until.min(self.row.deadline(observed, None))).then_some(observed)
    }
}

fn export_row(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    cancel: &Cancel,
) -> Option<Row> {
    let file = match state.load(account).ok()? {
        Loaded::Valid(file) => file,
        Loaded::Missing => StateV2::new(account.provider),
        Loaded::Invalid => return None,
    };
    let now = SystemTime::now();
    if guarded(&file, now).is_some() {
        return None;
    }
    let (identity, local) = match account.provider {
        Provider::Claude => {
            let identity = identity(store, account, cancel)?;
            let local = claude::snapshot_windows(&file, now).map(|(observed, windows)| {
                let windows = windows
                    .into_iter()
                    .map(|window| Window {
                        kind: Some(window.kind),
                        used_percent: window.used_percent,
                        resets_at: window.resets_at.map(state_time),
                    })
                    .collect();
                Row::new(account.provider, identity.clone(), observed, windows)
            });
            (identity, local)
        }
        Provider::Codex => {
            let (email, live) = codex::snapshot_account(account, true, cancel)?;
            let identity = Identity {
                email,
                org_uuid: None,
            };
            let local = live.map(|live| {
                Row::new(
                    account.provider,
                    identity.clone(),
                    live.observed_at,
                    live.windows
                        .into_iter()
                        .map(|(used_percent, reset)| Window {
                            kind: None,
                            used_percent,
                            resets_at: reset.map(state_time),
                        })
                        .collect(),
                )
            });
            (identity, local)
        }
    };
    let now = SystemTime::now();
    let local = local.and_then(|local| Some((local.validate(now).ok()?, local)));
    let imported = read_imported(&file, &identity)
        .and_then(|imported| Some((imported.fresh_observation_time(now)?, imported.row)));
    if !identity.valid(account.provider) {
        return None;
    }
    local
        .into_iter()
        .chain(imported)
        .max_by_key(|(at, _)| *at)
        .map(|(_, row)| row)
}

pub fn export(store: &Store, out: &mut dyn Write, cancel: &Cancel) -> Result<(), String> {
    let state = store.state_io();
    let mut accounts = Vec::new();
    for provider in Provider::ALL {
        for account in enrolled(store, provider)? {
            check_cancel(cancel)?;
            let Ok(_lock) = store.lock(provider, &account.name) else {
                continue;
            };
            accounts.extend(export_row(store, &state, &account, cancel));
        }
    }
    check_cancel(cancel)?;
    let envelope = Envelope {
        schema_version: VERSION,
        accounts,
    };
    serde_json::to_writer_pretty(&mut *out, &envelope).map_err(|err| err.to_string())?;
    writeln!(out).map_err(|err| err.to_string())
}

pub fn import(
    path: &Path,
    hold: Option<Duration>,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let bytes = read_snapshot(path)?;
    let payload: Envelope = serde_json::from_slice(&bytes).map_err(|_| "invalid snapshot JSON")?;
    if payload.schema_version != VERSION {
        return Err("unsupported snapshot schema_version".into());
    }
    let now = SystemTime::now();
    let mut identities = HashSet::new();
    let rows = payload
        .accounts
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let invalid = |reason| format!("invalid snapshot row {} ({reason})", index + 1);
            let provider =
                Provider::parse(&row.provider).ok_or_else(|| invalid("unknown provider"))?;
            if !row.identity.valid(provider) {
                return Err(invalid("invalid identity"));
            }
            let observed = row.validate(now).map_err(invalid)?;
            if !identities.insert((provider, row.identity.clone())) {
                return Err(invalid("duplicate identity"));
            }
            Ok((provider, row, observed))
        })
        .collect::<Result<Vec<_>, String>>()?;

    check_cancel(cancel)?;
    let store = Store::from_env()?;
    let mut counts = BTreeMap::from([("imported", 0)]);
    let mut local = HashMap::<_, Vec<Account>>::new();
    for provider in Provider::ALL {
        if rows.iter().any(|(wanted, _, _)| *wanted == provider) {
            for account in enrolled(&store, provider)? {
                check_cancel(cancel)?;
                let _lock = if provider == Provider::Codex {
                    match store.lock(provider, &account.name) {
                        Ok(lock) => Some(lock),
                        Err(LockError::Busy) => {
                            *counts.entry("skipped:busy").or_default() += 1;
                            continue;
                        }
                        Err(LockError::Other(_)) => {
                            *counts.entry("rejected:lock_error").or_default() += 1;
                            continue;
                        }
                    }
                } else {
                    None
                };
                if let Some(identity) = identity(&store, &account, cancel) {
                    local.entry((provider, identity)).or_default().push(account);
                }
            }
        }
    }

    for (provider, row, observed) in rows {
        check_cancel(cancel)?;
        let outcome = match local
            .get(&(provider, row.identity.clone()))
            .map(Vec::as_slice)
        {
            None => "skipped:unknown_identity",
            Some([account]) => import_row(&store, account, row, observed, hold, cancel),
            Some(_) => "rejected:duplicate_identity",
        };
        *counts.entry(outcome).or_default() += 1;
    }
    check_cancel(cancel)?;
    for (outcome, count) in &counts {
        writeln!(out, "{outcome} {count}").map_err(|err| err.to_string())?;
    }
    if counts.contains_key("rejected:state_write") {
        return Err("cannot write imported metrics".into());
    }
    Ok(())
}

fn read_snapshot(path: &Path) -> Result<Vec<u8>, String> {
    let read_error = |err| format!("cannot read snapshot: {err}");
    // O_NONBLOCK lets the descriptor type check reject a FIFO without waiting for a writer.
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|err| read_error(std::io::Error::from(err)))?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() {
        return Err("snapshot must be a regular file".into());
    }
    if metadata.len() > MAX_SNAPSHOT_BYTES {
        return Err("snapshot exceeds 1 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err("snapshot exceeds 1 MiB".into());
    }
    Ok(bytes)
}

fn import_row(
    store: &Store,
    account: &Account,
    row: Row,
    observed: SystemTime,
    hold: Option<Duration>,
    cancel: &Cancel,
) -> &'static str {
    let _lock = match store.lock(account.provider, &account.name) {
        Ok(lock) => lock,
        Err(LockError::Busy) => return "skipped:busy",
        Err(LockError::Other(_)) => return "rejected:lock_error",
    };
    let state = store.state_io();
    let mut file = match state.load(account) {
        Ok(Loaded::Valid(file)) => file,
        Ok(Loaded::Missing) => StateV2::new(account.provider),
        _ => return "rejected:invalid_state",
    };
    if let Some(outcome) = guarded(&file, SystemTime::now()) {
        return outcome;
    }
    let local_observed = match local_observed(&file) {
        Ok(at) => at,
        Err(()) => return "rejected:invalid_state",
    };
    let imported_observed = read_imported(&file, &row.identity)
        .and_then(|imported| parse_time(&imported.row.observed_at));
    if local_observed
        .into_iter()
        .chain(imported_observed)
        .any(|at| at >= observed)
    {
        return "skipped:not_newer";
    }
    // A login could have taken place between indexing the enrolled accounts and taking the lock.
    if identity(store, account, cancel).as_ref() != Some(&row.identity) {
        return "skipped:identity_changed";
    }
    let fresh_until = state_time(row.deadline(observed, hold));
    let imported = Imported { row, fresh_until };
    file.extra.insert(
        STATE_KEY.into(),
        serde_json::to_value(imported).expect("validated snapshot observation"),
    );
    match state.store(account, &file) {
        Ok(()) => "imported",
        Err(_) => "rejected:state_write",
    }
}

fn local_observed(file: &StateV2) -> Result<Option<SystemTime>, ()> {
    match file.probe.as_ref() {
        None => Ok(None),
        Some(probe) if probe.is_object() => match &probe["observed_at"] {
            serde_json::Value::Null => Ok(None),
            raw => raw.as_str().and_then(parse_time).map(Some).ok_or(()),
        },
        _ => Err(()),
    }
}

/// Codex can display imported windows when its live probe has no metrics.
pub(crate) fn show_imported(
    store: &Store,
    account: &Account,
    row: &mut StatusAccount,
    now: SystemTime,
) {
    if account.provider != Provider::Codex
        || row
            .windows
            .iter()
            .any(|window| window.used_percent.is_some())
        || !matches!(row.auth_status, "ok" | "unknown")
    {
        return;
    }
    let Loaded::Valid(file) = store.state_io().load(account).unwrap_or(Loaded::Invalid) else {
        return;
    };
    if guarded(&file, now).is_some() {
        return;
    }
    let Some(email) = row.email.as_ref() else {
        return;
    };
    let identity = Identity {
        email: email.clone(),
        org_uuid: row.org_uuid.clone(),
    };
    let Some(imported) = read_imported(&file, &identity) else {
        return;
    };
    let Some(observed) = imported.fresh_observation_time(now) else {
        return;
    };
    let Ok(local) = local_observed(&file) else {
        return;
    };
    if local.is_some_and(|at| at >= observed) {
        return;
    }
    row.observed_at = Some(timestamp(observed));
    row.windows = imported
        .row
        .windows
        .into_iter()
        .enumerate()
        .map(|(index, window)| StatusWindow {
            label: format!("Imported limit {}", index + 1),
            used_percent: Some(window.used_percent),
            remaining_percent: Some(100.0 - window.used_percent),
            exhausted: window.used_percent == 100.0,
            resets_at: window
                .resets_at
                .as_deref()
                .and_then(parse_time)
                .map(timestamp),
            unavailable: None,
            stale_display: false,
            reset_for_state: None,
            claude_scope: String::new(),
        })
        .collect();
}

fn check_cancel(cancel: &Cancel) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("operation cancelled".into())
    } else {
        Ok(())
    }
}
