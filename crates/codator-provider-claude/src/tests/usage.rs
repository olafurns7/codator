use std::time::{Duration, UNIX_EPOCH};

use codator_core::quota::{ModelFamily::*, can_launch_explicit};
use serde_json::{Value, json};

use super::{RESET, at, now, rates};
use crate::status::usage_windows;
use crate::usage::{parse_quota, sanitize};

#[test]
fn parses_zero_stale_unknown_and_unverified_quota() {
    let past = "2026-09-12T11:00:00Z";
    for (window, known, eligible, headroom) in [
        (json!({"utilization":0,"resets_at":null}), true, true, 100.0),
        (json!({"utilization":0,"resets_at":past}), false, false, 0.0),
        (json!({}), false, false, 0.0),
        (
            json!({"utilization":20,"resets_at":null}),
            false,
            false,
            0.0,
        ),
        (
            json!({"utilization":20,"resets_at":past}),
            false,
            false,
            0.0,
        ),
        (
            json!({"utilization":100,"resets_at":RESET}),
            true,
            false,
            0.0,
        ),
        (Value::Null, false, false, 0.0),
        (json!({"utilization":"bad"}), false, false, 0.0),
    ] {
        let q = parse_quota(&rates(json!({"five_hour": window})), now(), None).unwrap();
        assert_eq!(
            (q.subscription, q.known, q.eligible, q.headroom),
            (true, known, eligible, headroom),
            "{window}"
        );
    }
    for (available, plan, subscription, reason) in [
        (
            json!(false),
            "team",
            true,
            "Claude rate limits are unavailable",
        ),
        (
            Value::Null,
            "enterprise",
            true,
            "Claude rate limit availability is unknown",
        ),
        (
            json!(true),
            "free",
            false,
            "ordinary included usage is disallowed",
        ),
        (
            json!(true),
            "unfamiliar",
            false,
            "ordinary included usage is disallowed",
        ),
    ] {
        let q = parse_quota(
            &json!({"rate_limits_available": available, "subscription_type": plan}),
            now(),
            None,
        )
        .unwrap();
        assert_eq!(
            (q.eligible, q.subscription, q.reason.as_str()),
            (false, subscription, reason)
        );
    }
    assert!(parse_quota(&Value::Null, now(), None).is_err());
    assert!(parse_quota(&json!([]), now(), None).is_err());
}

#[test]
fn includes_legacy_shared_scoped_and_unrecognized_model_windows() {
    let mut payload = rates(json!({
        "five_hour":{"utilization":15,"resets_at":RESET},
        "seven_day":{"utilization":20,"resets_at":RESET},
        "seven_day_oauth_apps":{"utilization":5,"resets_at":RESET},
        "seven_day_opus":{"utilization":100,"resets_at":RESET},
        "seven_day_sonnet":{"utilization":30,"resets_at":RESET},
        "model_scoped":[
            {"display_name":"Fable","utilization":100,"resets_at":RESET},
            {"display_name":"Sonnet","utilization":25,"resets_at":RESET},
            {"display_name":"Haiku","utilization":25,"resets_at":RESET},
            {"display_name":"Opus","utilization":100,"resets_at":RESET},
            {"display_name":"fixture-scope","utilization":10,"resets_at":RESET}
        ]
    }));
    for (model, expected) in [
        (None, 0.0),
        (Some(Opus), 0.0),
        (Some(Fable), 0.0),
        (Some(Sonnet), 70.0),
        (Some(Haiku), 75.0),
    ] {
        let q = parse_quota(&payload, now(), model).unwrap();
        assert_eq!(
            (q.known, q.eligible, q.headroom),
            (true, expected > 0.0, expected)
        );
        if model == Some(Sonnet) {
            assert_eq!(q.claude_headroom, Some([80.0, 70.0, 85.0]));
        }
    }
    payload["rate_limits"]["model_scoped"][4]["utilization"] = json!(100);
    for model in [None, Some(Sonnet), Some(Haiku)] {
        let q = parse_quota(&payload, now(), model).unwrap();
        assert!(q.known && !q.eligible && !can_launch_explicit(&q));
    }
    payload["rate_limits"]["model_scoped"][4]["utilization"] = json!(10);
    payload["rate_limits"]["five_hour"]["utilization"] = json!(100);
    for model in [Opus, Sonnet, Haiku, Fable] {
        assert!(!parse_quota(&payload, now(), Some(model)).unwrap().eligible);
    }
    payload["rate_limits"]["five_hour"]["utilization"] = json!(15);
    payload["rate_limits"]["model_scoped"][0]["utilization"] = json!(101);
    assert_eq!(
        parse_quota(&payload, now(), Some(Sonnet)).unwrap().headroom,
        70.0
    );
}

#[test]
fn combines_raw_weekly_limits_with_partial_projection() {
    let reset = at(RESET).duration_since(UNIX_EPOCH).unwrap().as_secs();
    let payload = rates(json!({
        "five_hour":{"utilization":0,"resets_at":RESET},
        "seven_day":{"utilization":10,"resets_at":RESET},
        "model_scoped":[{"display_name":"Sonnet","utilization":20,"resets_at":reset}],
        "limits":[
            {"kind":"other","percent":100,"resets_at":reset},
            {"kind":"weekly_scoped","percent":100,"scope":{"model":{"display_name":"Fable"}},"resets_at":RESET},
            {"kind":"weekly_scoped","percent":35,"scope":{"model":{"display_name":"Sonnet"}},"resets_at":reset},
            {"kind":"weekly_scoped","percent":60,"scope":{"model":{"display_name":"Opus"}},"resets_at":reset}
        ]
    }));
    for (model, headroom) in [(Sonnet, 65.0), (Opus, 40.0), (Fable, 0.0)] {
        let q = parse_quota(&payload, now(), Some(model)).unwrap();
        assert!(q.known && q.subscription);
        assert_eq!(q.headroom, headroom);
    }
    let raw = |percent: Value, reset: Value| json!({"kind":"weekly_scoped","percent":percent,"scope":{"model":{"display_name":"Fable"}},"resets_at":reset});
    for (percent, reset, eligible) in [
        (json!(100), json!(1), false),
        (json!(100), Value::Null, false),
        (json!("bad"), json!(RESET), false),
        (json!(100), json!(true), false),
        (json!(0), Value::Null, true),
    ] {
        let mut fixture = payload.clone();
        fixture["rate_limits"]["limits"] = json!([raw(percent, reset)]);
        let q = parse_quota(&fixture, now(), Some(Fable)).unwrap();
        assert_eq!((q.known, q.eligible), (eligible, eligible));
    }
    let mut fixture = payload.clone();
    fixture["rate_limits"]["limits"] = json!([]);
    assert!(!parse_quota(&fixture, now(), Some(Fable)).unwrap().known);
    let sibling = raw(json!("bad"), json!(RESET));
    let exhausted = raw(json!(100), json!(RESET));
    for raw in [[sibling.clone(), exhausted.clone()], [exhausted, sibling]] {
        fixture["rate_limits"]["limits"] = json!(raw);
        let q = parse_quota(&fixture, now(), Some(Fable)).unwrap();
        assert!(q.known && !q.eligible);
    }
}

#[test]
fn preserves_fresh_exhaustion_beside_malformed_window() {
    for (session, weekly) in [(100, 101), (101, 100)] {
        let payload = rates(json!({
            "five_hour":{"utilization":session,"resets_at":RESET},
            "seven_day":{"utilization":weekly,"resets_at":RESET},
        }));
        let q = parse_quota(&payload, now(), None).unwrap();
        assert!(q.known && !q.eligible && !can_launch_explicit(&q));
    }
    let payload =
        rates(json!({"five_hour": {"utilization":100,"resets_at":"2026-09-12T11:00:00Z"}}));
    assert!(can_launch_explicit(
        &parse_quota(&payload, now(), None).unwrap()
    ));
}

#[test]
fn unknown_raw_weekly_scope_blocks_a_named_model() {
    let payload = rates(json!({
        "five_hour":{"utilization":0},
        "limits":[{
            "kind":"weekly_scoped","percent":100,"resets_at":RESET,
            "scope":{"model":{"display_name":"fixture-future-model"}},
        }],
    }));
    let quota = parse_quota(&payload, now(), Some(Sonnet)).unwrap();
    assert!(quota.subscription && quota.known && !quota.eligible);
    assert!(!can_launch_explicit(&quota));
}

#[test]
fn model_exhaustion_stays_known_beside_malformed_unknown_scope() {
    let payload = rates(json!({
        "five_hour":{"utilization":0},
        "model_scoped":[
            {"display_name":"Fable","utilization":100,"resets_at":RESET},
            {"display_name":"fixture-future-model","utilization":101,"resets_at":"bad"},
        ],
    }));
    let quota = parse_quota(&payload, now(), Some(Fable)).unwrap();
    assert!(quota.subscription && quota.known && !quota.eligible);
    assert!(!can_launch_explicit(&quota));
}

#[test]
fn canonical_projection_only_keeps_permitted_fields_and_deduplicates() {
    let reset_at = "2026-09-13T00:00:00.123Z";
    let reset_local = "2026-09-12T20:00:00.123-04:00";
    for unknown in [
        json!("future-fixture-secret"),
        Value::Null,
        json!(false),
        json!("v".repeat(129)),
    ] {
        let payload = json!({
            "subscription_type":" Enterprise ", "rate_limits_available":true, "secret":"fixture-key",
            "rate_limits":{
                "five_hour":{"display_name":"fixture-untrusted","utilization":0,"resets_at":null,"token":"fixture-secret"},
                "seven_day":{"utilization":21,"resets_at":reset_local},
                "model_scoped":[
                    {"display_name":"Fable","utilization":50,"resets_at":reset_at},
                    {"display_name":unknown,"utilization":100,"resets_at":reset_at}
                ],
                "limits":[
                    {"kind":"weekly_scoped","percent":50,"resets_at":reset_local,"scope":{"model":{"display_name":"Fable"}}},
                    {"kind":"weekly_scoped","percent":100,"resets_at":reset_local,"scope":{"model":{"display_name":unknown}}},
                    {"kind":"ignored","percent":100,"token":"fixture-secret"}
                ]
            }
        });
        let projection = sanitize(&payload, now()).unwrap();
        let snapshot = serde_json::to_value(projection.usage).unwrap();
        let encoded = snapshot.to_string();
        assert!(projection.subscription && projection.usable);
        assert!(!encoded.contains("fixture"));
        assert_eq!(snapshot["subscription_type"], "pro");
        assert_eq!(snapshot["rate_limits"]["limits"], Value::Null);
        assert_eq!(snapshot["rate_limits"]["seven_day"]["resets_at"], reset_at);
        let rows = snapshot["rate_limits"]["model_scoped"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["display_name"], "Fable");
        assert!(rows[1..].iter().all(|row| row["display_name"] == "unknown"));
        let reread = sanitize(&snapshot, now()).unwrap();
        assert_eq!(serde_json::to_value(reread.usage).unwrap(), snapshot);
        assert!(reread.usable && reread.known_models == projection.known_models);
    }
}

#[test]
fn enforces_combined_window_budget() {
    let model = json!({"display_name":"Fable","utilization":0,"resets_at":null});
    let raw =
        json!({"kind":"weekly_scoped","percent":0,"scope":{"model":{"display_name":"Fable"}}});
    let mut payload = rates(
        json!({"five_hour":{"utilization":0},"model_scoped": vec![model; 64], "limits":vec![raw.clone(); 64]}),
    );
    let projection = sanitize(&payload, now()).unwrap();
    assert!(projection.usable);
    let snapshot = serde_json::to_value(projection.usage).unwrap();
    assert!(sanitize(&snapshot, now()).is_ok());
    payload["rate_limits"]["limits"]
        .as_array_mut()
        .unwrap()
        .push(raw);
    assert!(sanitize(&payload, now()).is_err());
    payload["rate_limits"]["limits"] = json!(vec![json!({"kind":"ignored"}); 129]);
    assert!(sanitize(&payload, now()).is_err());
}

#[test]
fn projects_window_details_and_exact_resets() {
    let fractional = "2099-01-01T00:00:00.456Z";
    let payload = rates(json!({
        "five_hour":{"utilization":5,"resets_at":"2026-09-12T11:00:00Z"},
        "seven_day":{"utilization":31,"resets_at":fractional},
        "seven_day_oauth_apps":{"utilization":22,"resets_at":RESET},
        "seven_day_opus":{"utilization":24,"resets_at":RESET},
        "seven_day_sonnet":{"utilization":40,"resets_at":RESET},
        "model_scoped":[
            {"display_name":"Fable","utilization":"bad","resets_at":RESET},
            {"display_name":"Sonnet","utilization":44,"resets_at":RESET},
            {"display_name":"Haiku","utilization":12,"resets_at":RESET},
            {"display_name":"Fixture unknown","utilization":75,"resets_at":RESET},
            {"display_name":"Opus","utilization":54,"resets_at":RESET}
        ]
    }));
    let projected = sanitize(&payload, now()).unwrap();
    let windows = usage_windows(&projected.usage, now());
    let lookup = |label| windows.iter().find(|window| window.label == label).unwrap();
    for (label, remaining) in [
        ("Weekly (all models)", 69.0),
        ("Weekly (OAuth apps)", 78.0),
        ("Weekly (Opus #1)", 76.0),
        ("Weekly (Opus #2)", 46.0),
        ("Weekly (Sonnet #1)", 60.0),
        ("Weekly (Sonnet #2)", 56.0),
        ("Weekly (Haiku)", 88.0),
        ("Weekly (other reported model 1)", 25.0),
    ] {
        assert_eq!(lookup(label).remaining_percent, Some(remaining));
    }
    assert_eq!(
        lookup("Weekly (Fable)").unavailable.as_deref(),
        Some("malformed utilization")
    );
    assert_eq!(
        lookup("Current session").unavailable.as_deref(),
        Some("window expired")
    );
    assert_eq!(
        lookup("Weekly (all models)").reset_for_state,
        Some(at(fractional))
    );
    assert_eq!(
        lookup("Weekly (all models)").resets_at.as_deref(),
        Some(RESET)
    );

    let projected = sanitize(&rates(json!({"five_hour":{"utilization":0}})), now()).unwrap();
    let windows = usage_windows(&projected.usage, now());
    assert_eq!(windows[1].unavailable.as_deref(), Some("not reported"));
    assert_eq!(windows[2].unavailable.as_deref(), Some("not reported"));
}

#[test]
fn validates_timestamp_types_and_normalizes_fractional_numeric_resets() {
    use crate::timestamp::reset;
    assert_eq!(
        reset(&json!(-0.25)),
        Ok(Some(UNIX_EPOCH - Duration::from_millis(250)))
    );
    assert_eq!(
        reset(&json!(1.125)),
        Ok(Some(UNIX_EPOCH + Duration::from_millis(1125)))
    );
    assert_eq!(reset(&json!("")), Ok(None));
    for invalid in [
        json!(false),
        json!("1"),
        json!(253_402_300_800.0),
        json!(-62_167_219_201.0),
    ] {
        assert!(reset(&invalid).is_err());
    }
}
