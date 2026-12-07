//! Quota evaluation and candidate ranking: a port of `usage.go` plus Claude model families.

use std::cmp::Ordering;
use std::time::SystemTime;

use crate::account::Account;
use crate::failure::ProbeFailureKind;

/// Claude model families (`claude.go:281-304`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModelFamily {
    Opus,
    Sonnet,
    Haiku,
    Fable,
}

impl ModelFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelFamily::Opus => "opus",
            ModelFamily::Sonnet => "sonnet",
            ModelFamily::Haiku => "haiku",
            ModelFamily::Fable => "fable",
        }
    }

    /// `claudeModelFamilyForName`: a family name or a known full model id, with an optional `[1m]` suffix.
    pub fn for_name(name: &str) -> Option<ModelFamily> {
        match name.strip_suffix("[1m]").unwrap_or(name) {
            "opus" | "claude-opus-5" | "claude-opus-5-5" => Some(ModelFamily::Opus),
            "sonnet" | "claude-sonnet-5" | "claude-sonnet-5-5" => Some(ModelFamily::Sonnet),
            "haiku" | "claude-haiku-5-5" => Some(ModelFamily::Haiku),
            "fable" | "claude-fable-5-1" | "claude-fable-5-2" => Some(ModelFamily::Fable),
            _ => None,
        }
    }
}

/// One reported usage window (`usage.go:usageWindow`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    pub used: f64,
    pub resets_at: Option<SystemTime>,
}

/// The result of one probe (`usage.go:quota`).
///
/// `subscription` is verified identity; `known` and `eligible` describe quota only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quota {
    pub probe_failure: Option<ProbeFailureKind>,
    pub headroom: f64,
    pub eligible: bool,
    pub known: bool,
    pub subscription: bool,
    pub reason: String,
    pub windows: Vec<UsageWindow>,
    /// Codex rate-limit resets the account can redeem.
    pub reset_credits: u32,
    /// Codex credit balance, display only.
    pub credits: String,
    /// Eligible only through Codex credits.
    pub on_credits: bool,
    /// Signed-in address, display only.
    pub email: String,
    /// Claude ranking only: weekly all-model, model weekly, session headroom.
    pub claude_headroom: Option<[f64; 3]>,
}

/// `canLaunchExplicit`: explicit selection may proceed with unknown quota after identity is verified.
pub fn can_launch_explicit(q: &Quota) -> bool {
    !matches!(
        q.probe_failure,
        Some(ProbeFailureKind::Auth) | Some(ProbeFailureKind::Malformed)
    ) && q.subscription
        && (!q.known || q.eligible)
}

/// `evaluateUsage`.
pub fn evaluate_usage(
    ordinary: Option<bool>,
    spend_control: Option<bool>,
    used_percent: &[f64],
) -> Quota {
    let Some(ordinary) = ordinary else {
        return Quota {
            reason: "ordinary usage permission is unknown".into(),
            ..Quota::default()
        };
    };
    if !ordinary {
        return Quota {
            known: true,
            reason: "ordinary included usage is disallowed".into(),
            ..Quota::default()
        };
    }
    if spend_control == Some(true) {
        return Quota {
            known: true,
            reason: "spend control is reached".into(),
            ..Quota::default()
        };
    }
    if used_percent.is_empty() {
        return Quota {
            reason: "no applicable usage windows".into(),
            ..Quota::default()
        };
    }
    let mut headroom = 100.0_f64;
    for &used in used_percent {
        if !used.is_finite() || !(0.0..=100.0).contains(&used) {
            return Quota {
                reason: "usage window is malformed".into(),
                ..Quota::default()
            };
        }
        headroom = headroom.min(100.0 - used);
    }
    if headroom == 0.0 {
        return Quota {
            headroom,
            known: true,
            reason: "all applicable usage headroom is exhausted".into(),
            ..Quota::default()
        };
    }
    Quota {
        headroom,
        eligible: true,
        known: true,
        ..Quota::default()
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub account: Account,
    pub quota: Quota,
}

/// `quotaRank`.
pub fn quota_rank(q: &Quota) -> [f64; 3] {
    q.claude_headroom.unwrap_or([q.headroom, 0.0, 0.0])
}

/// `bestCandidate`: highest rank among eligible candidates; ties go to the smaller name.
pub fn best_candidate(candidates: &[Candidate]) -> Option<&Candidate> {
    let mut best: Option<&Candidate> = None;
    for item in candidates.iter().filter(|c| c.quota.eligible) {
        let replace = match best {
            None => true,
            Some(current) => {
                match compare_rank(&quota_rank(&item.quota), &quota_rank(&current.quota)) {
                    Ordering::Greater => true,
                    Ordering::Equal => item.account.name < current.account.name,
                    Ordering::Less => false,
                }
            }
        };
        if replace {
            best = Some(item);
        }
    }
    best
}

fn compare_rank(a: &[f64; 3], b: &[f64; 3]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        match x.partial_cmp(y) {
            Some(Ordering::Equal) | None => continue,
            Some(order) => return order,
        }
    }
    Ordering::Equal
}

/// `durationText`.
pub fn duration_text(d: std::time::Duration) -> String {
    let minutes = d.as_secs() / 60;
    match minutes {
        0 => "<1m".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1440, minutes % 1440 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Provider;
    use std::path::PathBuf;

    fn candidate(name: &str, quota: Quota) -> Candidate {
        Candidate {
            account: Account {
                provider: Provider::Claude,
                name: name.into(),
                account_dir: PathBuf::from("/x"),
                native_dir: PathBuf::from("/x/native"),
            },
            quota,
        }
    }

    #[test]
    fn evaluate() {
        assert!(!evaluate_usage(None, None, &[1.0]).known);
        assert_eq!(
            evaluate_usage(Some(false), None, &[]).reason,
            "ordinary included usage is disallowed"
        );
        assert!(evaluate_usage(Some(true), Some(true), &[1.0]).known);
        let q = evaluate_usage(Some(true), None, &[20.0, 70.0]);
        assert!(q.eligible && q.known && q.headroom == 30.0);
        let q = evaluate_usage(Some(true), None, &[100.0]);
        assert!(q.known && !q.eligible);
        assert!(!evaluate_usage(Some(true), None, &[f64::NAN]).known);
        assert!(!evaluate_usage(Some(true), None, &[101.0]).known);
    }

    #[test]
    fn explicit() {
        let mut q = Quota {
            subscription: true,
            ..Quota::default()
        };
        assert!(can_launch_explicit(&q));
        q.known = true;
        assert!(!can_launch_explicit(&q));
        q.eligible = true;
        assert!(can_launch_explicit(&q));
        q.probe_failure = Some(ProbeFailureKind::Auth);
        assert!(!can_launch_explicit(&q));
        q.probe_failure = Some(ProbeFailureKind::Transport);
        assert!(can_launch_explicit(&q));
    }

    #[test]
    fn ranking() {
        let eligible = |h: f64, rank: Option<[f64; 3]>| Quota {
            eligible: true,
            headroom: h,
            claude_headroom: rank,
            ..Quota::default()
        };
        let items = vec![
            candidate("b", eligible(50.0, None)),
            candidate("a", eligible(50.0, None)),
            candidate(
                "c",
                Quota {
                    headroom: 99.0,
                    ..Quota::default()
                },
            ),
        ];
        assert_eq!(best_candidate(&items).unwrap().account.name, "a");
        let items = vec![
            candidate("a", eligible(0.0, Some([40.0, 90.0, 10.0]))),
            candidate("b", eligible(0.0, Some([40.0, 95.0, 1.0]))),
        ];
        assert_eq!(best_candidate(&items).unwrap().account.name, "b");
        assert!(best_candidate(&[]).is_none());
    }

    #[test]
    fn durations() {
        use std::time::Duration;
        assert_eq!(duration_text(Duration::from_secs(30)), "<1m");
        assert_eq!(duration_text(Duration::from_secs(300)), "5m");
        assert_eq!(duration_text(Duration::from_secs(3900)), "1h 5m");
        assert_eq!(duration_text(Duration::from_secs(90000)), "1d 1h");
    }

    #[test]
    fn families() {
        assert_eq!(
            ModelFamily::for_name("claude-opus-5-5[1m]"),
            Some(ModelFamily::Opus)
        );
        assert_eq!(ModelFamily::for_name("fable"), Some(ModelFamily::Fable));
        assert_eq!(ModelFamily::for_name("gpt-6"), None);
    }
}
