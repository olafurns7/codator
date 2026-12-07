use super::*;
use codator_core::quota::can_launch_explicit;
use serde_json::json;

fn usage(value: Value) -> Usage {
    serde_json::from_value(value).unwrap()
}

fn quota(value: Value) -> Quota {
    usage(value).quota(String::new(), SystemTime::now())
}

#[test]
fn credits_use_only_codex_balance_with_spend_permission() {
    let cases = [
        (
            json!({"hasCredits":true,"balance":"61222.4086730000"}),
            Some(false),
            Value::Null,
            "61222.41",
            true,
        ),
        (
            json!({"hasCredits":true,"balance":62500}),
            Some(false),
            json!(1),
            "62500.00",
            true,
        ),
        (
            json!({"hasCredits":true,"balance":"0"}),
            Some(false),
            Value::Null,
            "",
            false,
        ),
        (
            json!({"hasCredits":true,"balance":"0.004"}),
            Some(false),
            Value::Null,
            "",
            false,
        ),
        (Value::Null, Some(false), Value::Null, "", false),
        (
            json!({"hasCredits":false,"balance":"62500"}),
            Some(false),
            Value::Null,
            "",
            false,
        ),
        (
            json!({"hasCredits":true,"unlimited":true}),
            Some(false),
            Value::Null,
            "unlimited",
            true,
        ),
        (
            json!({"hasCredits":true,"balance":"NaN"}),
            Some(false),
            Value::Null,
            "",
            false,
        ),
        (
            json!({"hasCredits":true,"balance":-1}),
            Some(false),
            Value::Null,
            "",
            false,
        ),
        (
            json!({"hasCredits":true,"balance":"1"}),
            Some(true),
            Value::Null,
            "1.00",
            false,
        ),
        (
            json!({"hasCredits":true,"balance":"1"}),
            None,
            Value::Null,
            "1.00",
            false,
        ),
        (
            json!({"hasCredits":true,"balance":"100"}),
            Some(false),
            json!("workspace_member_credits_depleted"),
            "100.00",
            false,
        ),
        (json!("unexpected"), Some(false), Value::Null, "", false),
    ];
    for (credits, spend, reached, display, usable) in cases {
        let got = usage(json!({"rateLimitsByLimitId":{"codex":{
            "credits":credits, "spendControlReached":spend, "rateLimitReachedType":reached,
        }}}))
        .credits();
        assert_eq!(got, (display.to_owned(), usable));
    }
    let balance = json!({"hasCredits":true,"balance":5});
    let primary = json!({"spendControlReached":false,"credits":balance});
    assert_eq!(
        usage(json!({"rateLimits":primary})).credits(),
        ("5.00".into(), true)
    );
    assert_eq!(
        usage(json!({"rateLimitsByLimitId":{"other":primary}})).credits(),
        (String::new(), false)
    );
    for rates in [
        json!({"rateLimitsByLimitId":{"codex":primary,"other":{"spendControlReached":true}}}),
        json!({"rateLimitsByLimitId":{"codex":primary},"rateLimits":{"spendControlReached":true}}),
    ] {
        assert_eq!(usage(rates).credits(), ("5.00".into(), false));
    }
}

#[test]
fn quota_uses_all_buckets_and_legacy_fallback() {
    let mut usage = json!({
        "ordinaryUsageAllowed":true,
        "rateLimits":{"primary":{"usedPercent":100},"spendControlReached":false},
        "rateLimitsByLimitId":{
            "codex":{"primary":{"usedPercent":20},"secondary":{"usedPercent":40},"spendControlReached":false},
            "other":{"primary":{"usedPercent":80},"secondary":{"usedPercent":60}}
        }
    });
    let outcome = quota(usage.clone());
    assert!(outcome.eligible && outcome.headroom == 20.0);
    usage["rateLimitsByLimitId"]["other"]["primary"]["usedPercent"] = json!(100);
    let outcome = quota(usage.clone());
    assert!(outcome.known && !outcome.eligible && outcome.headroom == 0.0);
    usage["rateLimitsByLimitId"]["other"]["primary"]["usedPercent"] = json!(80);
    usage["rateLimitsByLimitId"]["codex"]["spendControlReached"] = Value::Null;
    let outcome = quota(usage.clone());
    assert!(!outcome.known && !outcome.eligible && outcome.reason.contains("spend control"));
    usage["rateLimitsByLimitId"]["other"]["spendControlReached"] = json!(true);
    let outcome = quota(usage);
    assert!(outcome.known && !outcome.eligible && outcome.reason.contains("spend control"));
    let outcome = quota(json!({"ordinaryUsageAllowed":true}));
    assert!(!outcome.known && !outcome.eligible);
    let outcome = quota(json!({
        "ordinaryUsageAllowed":true,
        "rateLimits":{"primary":{"usedPercent":25},"secondary":{"usedPercent":50},"spendControlReached":false}
    }));
    assert!(outcome.eligible && outcome.headroom == 50.0);
}

#[test]
fn usable_exhaustion_survives_malformed_sibling_and_stale_windows_stay_unknown() {
    let exhausted = json!({"usedPercent":100,"resetsAt":4102444800_u64});
    for (primary, secondary) in [(exhausted.clone(), json!({})), (json!({}), exhausted)] {
        let outcome = quota(json!({
            "ordinaryUsageAllowed":true,
            "rateLimits":{"primary":primary,"secondary":secondary,"spendControlReached":false}
        }));
        assert!(outcome.subscription && outcome.known && !outcome.eligible);
        assert!(!can_launch_explicit(&outcome));
    }
    for (window, expected) in [
        (json!({"usedPercent":100,"resetsAt":1}), false),
        (json!({"usedPercent":10,"resetsAt":1}), false),
        (json!({}), false),
        (json!({"usedPercent":0}), true),
        (json!({"usedPercent":0,"resetsAt":0}), true),
        (json!({"usedPercent":0,"windowDurationMins":0}), true),
        (json!({"usedPercent":3,"windowDurationMins":0}), false),
    ] {
        let outcome = quota(json!({
            "ordinaryUsageAllowed":true,"rateLimits":{"primary":window,"spendControlReached":false}
        }));
        assert_eq!(outcome.known, expected, "{window}");
        if expected {
            assert_eq!(outcome.headroom, 100.0);
        } else {
            assert!(can_launch_explicit(&outcome));
        }
    }
}

#[test]
fn only_paid_subscription_plans_can_launch_with_unknown_quota() {
    for plan in [
        "go",
        "plus",
        "pro",
        "promax",
        "prolite",
        "team",
        "self_serve_business_prolite",
        "self_serve_business_usage_based",
        "business",
        "ent26",
        "enterprise_cbp_automation",
        "enterprise_cbp_usage_based",
        "enterprise",
        "edu",
        "edu_plus",
        "edu_pro",
    ] {
        assert!(subscription_plan(plan), "{plan}");
    }
    for plan in ["", "free", "unknown-plan"] {
        let quota = Quota {
            subscription: subscription_plan(plan),
            ..Quota::default()
        };
        assert!(
            !quota.subscription && !can_launch_explicit(&quota),
            "{plan}"
        );
    }
    assert!(can_launch_explicit(&Quota {
        subscription: subscription_plan("plus"),
        ..Quota::default()
    }));
}

#[test]
fn credits_make_only_known_exhaustion_eligible_and_status_keeps_all_windows() {
    let mut input = json!({
        "ordinaryUsageAllowed":false,
        "rateLimitResetCredits":{"availableCount":1},
        "rateLimitsByLimitId":{
            "codex":{"primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":4102444800_u64},"spendControlReached":false},
            "codex_spark":{"limitName":"GPT-5.3-Codex-Spark","primary":{"usedPercent":25,"windowDurationMins":300,"resetsAt":4102444800_u64},"spendControlReached":false}
        }
    });
    let exhausted = quota(input.clone());
    assert!(exhausted.known && !exhausted.eligible);
    assert_eq!(exhausted.reset_credits, 1);
    assert_eq!(
        exhausted
            .windows
            .iter()
            .map(|w| (w.label.as_str(), w.used))
            .collect::<Vec<_>>(),
        [
            ("Weekly limit", 100.0),
            ("GPT-5.3-Codex-Spark 5-hour limit", 25.0)
        ]
    );
    assert_eq!(
        exhausted.windows[0].resets_at,
        Some(UNIX_EPOCH + Duration::from_secs(4102444800))
    );
    for (ordinary, spent, credits, balance, known, on, reason) in [
        (
            json!(false),
            false,
            true,
            json!("61222.4086730000"),
            true,
            true,
            "",
        ),
        (json!(true), false, true, json!(62500), true, true, ""),
        (
            json!(true),
            true,
            true,
            json!(62500),
            true,
            false,
            "spend control is reached",
        ),
        (
            json!(false),
            false,
            false,
            json!(62500),
            true,
            false,
            "ordinary included usage is disallowed",
        ),
        (
            json!(true),
            false,
            false,
            json!(62500),
            true,
            false,
            "all applicable usage headroom is exhausted",
        ),
        (
            Value::Null,
            false,
            true,
            json!("61222.4086730000"),
            false,
            false,
            "ordinary usage permission is unknown",
        ),
    ] {
        input["ordinaryUsageAllowed"] = ordinary;
        input["rateLimitsByLimitId"]["codex"]["spendControlReached"] = spent.into();
        input["rateLimitsByLimitId"]["codex"]["credits"] =
            json!({"hasCredits":credits,"balance":balance});
        let outcome = quota(input.clone());
        assert_eq!(
            (
                outcome.known,
                outcome.on_credits,
                outcome.eligible,
                outcome.headroom,
                outcome.reason.as_str()
            ),
            (known, on, on, 0.0, reason)
        );
    }
}
