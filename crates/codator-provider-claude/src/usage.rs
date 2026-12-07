use std::time::SystemTime;

use codator_core::quota::{ModelFamily, Quota, evaluate_usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::timestamp;

pub(crate) const MAX_FRAME: usize = 1 << 20;
pub(crate) const MAX_WINDOWS: usize = 128;
const MAX_SNAPSHOT: usize = 32 << 10;
pub(crate) const SHARED: [Bucket; 3] = [Bucket::Session, Bucket::Weekly, Bucket::OAuthApps];
pub(crate) const MODEL_CHOICES: [Option<ModelFamily>; 5] = [
    None,
    Some(ModelFamily::Opus),
    Some(ModelFamily::Sonnet),
    Some(ModelFamily::Haiku),
    Some(ModelFamily::Fable),
];

#[derive(Clone, Copy)]
pub(crate) enum Bucket {
    Session,
    Weekly,
    OAuthApps,
    Opus,
    Sonnet,
}

/// Window roles on the snapshot wire. These carry the model and ranking semantics without labels.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotWindowKind {
    Session,
    Weekly,
    #[serde(rename = "oauth_apps")]
    OAuthApps,
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Other,
}

pub struct SnapshotWindow {
    pub kind: SnapshotWindowKind,
    pub used_percent: f64,
    pub resets_at: Option<SystemTime>,
}

impl Bucket {
    const ALL: [Self; 5] = [
        Self::Session,
        Self::Weekly,
        Self::OAuthApps,
        Self::Opus,
        Self::Sonnet,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Session => "five_hour",
            Self::Weekly => "seven_day",
            Self::OAuthApps => "seven_day_oauth_apps",
            Self::Opus => "seven_day_opus",
            Self::Sonnet => "seven_day_sonnet",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Session => "Current session",
            Self::Weekly => "Weekly (all models)",
            Self::OAuthApps => "Weekly (OAuth apps)",
            Self::Opus => "Opus",
            Self::Sonnet => "Sonnet",
        }
    }

    fn rank(self) -> Option<usize> {
        match self {
            Self::Session => Some(2),
            Self::Weekly => Some(0),
            Self::OAuthApps => None,
            Self::Opus | Self::Sonnet => Some(1),
        }
    }

    fn scope(self) -> Scope {
        match self {
            Self::Opus => Scope::Opus,
            Self::Sonnet => Scope::Sonnet,
            _ => Scope::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    All,
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Unknown,
}

impl Scope {
    pub(crate) fn from_label(label: &str) -> Self {
        match label {
            "Opus" => Self::Opus,
            "Sonnet" => Self::Sonnet,
            "Haiku" => Self::Haiku,
            "Fable" => Self::Fable,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Opus => "Opus",
            Self::Sonnet => "Sonnet",
            Self::Haiku => "Haiku",
            Self::Fable => "Fable",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn applies(self, model: Option<ModelFamily>) -> bool {
        model.is_none_or(|model| match self {
            Self::All | Self::Unknown => true,
            Self::Opus => model == ModelFamily::Opus,
            Self::Sonnet => model == ModelFamily::Sonnet,
            Self::Haiku => model == ModelFamily::Haiku,
            Self::Fable => model == ModelFamily::Fable,
        })
    }
}

/// Only fixed labels, numeric utilization, and canonical resets enter the snapshot.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Window {
    pub(crate) display_name: String,
    pub(crate) utilization: Option<f64>,
    pub(crate) resets_at: Value,
}

impl Window {
    pub(crate) fn exhausted_until(&self, now: SystemTime) -> Option<SystemTime> {
        (self.utilization == Some(100.0))
            .then(|| timestamp::reset(&self.resets_at).ok().flatten())
            .flatten()
            .filter(|reset| *reset > now)
    }

    fn used(&self, now: SystemTime) -> Result<f64, &'static str> {
        let used = self
            .utilization
            .ok_or("Claude usage window utilization is unknown")?;
        if !(0.0..=100.0).contains(&used) {
            return Err("Claude usage window utilization is malformed");
        }
        match timestamp::reset(&self.resets_at) {
            Err(()) => Err("Claude usage window reset time is malformed"),
            Ok(Some(reset)) if reset <= now => Err("Claude usage window is stale"),
            Ok(None) if used > 0.0 => Err("Claude usage window reset time is unknown"),
            _ => Ok(used),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Limits {
    five_hour: Option<Window>,
    seven_day: Option<Window>,
    seven_day_oauth_apps: Option<Window>,
    seven_day_opus: Option<Window>,
    seven_day_sonnet: Option<Window>,
    pub(crate) model_scoped: Option<Vec<Window>>,
    limits: Value,
}

impl Limits {
    pub(crate) fn window(&self, bucket: Bucket) -> Option<&Window> {
        match bucket {
            Bucket::Session => self.five_hour.as_ref(),
            Bucket::Weekly => self.seven_day.as_ref(),
            Bucket::OAuthApps => self.seven_day_oauth_apps.as_ref(),
            Bucket::Opus => self.seven_day_opus.as_ref(),
            Bucket::Sonnet => self.seven_day_sonnet.as_ref(),
        }
    }

    fn windows(&self) -> impl Iterator<Item = (&Window, Scope, Option<usize>)> {
        Bucket::ALL
            .into_iter()
            .filter_map(|bucket| Some((self.window(bucket)?, bucket.scope(), bucket.rank())))
            .chain(
                self.model_scoped
                    .iter()
                    .flatten()
                    .map(|window| (window, Scope::from_label(&window.display_name), Some(1))),
            )
    }

    pub(crate) fn exhaustions(&self, now: SystemTime) -> Vec<(Scope, SystemTime)> {
        let mut denials = Vec::new();
        let (raw_windows, _) = raw_windows(&self.limits);
        for (window, scope, _) in self.windows().chain(
            raw_windows
                .iter()
                .map(|window| (window, Scope::from_label(&window.display_name), Some(1))),
        ) {
            if let Some(reset) = window.exhausted_until(now) {
                denials.push((scope, reset));
            }
        }
        denials
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Usage {
    #[serde(default)]
    pub(crate) subscription_type: Option<String>,
    pub(crate) rate_limits_available: Option<bool>,
    pub(crate) rate_limits: Option<Limits>,
}

pub(crate) fn known_subscription(plan: &str) -> bool {
    ["pro", "max", "team", "enterprise"]
        .iter()
        .any(|known| plan.trim().eq_ignore_ascii_case(known))
}

pub(crate) fn subscription(payload: &Value) -> bool {
    payload["subscription_type"]
        .as_str()
        .is_some_and(known_subscription)
}

pub(crate) fn parse_quota(
    payload: &Value,
    now: SystemTime,
    model: Option<ModelFamily>,
) -> Result<Quota, ()> {
    if !payload.is_object() {
        return Err(());
    }
    let verified = subscription(payload);
    Ok(match serde_json::from_value::<Usage>(payload.clone()) {
        Ok(usage) => usage.quota(now, model),
        Err(_) => unknown(verified, "Claude usage response is malformed"),
    })
}

fn unknown(subscription: bool, reason: &str) -> Quota {
    Quota {
        subscription,
        reason: reason.into(),
        ..Quota::default()
    }
}

impl Usage {
    pub(crate) fn snapshot_windows(&self, now: SystemTime) -> Option<Vec<SnapshotWindow>> {
        use SnapshotWindowKind as Kind;
        self.rate_limits
            .as_ref()?
            .windows()
            .map(|(window, scope, rank)| {
                let kind = match (scope, rank) {
                    (Scope::All, Some(2)) => Kind::Session,
                    (Scope::All, Some(0)) => Kind::Weekly,
                    (Scope::All, _) => Kind::OAuthApps,
                    (Scope::Opus, _) => Kind::Opus,
                    (Scope::Sonnet, _) => Kind::Sonnet,
                    (Scope::Haiku, _) => Kind::Haiku,
                    (Scope::Fable, _) => Kind::Fable,
                    (Scope::Unknown, _) => Kind::Other,
                };
                Some(SnapshotWindow {
                    kind,
                    used_percent: window.used(now).ok()?,
                    resets_at: timestamp::reset(&window.resets_at).ok()?,
                })
            })
            .collect()
    }

    pub(crate) fn from_snapshot(
        windows: Vec<SnapshotWindow>,
        observed: SystemTime,
    ) -> Option<Self> {
        use SnapshotWindowKind as Kind;
        let mut limits = Limits::default();
        let mut scoped = Vec::new();
        for metric in windows {
            let mut window = Window {
                utilization: Some(metric.used_percent),
                resets_at: json!(metric.resets_at.map(timestamp::format)),
                ..Window::default()
            };
            window.used(observed).ok()?;
            let fixed = match metric.kind {
                Kind::Session => &mut limits.five_hour,
                Kind::Weekly => &mut limits.seven_day,
                Kind::OAuthApps => &mut limits.seven_day_oauth_apps,
                kind => {
                    window.display_name = match kind {
                        Kind::Opus => Scope::Opus.label(),
                        Kind::Sonnet => Scope::Sonnet.label(),
                        Kind::Haiku => Scope::Haiku.label(),
                        Kind::Fable => Scope::Fable.label(),
                        _ => Scope::Unknown.label(),
                    }
                    .into();
                    scoped.push(window);
                    continue;
                }
            };
            if fixed.replace(window).is_some() {
                return None;
            }
        }
        // The fixed Opus and Sonnet windows also travel as scoped metrics.
        if scoped.len() > MAX_WINDOWS + 2 {
            return None;
        }
        limits.model_scoped = Some(scoped);
        let usage = Self {
            subscription_type: Some("pro".into()),
            rate_limits_available: Some(true),
            rate_limits: Some(limits),
        };
        MODEL_CHOICES
            .into_iter()
            .all(|model| usage.quota(observed, model).known)
            .then_some(usage)
    }

    pub(crate) fn quota(&self, now: SystemTime, model: Option<ModelFamily>) -> Quota {
        let verified = self
            .subscription_type
            .as_deref()
            .is_some_and(known_subscription);
        let Some(available) = self.rate_limits_available else {
            return unknown(verified, "Claude rate limit availability is unknown");
        };
        if !verified {
            return evaluate_usage(Some(false), None, &[]);
        }
        if !available {
            return unknown(true, "Claude rate limits are unavailable");
        }
        let mut score = Score {
            rank: [100.0; 3],
            values: Vec::new(),
            reason: None,
            has_fable: false,
        };
        if let Some(limits) = &self.rate_limits {
            for (window, scope, priority) in limits.windows() {
                score.record(window, scope, priority, model, now);
            }
            let (raw, raw_reason) = raw_windows(&limits.limits);
            score.reason = score.reason.or(raw_reason);
            for window in &raw {
                score.record(
                    window,
                    Scope::from_label(&window.display_name),
                    Some(1),
                    model,
                    now,
                );
            }
            if model == Some(ModelFamily::Fable) && !score.has_fable {
                score.reason = score
                    .reason
                    .or(Some("Claude Fable usage window is unknown"));
            }
        }
        let mut quota = evaluate_usage(Some(true), None, &score.values);
        quota.subscription = true;
        if quota.known && !quota.eligible {
            return quota;
        }
        if let Some(reason) = score.reason {
            return unknown(true, reason);
        }
        if quota.eligible {
            quota.claude_headroom = Some(score.rank);
        }
        quota
    }
}

struct Score {
    rank: [f64; 3],
    values: Vec<f64>,
    reason: Option<&'static str>,
    has_fable: bool,
}

impl Score {
    fn record(
        &mut self,
        window: &Window,
        scope: Scope,
        rank: Option<usize>,
        model: Option<ModelFamily>,
        now: SystemTime,
    ) {
        self.has_fable |= scope == Scope::Fable;
        if !scope.applies(model) {
            return;
        }
        match window.used(now) {
            Ok(used) => {
                self.values.push(used);
                if let Some(i) = rank {
                    self.rank[i] = self.rank[i].min(100.0 - used);
                }
            }
            Err(reason) => {
                self.reason.get_or_insert(reason);
            }
        }
    }
}

fn raw_windows(raw: &Value) -> (Vec<Window>, Option<&'static str>) {
    if raw.is_null() {
        return (Vec::new(), None);
    }
    let Some(rows) = raw.as_array() else {
        return (Vec::new(), Some("Claude usage limits are malformed"));
    };
    let mut windows = Vec::new();
    let mut reason = None;
    for row in rows {
        if !row.is_object() && !row.is_null() {
            reason.get_or_insert("Claude usage limits are malformed");
            continue;
        }
        let Some(kind) = row["kind"].as_str().filter(|kind| !kind.is_empty()) else {
            reason.get_or_insert("Claude usage limit kind is unknown");
            continue;
        };
        if kind == "weekly_scoped" {
            windows.push(Window {
                display_name: row["scope"]["model"]["display_name"]
                    .as_str()
                    .unwrap_or("")
                    .into(),
                utilization: row["percent"].as_f64(),
                resets_at: row["resets_at"].clone(),
            });
        }
    }
    (windows, reason)
}

fn malformed_window(scoped: bool) -> Window {
    Window {
        display_name: if scoped {
            "unknown".into()
        } else {
            String::new()
        },
        utilization: None,
        resets_at: json!("invalid"),
    }
}

fn project_window(row: &Value, scoped: bool, now: SystemTime) -> (Window, bool) {
    if !row.is_object() {
        return (malformed_window(scoped), false);
    }
    let reset = match timestamp::reset(&row["resets_at"]) {
        Ok(Some(at)) => json!(timestamp::format(at)),
        Ok(None) if row["resets_at"].is_null() => Value::Null,
        _ => json!("invalid"),
    };
    let utilization = &row["utilization"];
    let window = Window {
        display_name: if scoped {
            Scope::from_label(row["display_name"].as_str().unwrap_or(""))
                .label()
                .into()
        } else {
            String::new()
        },
        utilization: (!utilization.is_null()).then(|| {
            utilization
                .as_f64()
                .filter(|used| (0.0..=100.0).contains(used))
                .unwrap_or(101.0)
        }),
        resets_at: reset,
    };
    let valid = window.used(now).is_ok();
    (window, valid)
}

fn project_limits(raw: &Value, now: SystemTime) -> Result<(Option<Limits>, bool), ()> {
    if raw.is_null() {
        return Ok((None, false));
    }
    if !raw.is_object() {
        return Ok((
            Some(Limits {
                five_hour: Some(malformed_window(false)),
                ..Limits::default()
            }),
            false,
        ));
    }

    let mut complete = true;
    let mut project_fixed = |bucket: Bucket| {
        let row = &raw[bucket.key()];
        (!row.is_null()).then(|| {
            let (window, usable) = project_window(row, false, now);
            complete &= usable;
            window
        })
    };
    let mut limits = Limits {
        five_hour: project_fixed(Bucket::Session),
        seven_day: project_fixed(Bucket::Weekly),
        seven_day_oauth_apps: project_fixed(Bucket::OAuthApps),
        seven_day_opus: project_fixed(Bucket::Opus),
        seven_day_sonnet: project_fixed(Bucket::Sonnet),
        ..Limits::default()
    };

    let model_scoped = &raw["model_scoped"];
    let raw_limits = &raw["limits"];
    if model_scoped.is_null() && raw_limits.is_null() {
        return Ok((Some(limits), complete));
    }

    if model_scoped
        .as_array()
        .is_some_and(|rows| rows.len() > MAX_WINDOWS)
        || raw_limits
            .as_array()
            .is_some_and(|rows| rows.len() > MAX_WINDOWS)
    {
        return Err(());
    }
    let mut windows = Vec::new();
    if let Some(rows) = model_scoped.as_array() {
        for row in rows {
            let (window, usable) = project_window(row, true, now);
            complete &= usable;
            windows.push(window);
        }
    } else if !model_scoped.is_null() {
        windows.push(malformed_window(true));
        complete = false;
    }

    let (raw_windows, raw_reason) = raw_windows(raw_limits);
    if windows.len() + raw_windows.len() + usize::from(raw_reason.is_some()) > MAX_WINDOWS {
        return Err(());
    }
    for raw in raw_windows {
        let (window, usable) = project_window(&json!(raw), true, now);
        complete &= usable;
        if window.display_name == "unknown" || !windows.contains(&window) {
            windows.push(window);
        }
    }
    if raw_reason.is_some() {
        windows.push(malformed_window(true));
        complete = false;
    }
    limits.model_scoped = Some(windows);
    Ok((Some(limits), complete))
}

pub(crate) struct Projection {
    pub(crate) usage: Usage,
    pub(crate) subscription: bool,
    pub(crate) known_models: Vec<&'static str>,
    pub(crate) usable: bool,
}

pub(crate) fn model_key(model: Option<ModelFamily>) -> &'static str {
    model.map_or("all", ModelFamily::as_str)
}

pub(crate) fn sanitize(payload: &Value, observed: SystemTime) -> Result<Projection, ()> {
    if !payload.is_object() {
        return Err(());
    }
    let plan = payload["subscription_type"]
        .as_str()
        .filter(|plan| plan.len() <= 32)
        .unwrap_or("");
    let subscription = known_subscription(plan);
    let plan = if subscription {
        "pro"
    } else if plan.trim().eq_ignore_ascii_case("free") {
        "free"
    } else {
        "unknown"
    };
    let (rate_limits, complete) = project_limits(&payload["rate_limits"], observed)?;
    let usage = Usage {
        subscription_type: Some(plan.into()),
        rate_limits_available: payload["rate_limits_available"].as_bool(),
        rate_limits,
    };
    if serde_json::to_vec(&usage).map_err(|_| ())?.len() > MAX_SNAPSHOT {
        return Err(());
    }
    let known_models: Vec<_> = MODEL_CHOICES
        .into_iter()
        .filter(|&model| usage.quota(observed, model).known)
        .map(model_key)
        .collect();
    let usable = plan != "unknown"
        && usage.rate_limits_available == Some(true)
        && complete
        && known_models.len() == MODEL_CHOICES.len();
    Ok(Projection {
        usage,
        subscription,
        known_models,
        usable,
    })
}
