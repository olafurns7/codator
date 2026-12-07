use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use codator_core::quota::ModelFamily;
use codator_core::status::{AccountDetails, StatusKnownExhausted, StatusWindow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::probe_state::{Denial, Outcome, ProbeState, Stamp, fresh};
use crate::timestamp;
use crate::usage::{Bucket, Limits, MAX_WINDOWS, SHARED, Scope, Usage, Window};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LastGood {
    observed_at: Stamp,
    windows: Vec<LastGoodWindow>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct LastGoodWindow {
    label: String,
    used_percent: Option<f64>,
    remaining_percent: Option<f64>,
    exhausted: bool,
    resets_at: Option<String>,
    unavailable: Option<String>,
    stale_display: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl LastGood {
    pub(crate) fn new(observed: SystemTime, windows: Vec<StatusWindow>) -> Self {
        Self {
            observed_at: Stamp(observed),
            windows: windows
                .into_iter()
                .map(|window| LastGoodWindow {
                    label: window.label,
                    used_percent: window.used_percent,
                    remaining_percent: window.remaining_percent,
                    exhausted: window.exhausted,
                    resets_at: window.resets_at,
                    unavailable: window.unavailable,
                    stale_display: true,
                    extra: BTreeMap::new(),
                })
                .collect(),
            extra: BTreeMap::new(),
        }
    }

    pub(crate) fn valid(&self, latest_observation: SystemTime) -> bool {
        self.observed_at.0 <= latest_observation
            && self.windows.len() <= MAX_WINDOWS + 6
            && self.windows.iter().all(LastGoodWindow::valid)
    }

    pub(crate) fn preserve_extensions(&mut self, previous: Option<&Self>) {
        if let Some(previous) = previous {
            self.extra.clone_from(&previous.extra);
            for window in &mut self.windows {
                if let Some(old) = previous
                    .windows
                    .iter()
                    .find(|old| old.label == window.label)
                {
                    window.extra.clone_from(&old.extra);
                }
            }
        }
    }

    fn windows(&self) -> Vec<StatusWindow> {
        self.windows
            .iter()
            .map(|window| StatusWindow {
                label: window.label.clone(),
                used_percent: window.used_percent,
                remaining_percent: window.remaining_percent,
                exhausted: window.exhausted,
                resets_at: window.resets_at.clone(),
                unavailable: window.unavailable.clone(),
                stale_display: true,
                reset_for_state: None,
                claude_scope: String::new(),
            })
            .collect()
    }
}

impl LastGoodWindow {
    fn valid(&self) -> bool {
        let label_ok = self.label == "Current session"
            || self
                .label
                .strip_prefix("Weekly (")
                .and_then(|label| label.strip_suffix(')'))
                .is_some_and(|label| {
                    let numbered = |index: &str| {
                        index
                            .parse::<usize>()
                            .is_ok_and(|n| (1..=MAX_WINDOWS + 2).contains(&n))
                    };
                    if let Some(index) = label.strip_prefix("other reported model ") {
                        return numbered(index);
                    }
                    if let Some((name, index)) = label.split_once(" #") {
                        return Scope::from_label(name) != Scope::Unknown && numbered(index);
                    }
                    matches!(label, "all models" | "OAuth apps")
                        || Scope::from_label(label) != Scope::Unknown
                });
        let reset_ok = self.resets_at.as_ref().is_none_or(|reset| {
            timestamp::parse(reset).is_some_and(|at| timestamp::whole_seconds(at) == *reset)
        });
        let usage_ok = match (
            self.used_percent,
            self.remaining_percent,
            self.unavailable.as_deref(),
        ) {
            (Some(used), Some(remaining), None) => {
                (0.0..=100.0).contains(&used)
                    && (remaining - (100.0 - used)).abs() <= 1e-12
                    && self.exhausted == (used == 100.0)
            }
            (
                None,
                None,
                Some(
                    "not reported"
                    | "malformed utilization"
                    | "malformed reset time"
                    | "window expired"
                    | "reset time unknown",
                ),
            ) => !self.exhausted,
            _ => false,
        };
        label_ok && reset_ok && usage_ok
    }
}

pub(crate) fn details(
    state: &ProbeState,
    now: SystemTime,
    model: Option<ModelFamily>,
) -> AccountDetails {
    let mut details = AccountDetails {
        observed_at: state.observed_at.map(|at| at.0),
        next_probe_at: (state.outcome != Outcome::Auth).then_some(state.next_probe_at.0),
        model,
        ..AccountDetails::default()
    };
    let usage = state
        .snapshot
        .as_ref()
        .and_then(|snapshot| serde_json::from_value::<Usage>(snapshot.clone()).ok());
    let unavailable = if state.outcome == Outcome::Reserved {
        Some("probe reservation is unresolved".into())
    } else if let Some(failure) = state.outcome.failure() {
        if matches!(state.outcome, Outcome::Transport | Outcome::RateLimit)
            && let Some(last_good) = &state.last_good
        {
            details.last_good_windows = last_good.windows();
        }
        Some(format!("last probe failed ({})", failure.as_str()))
    } else if state.observed_at.is_none() || state.snapshot.is_none() {
        Some("snapshot is missing".into())
    } else if !state.observed_at.is_some_and(|at| fresh(at.0, now)) {
        Some("snapshot is stale".into())
    } else if let Some(usage) = &usage {
        if !state.subscription {
            Some("Claude subscription is unverified".into())
        } else if usage.rate_limits_available != Some(true) {
            Some("Claude rate limits are unavailable".into())
        } else {
            details.windows = usage_windows(usage, now);
            None
        }
    } else {
        Some("snapshot is malformed".into())
    };

    let limits = usage.as_ref().and_then(|usage| usage.rate_limits.as_ref());
    details.known_exhausted = state
        .denials
        .iter()
        .filter(|denial| {
            denial.active(now)
                && !details.windows.iter().any(|window| {
                    window.exhausted
                        && window.claude_scope == denial.scope.label()
                        && window.reset_for_state == Some(denial.until.0)
                })
        })
        .map(|denial| status_denial(limits, denial, now))
        .collect();
    details.unavailable = unavailable;
    details
}

fn status_denial(
    limits: Option<&Limits>,
    denial: &Denial,
    now: SystemTime,
) -> StatusKnownExhausted {
    let scope = match denial.scope {
        Scope::All => {
            let matching: Vec<_> = SHARED
                .into_iter()
                .filter(|&bucket| {
                    limits
                        .and_then(|limits| limits.window(bucket))
                        .and_then(|window| window.exhausted_until(now))
                        == Some(denial.until.0)
                })
                .map(Bucket::label)
                .collect();
            if matching.is_empty() {
                "shared Claude quota".into()
            } else {
                matching.join(" / ")
            }
        }
        Scope::Unknown => "Weekly (other reported model)".into(),
        family => format!("Weekly ({})", family.label()),
    };
    StatusKnownExhausted {
        scope,
        until: timestamp::whole_seconds(denial.until.0),
        observed_at: timestamp::whole_seconds(denial.observed_at.0),
        until_for_state: Some(denial.until.0),
        claude_scope: denial.scope.label().into(),
    }
}

pub(crate) fn usage_windows(usage: &Usage, now: SystemTime) -> Vec<StatusWindow> {
    let limits = usage.rate_limits.as_ref();
    let get = |bucket| limits.and_then(|limits| limits.window(bucket));
    let mut windows = vec![
        status_window(
            Bucket::Session.label().into(),
            Scope::All,
            get(Bucket::Session),
            now,
        ),
        status_window(
            Bucket::Weekly.label().into(),
            Scope::All,
            get(Bucket::Weekly),
            now,
        ),
    ];
    if let Some(oauth) = get(Bucket::OAuthApps) {
        windows.push(status_window(
            Bucket::OAuthApps.label().into(),
            Scope::All,
            Some(oauth),
            now,
        ));
    }
    let scoped = [Bucket::Opus, Bucket::Sonnet]
        .into_iter()
        .filter_map(|bucket| get(bucket).map(|window| (bucket.label(), window)))
        .chain(
            limits
                .and_then(|limits| limits.model_scoped.as_ref())
                .into_iter()
                .flatten()
                .map(|window| (window.display_name.as_str(), window)),
        );
    let mut counts = HashMap::new();
    for (name, _) in scoped.clone() {
        *counts.entry(name).or_insert(0) += 1;
    }
    let mut seen = HashMap::new();
    for (name, window) in scoped {
        let scope = Scope::from_label(name);
        let label = if scope == Scope::Unknown {
            let index = seen.entry("unknown").or_insert(0);
            *index += 1;
            format!("other reported model {index}")
        } else if counts[name] > 1 {
            let index = seen.entry(name).or_insert(0);
            *index += 1;
            format!("{name} #{index}")
        } else {
            name.into()
        };
        windows.push(status_window(
            format!("Weekly ({label})"),
            scope,
            Some(window),
            now,
        ));
    }
    if !counts.contains_key("Fable") {
        windows.push(status_window(
            "Weekly (Fable)".into(),
            Scope::Fable,
            None,
            now,
        ));
    }
    windows
}

fn status_window(
    label: String,
    scope: Scope,
    window: Option<&Window>,
    now: SystemTime,
) -> StatusWindow {
    let mut result = StatusWindow {
        label,
        claude_scope: scope.label().into(),
        used_percent: None,
        remaining_percent: None,
        exhausted: false,
        resets_at: None,
        unavailable: None,
        stale_display: false,
        reset_for_state: None,
    };
    result.unavailable = match window {
        None => Some("not reported".into()),
        Some(window) => match window.utilization {
            Some(used) if (0.0..=100.0).contains(&used) => {
                match timestamp::reset(&window.resets_at) {
                    Err(()) => Some("malformed reset time".into()),
                    Ok(reset) => {
                        result.resets_at = reset.map(timestamp::whole_seconds);
                        result.reset_for_state = reset;
                        if reset.is_some_and(|at| at <= now) {
                            Some("window expired".into())
                        } else if reset.is_none() && used > 0.0 {
                            Some("reset time unknown".into())
                        } else {
                            result.used_percent = Some(used);
                            result.remaining_percent = Some(100.0 - used);
                            result.exhausted = used >= 100.0;
                            None
                        }
                    }
                }
            }
            _ => Some("malformed utilization".into()),
        },
    };
    result
}
