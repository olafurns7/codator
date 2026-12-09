//! Read-only agy quota view (COD-12): decode one `agy usage --json` reply into fixed labels,
//! percentages and diagnostic classes. No name, id or other text from agy's reply is kept.

use crate::process::Bounded;
use crate::status::{StatusAccount, StatusProvider, StatusWindow, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};
use time::{OffsetDateTime, format_description::well_known::Rfc3339, macros::format_description};

pub const VERIFY_PHRASE: &str = "Verify your account";
pub const VERIFY: &str = "agy asks to verify the account";
pub const FAILED: &str = "agy read failed";
pub const NOT_FOUND: &str = "agy not found at configured path";
pub const NOT_UNDERSTOOD: &str = "agy reply not understood";
pub const UNRECOGNISED: &str = "unrecognised agy status";
pub const UNREADABLE: &str = "agy limit not readable";
const SUCCESS: &[&str] = &["SUCCESS", "OK", "COMPLETED", "DONE"];
const CURRENT_FOR: Duration = Duration::from_secs(6 * 60);

/// What one read produced. `Usable` groups are the trusted reading.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Cancelled,
    Failed(&'static str),
    Verify,
    Layout(&'static str),
    Usable(Vec<Group>),
}

/// One model group; `windows: None` means agy reported a limit Codator cannot read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub label: String,
    pub windows: Option<Vec<Window>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub label: String,
    pub fraction: f64,
    pub resets_at: Option<Timestamp>,
}

/// Fixed diagnostic classes from one reply (plan §2.11).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgyCheck {
    pub exit: String,
    pub json: String,
    pub status_word: String,
    pub num_turns: String,
    pub total_tokens: String,
    pub conversation_id: String,
    pub counts: BTreeMap<String, u32>,
    pub poll_evidence: String,
    pub evidence_reasons: Vec<String>,
}

/// The saved reading, in `<store>/codatord-agy-state.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cache {
    pub once_attempted_at: Option<Timestamp>,
    pub observed_at: Option<Timestamp>,
    pub groups: Vec<Group>,
    /// The fixed reason of the latest read when it failed after (or without) `groups`.
    pub failure: Option<String>,
    pub failed_at: Option<Timestamp>,
    pub agy_check: Option<AgyCheck>,
    /// When the latest read finished and the latest refresh was allowed, so `poll` timing
    /// survives a restart.
    pub read_at: Option<Timestamp>,
    pub refreshed_at: Option<Timestamp>,
}

pub fn decode(run: &Bounded) -> (Outcome, AgyCheck) {
    let mut check = AgyCheck {
        exit: "zero".into(),
        json: "invalid".into(),
        status_word: "missing".into(),
        num_turns: "missing".into(),
        total_tokens: "missing".into(),
        conversation_id: "missing".into(),
        counts: BTreeMap::new(),
        poll_evidence: String::new(),
        evidence_reasons: Vec::new(),
    };
    let (code, stdout, stderr) = match run {
        Bounded::Exited {
            code,
            stdout,
            stderr,
        } => (*code, stdout.as_slice(), stderr.as_slice()),
        other => {
            let (exit, outcome) = match other {
                Bounded::Cancelled => ("cancelled", Outcome::Cancelled),
                Bounded::TimedOut => ("timeout", Outcome::Failed(FAILED)),
                Bounded::Overflow => ("overflow", Outcome::Failed(FAILED)),
                _ => ("spawn_failed", Outcome::Failed(NOT_FOUND)),
            };
            check.exit = exit.into();
            evidence(&mut check, 0);
            return (outcome, check);
        }
    };
    if code != Some(0) {
        check.exit = "nonzero".into();
    }
    let parsed = serde_json::from_slice::<Value>(stdout).ok();
    if parsed.is_some() {
        check.json = "valid".into();
    }
    let envelope = parsed.filter(Value::is_object);
    let groups = envelope.as_ref().and_then(|value| {
        classify(value, &mut check);
        groups(value, &mut check)
    });
    let verify = |text: &[u8]| String::from_utf8_lossy(text).contains(VERIFY_PHRASE);
    let outcome = if code != Some(0) {
        if verify(stderr) {
            Outcome::Verify
        } else {
            Outcome::Failed(FAILED)
        }
    } else if envelope.is_none() {
        Outcome::Layout(NOT_UNDERSTOOD)
    } else if check.status_word == "error" {
        let error = envelope.as_ref().map(|value| value["error"].to_string());
        if error.is_some_and(|error| verify(error.as_bytes())) {
            Outcome::Verify
        } else {
            Outcome::Failed(FAILED)
        }
    } else if check.status_word != "success" {
        Outcome::Layout(UNRECOGNISED)
    } else if let Some(groups) = groups {
        Outcome::Usable(groups)
    } else {
        Outcome::Layout(NOT_UNDERSTOOD)
    };
    let trusted = match &outcome {
        Outcome::Usable(groups) => groups.iter().filter(|g| g.windows.is_some()).count(),
        _ => 0,
    };
    evidence(&mut check, trusted);
    (outcome, check)
}

fn classify(envelope: &Value, check: &mut AgyCheck) {
    check.status_word = match envelope.get("status") {
        None | Some(Value::Null) => "missing",
        Some(Value::String(word)) if SUCCESS.contains(&word.to_uppercase().as_str()) => "success",
        Some(Value::String(word)) if word.eq_ignore_ascii_case("ERROR") => "error",
        Some(_) => "other",
    }
    .into();
    let counter = |value: Option<&Value>| match value {
        None | Some(Value::Null) => "missing",
        Some(value) => match value.as_f64() {
            Some(0.0) => "zero",
            Some(n) if n.is_finite() => "nonzero",
            _ => "invalid",
        },
    };
    check.num_turns = counter(envelope.get("num_turns")).into();
    check.total_tokens = counter(envelope.pointer("/usage/total_tokens")).into();
    check.conversation_id = match envelope.get("conversation_id") {
        None | Some(Value::Null) => "missing",
        Some(Value::String(id)) if id.is_empty() => "empty",
        Some(_) => "nonempty",
    }
    .into();
}

fn evidence(check: &mut AgyCheck, trusted: usize) {
    let reasons = [
        (check.exit != "zero", "exit not zero"),
        (check.json != "valid", "json not valid"),
        (check.status_word != "success", "status not a success word"),
        (check.num_turns != "zero", "num_turns not zero"),
        (check.total_tokens != "zero", "total_tokens not zero"),
        (
            check.conversation_id != "empty",
            "conversation_id not empty",
        ),
        (trusted == 0, "no trusted group"),
    ];
    check.evidence_reasons = reasons
        .into_iter()
        .filter(|(failed, _)| *failed)
        .map(|(_, reason)| reason.into())
        .collect();
    check.poll_evidence = if check.evidence_reasons.is_empty() {
        "eligible"
    } else {
        "inconclusive"
    }
    .into();
}

fn groups(envelope: &Value, check: &mut AgyCheck) -> Option<Vec<Group>> {
    let groups = envelope.pointer("/command/data/groups")?.as_array()?;
    let mut count = |key: &str| *check.counts.entry(key.into()).or_default() += 1;
    let mut names = Labels::default();
    let groups: Vec<_> = groups
        .iter()
        .map(|group| {
            let class = group_class(&text(group, "name"));
            count("groups");
            count(&format!("group_{class}"));
            let buckets = group.get("buckets").and_then(Value::as_array);
            let mut readable = buckets.is_some_and(|buckets| !buckets.is_empty());
            let (mut labels, mut limits, mut windows) = (Labels::default(), 0, Vec::new());
            for bucket in buckets.into_iter().flatten() {
                let class = bucket_class(&text(bucket, "name"), &text(bucket, "window"));
                count("buckets");
                count(&format!("bucket_{}", class.unwrap_or("other")));
                let label = labels.take(&class.map_or_else(
                    || {
                        limits += 1;
                        format!("limit-{limits}")
                    },
                    str::to_owned,
                ));
                let fraction = bucket
                    .get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite() && (0.0..=1.0).contains(f));
                count(fraction.map_or("fraction_invalid", |_| "fraction_valid"));
                if bucket.get("remaining_amount").is_some() {
                    count("amount_present");
                }
                count(match bucket.get("window") {
                    Some(window) if !window.is_null() => "window_present",
                    _ => "window_missing",
                });
                let reset = bucket.get("reset_time").filter(|value| !value.is_null());
                let at = reset.and_then(Value::as_str).and_then(parse_time);
                count(match (reset, at) {
                    (None, _) => "reset_missing",
                    (_, Some(_)) => "reset_rfc3339",
                    _ => "reset_other",
                });
                match fraction {
                    Some(fraction) => windows.push(Window {
                        label,
                        fraction,
                        resets_at: at.map(precise),
                    }),
                    None => readable = false,
                }
            }
            Group {
                label: names.take(class),
                windows: readable.then_some(windows),
            }
        })
        .collect();
    (!groups.is_empty()).then_some(groups)
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_lowercase()
}

pub fn group_class(name: &str) -> &'static str {
    let name = name.to_lowercase();
    if name.contains("gemini") {
        "gemini"
    } else if ["claude", "anthropic", "partner"]
        .iter()
        .any(|word| name.contains(word))
    {
        "partner"
    } else {
        "other"
    }
}

pub fn bucket_class(name: &str, window: &str) -> Option<&'static str> {
    let has = |word: &str| name.contains(word) || window.contains(word);
    if has("week") {
        Some("weekly")
    } else if has("5-hour") || has("5 hour") || has("5h") {
        Some("5h")
    } else {
        None
    }
}

#[derive(Default)]
struct Labels(HashMap<String, u32>);

impl Labels {
    fn take(&mut self, base: &str) -> String {
        let seen = self.0.entry(base.into()).or_default();
        *seen += 1;
        match *seen {
            1 => base.into(),
            n => format!("{base}-{n}"),
        }
    }
}

impl Cache {
    /// Record a finished read; a cancelled read keeps only its diagnostic classes.
    pub fn record(&mut self, outcome: Outcome, check: AgyCheck, now: SystemTime) {
        self.agy_check = Some(check);
        // A cancelled read leaves no read time, so `poll` retries it at the next start.
        self.read_at = (outcome != Outcome::Cancelled).then(|| precise(now));
        let failure = match outcome {
            Outcome::Cancelled => return,
            Outcome::Usable(groups) => {
                self.groups = groups;
                self.observed_at = Some(timestamp(now));
                self.failure = None;
                self.failed_at = None;
                return;
            }
            Outcome::Verify => VERIFY,
            Outcome::Failed(reason) | Outcome::Layout(reason) => reason,
        };
        self.failure = Some(failure.into());
        // Staleness starts at the first failure after the last usable read.
        self.failed_at.get_or_insert_with(|| timestamp(now));
    }

    pub fn verify(&self) -> bool {
        self.failure.as_deref() == Some(VERIFY)
    }

    /// Rows at `now`; `idle` is the reason shown when no read has finished.
    pub fn rows(&self, now: SystemTime, idle: &str) -> Vec<StatusAccount> {
        let observed = self.observed_at.as_deref().and_then(parse_time);
        let (Some(observed), false) = (observed, self.groups.is_empty()) else {
            return vec![row("agy", Some(self.failure.as_deref().unwrap_or(idle)))];
        };
        let failed_at = self.failed_at.as_deref().and_then(parse_time);
        let prefix = if self.verify() {
            "agy asks to verify the account; "
        } else {
            ""
        };
        self.groups
            .iter()
            .map(|group| {
                let mut row = row(&group.label, None);
                row.observed_at = self.observed_at.clone();
                let Some(windows) = &group.windows else {
                    row.reason = Some(if self.verify() { VERIFY } else { UNREADABLE }.into());
                    return row;
                };
                let windows: Vec<_> = windows.iter().map(status_window).collect();
                let until = windows
                    .iter()
                    .filter_map(|window| window.reset_for_state)
                    .fold(observed + CURRENT_FOR, SystemTime::min);
                let stale = match failed_at.filter(|_| self.failure.is_some()) {
                    Some(failed) => Some(failed.min(until)),
                    None => (now >= until).then_some(until),
                };
                if let Some(since) = stale {
                    row.reason = Some(format!("{prefix}stale since {}", hhmm(since)));
                    row.last_good_windows = windows;
                    for window in &mut row.last_good_windows {
                        window.stale_display = true;
                    }
                    return row;
                }
                let exhausted: Vec<_> = windows.iter().filter(|w| w.exhausted).collect();
                row.state = if exhausted.is_empty() {
                    "available"
                } else {
                    "exhausted"
                };
                row.headroom_percent = windows
                    .iter()
                    .filter_map(|window| window.remaining_percent)
                    .reduce(f64::min);
                if exhausted
                    .iter()
                    .all(|window| window.reset_for_state.is_some())
                {
                    let latest = exhausted.iter().filter_map(|w| w.reset_for_state).max();
                    row.available_at = latest.map(rounded_up);
                }
                row.windows = windows;
                row
            })
            .collect()
    }
}

pub fn provider(status: &'static str, error: Option<&str>) -> StatusProvider {
    StatusProvider {
        provider: "agy",
        status,
        error: error.map(str::to_owned),
    }
}

fn status_window(window: &Window) -> StatusWindow {
    let remaining = window.fraction * 100.0;
    let reset = window.resets_at.as_deref().and_then(parse_time);
    StatusWindow {
        label: window.label.clone(),
        used_percent: Some(100.0 - remaining),
        remaining_percent: Some(remaining),
        exhausted: window.fraction == 0.0,
        resets_at: reset.map(rounded_up),
        unavailable: None,
        stale_display: false,
        reset_for_state: reset,
        claude_scope: String::new(),
    }
}

fn row(account: &str, reason: Option<&str>) -> StatusAccount {
    StatusAccount {
        provider: "agy",
        account: account.into(),
        state: "unknown",
        auth_status: "unknown",
        reason: reason.map(str::to_owned),
        ..StatusAccount::default()
    }
}

pub fn timestamp(at: SystemTime) -> Timestamp {
    let at = OffsetDateTime::from(at);
    let at = at.replace_nanosecond(0).unwrap_or(at);
    at.format(&Rfc3339).unwrap_or_default()
}

/// Full precision, for a saved reset that state decisions compare against.
pub fn precise(at: SystemTime) -> Timestamp {
    OffsetDateTime::from(at)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Whole seconds, never earlier than `at`.
fn rounded_up(at: SystemTime) -> Timestamp {
    let whole = OffsetDateTime::from(at).nanosecond() == 0;
    timestamp(at + Duration::from_nanos(if whole { 0 } else { 999_999_999 }))
}

pub fn parse_time(text: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok().map(Into::into)
}

fn hhmm(at: SystemTime) -> String {
    let format = format_description!("[hour]:[minute]Z");
    OffsetDateTime::from(at).format(&format).unwrap_or_default()
}
