use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codator_core::quota::{Quota, UsageWindow, evaluate_usage};
use serde::Deserialize;
use serde_json::Value;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Usage {
    ordinary_usage_allowed: Option<bool>,
    rate_limits: Option<Bucket>,
    rate_limits_by_limit_id: Option<BTreeMap<String, Option<Bucket>>>,
    #[serde(default)]
    rate_limit_reset_credits: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    primary: Option<Window>,
    secondary: Option<Window>,
    spend_control_reached: Option<bool>,
    #[serde(default)]
    limit_name: Value,
    #[serde(default)]
    credits: Value,
    #[serde(default)]
    rate_limit_reached_type: Value,
}

impl Bucket {
    fn windows(&self) -> impl Iterator<Item = &Window> {
        self.primary.iter().chain(&self.secondary)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    used_percent: Option<f64>,
    window_duration_mins: Option<f64>,
    resets_at: Option<f64>,
}

impl Window {
    fn valid_percent(&self, now: f64) -> Option<f64> {
        let used = self.used_percent?;
        if !used.is_finite()
            || !(0.0..=100.0).contains(&used)
            || self
                .window_duration_mins
                .is_some_and(|n| n < 0.0 || (n == 0.0 && used != 0.0))
            || self
                .resets_at
                .is_some_and(|n| n < 0.0 || (n > 0.0 && n <= now))
        {
            return None;
        }
        Some(used)
    }

    fn label(&self) -> String {
        match self.window_duration_mins {
            None => "Usage limit".into(),
            Some(n) if n <= 0.0 => "Usage limit".into(),
            Some(300.0) => "5-hour limit".into(),
            Some(10080.0) => "Weekly limit".into(),
            Some(n) => {
                let minutes = n as i64;
                if minutes % 1440 == 0 {
                    format!("{}-day limit", minutes / 1440)
                } else if minutes % 60 == 0 {
                    format!("{}-hour limit", minutes / 60)
                } else {
                    format!("{minutes}-minute limit")
                }
            }
        }
    }

    fn display(&self, prefix: &str) -> Option<UsageWindow> {
        let used = self.used_percent?;
        let resets_at = self
            .resets_at
            .filter(|&n| n > 0.0)
            .and_then(|n| Duration::try_from_secs_f64(n.trunc()).ok())
            .filter(|n| n.as_secs() < 253_402_300_800)
            .and_then(|duration| UNIX_EPOCH.checked_add(duration));
        let mut label = if prefix.is_empty() {
            self.label()
        } else {
            format!("{prefix} {}", self.label())
        };
        label.retain(|character| !character.is_control());
        Some(UsageWindow {
            label,
            used,
            resets_at,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credits {
    has_credits: Option<bool>,
    unlimited: Option<bool>,
    #[serde(default)]
    balance: Value,
}

impl Usage {
    fn buckets(&self) -> impl Iterator<Item = (&str, Option<&Bucket>)> {
        self.rate_limits_by_limit_id
            .iter()
            .flat_map(|buckets| {
                buckets
                    .iter()
                    .map(|(id, bucket)| (id.as_str(), bucket.as_ref()))
            })
            .chain(
                self.rate_limits
                    .iter()
                    .filter(|_| self.rate_limits_by_limit_id.is_none())
                    .map(|bucket| ("codex", Some(bucket))),
            )
    }

    fn primary(&self) -> Option<&Bucket> {
        if let Some(buckets) = &self.rate_limits_by_limit_id {
            buckets.get("codex").and_then(Option::as_ref)
        } else {
            self.rate_limits.as_ref()
        }
    }

    fn included_quota(&self, now: SystemTime) -> Quota {
        let allowed = self.ordinary_usage_allowed;
        if allowed != Some(true) {
            return evaluate_usage(allowed, None, &[]);
        }
        if self.buckets().next().is_none() {
            return Quota {
                reason: "Codex usage buckets are missing".into(),
                ..Quota::default()
            };
        }
        let mut used = Vec::new();
        let mut windows_unknown = false;
        let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as f64;
        for (_, bucket) in self.buckets() {
            let Some(bucket) = bucket else {
                windows_unknown = true;
                continue;
            };
            if bucket.spend_control_reached == Some(true) {
                return evaluate_usage(allowed, Some(true), &[]);
            }
            let start = used.len();
            for window in bucket.windows() {
                if let Some(percent) = window.valid_percent(now) {
                    used.push(percent);
                } else {
                    windows_unknown = true;
                }
            }
            windows_unknown |= start == used.len();
        }
        let quota = evaluate_usage(allowed, Some(false), &used);
        if quota.known && !quota.eligible {
            return quota;
        }
        let reason = if self
            .primary()
            .and_then(|bucket| bucket.spend_control_reached)
            .is_none()
        {
            "spend control status is unknown"
        } else if windows_unknown {
            "usage windows are missing, malformed, or stale"
        } else {
            return quota;
        };
        Quota {
            reason: reason.into(),
            ..Quota::default()
        }
    }

    fn credits(&self) -> (String, bool) {
        let Some(bucket) = self.primary().or(self.rate_limits.as_ref()) else {
            return (String::new(), false);
        };
        let Ok(credits) = Credits::deserialize(&bucket.credits) else {
            return (String::new(), false);
        };
        if credits.has_credits != Some(true) {
            return (String::new(), false);
        }
        let display = if credits.unlimited == Some(true) {
            "unlimited".into()
        } else {
            let balance = credits
                .balance
                .as_f64()
                .or_else(|| credits.balance.as_str()?.trim().parse::<f64>().ok());
            balance
                .filter(|n| n.is_finite() && *n >= 0.005)
                .map_or_else(String::new, |balance| format!("{balance:.2}"))
        };
        let depleted = bucket
            .rate_limit_reached_type
            .as_str()
            .is_some_and(|kind| kind.ends_with("_credits_depleted"));
        let spent = self
            .buckets()
            .filter_map(|(_, bucket)| bucket)
            .chain(&self.rate_limits)
            .any(|bucket| bucket.spend_control_reached == Some(true));
        let usable = !display.is_empty()
            && bucket.spend_control_reached == Some(false)
            && !spent
            && !depleted;
        (display, usable)
    }

    fn windows(&self) -> Vec<UsageWindow> {
        let mut buckets: Vec<_> = self
            .buckets()
            .filter_map(|(id, bucket)| Some((id, bucket?)))
            .collect();
        buckets.sort_by_key(|(id, _)| (*id != "codex", *id));
        buckets
            .into_iter()
            .flat_map(|(id, bucket)| {
                let prefix = if id == "codex" {
                    ""
                } else {
                    bucket
                        .limit_name
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .unwrap_or(id)
                };
                bucket
                    .windows()
                    .filter_map(move |window| window.display(prefix))
            })
            .collect()
    }

    pub(crate) fn quota(&self, email: String, now: SystemTime) -> Quota {
        let mut quota = self.included_quota(now);
        let (display, usable) = self.credits();
        if quota.known && !quota.eligible && usable {
            quota.eligible = true;
            quota.headroom = 0.0;
            quota.on_credits = true;
            quota.reason.clear();
        }
        quota.subscription = true;
        quota.email = email;
        quota.credits = display;
        quota.windows = self.windows();
        quota.reset_credits = self
            .rate_limit_reset_credits
            .get("availableCount")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or_default();
        quota
    }

    pub(crate) fn snapshot_metrics(&self, observed: SystemTime) -> Vec<(f64, Option<SystemTime>)> {
        if !self.included_quota(observed).known {
            return Vec::new();
        }
        let now = observed
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        self.buckets()
            .filter_map(|(_, bucket)| bucket)
            .flat_map(Bucket::windows)
            .filter_map(|window| {
                let used = window.valid_percent(now)?;
                let resets_at = match window.resets_at {
                    Some(secs) if secs >= 253_402_300_800.0 => return None,
                    Some(secs) if secs > 0.0 => {
                        Some(UNIX_EPOCH + Duration::try_from_secs_f64(secs).ok()?)
                    }
                    _ => None,
                };
                Some((used, resets_at))
            })
            .collect()
    }
}

pub(crate) fn subscription_plan(plan: &str) -> bool {
    matches!(
        plan,
        "go" | "plus"
            | "pro"
            | "promax"
            | "prolite"
            | "team"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based"
            | "business"
            | "ent26"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based"
            | "enterprise"
            | "edu"
            | "edu_plus"
            | "edu_pro"
    )
}

#[cfg(test)]
#[path = "tests/usage.rs"]
mod tests;
