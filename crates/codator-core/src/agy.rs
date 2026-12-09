//! Read-only agy quota view (COD-12): decode one `agy usage --json` reply into
//! percentages and diagnostic classes. No name, id or other text from agy's reply is kept.

use crate::process::Bounded;
use crate::status::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::SystemTime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const VERIFY_PHRASE: &str = "Verify your account";
pub const FAILED: &str = "agy read failed";
pub const NOT_FOUND: &str = "agy not found at configured path";
pub const NOT_UNDERSTOOD: &str = "agy reply not understood";
pub const UNRECOGNISED: &str = "unrecognised agy status";
const SUCCESS: &[&str] = &["SUCCESS", "OK", "COMPLETED", "DONE"];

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
    let envelope = serde_json::from_slice::<Value>(stdout)
        .ok()
        .filter(Value::is_object);
    let groups = envelope.as_ref().and_then(|value| {
        check.json = "valid".into();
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
    let groups: Vec<_> = groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            count("groups");
            let buckets = group.get("buckets").and_then(Value::as_array);
            let mut readable = buckets.is_some_and(|buckets| !buckets.is_empty());
            let mut windows = Vec::new();
            for (index, bucket) in buckets.into_iter().flatten().enumerate() {
                count("buckets");
                let label = format!("limit-{}", index + 1);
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
                        resets_at: at.map(timestamp),
                    }),
                    None => readable = false,
                }
            }
            Group {
                label: format!("group-{}", index + 1),
                windows: readable.then_some(windows),
            }
        })
        .collect();
    (!groups.is_empty()).then_some(groups)
}

pub fn timestamp(at: SystemTime) -> Timestamp {
    let at = OffsetDateTime::from(at);
    let at = at.replace_nanosecond(0).unwrap_or(at);
    at.format(&Rfc3339).unwrap_or_default()
}

pub fn parse_time(text: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok().map(Into::into)
}
