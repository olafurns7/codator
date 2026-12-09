use codator_core::agy::{self, Cache, NOT_FOUND, NOT_UNDERSTOOD, Outcome, UNRECOGNISED, decode};
use codator_core::process::Bounded;
use codator_core::status::{STATUS_SCHEMA_VERSION, StatusReport};
use serde_json::{Value, json};
use std::time::Duration;

const MARK: &str = "MARK-a9\x1b[31m";

fn run(code: i32, stdout: &Value, stderr: &str) -> Bounded {
    let stdout = match stdout {
        Value::String(raw) => raw.clone().into_bytes(),
        value => value.to_string().into_bytes(),
    };
    Bounded::Exited {
        code: Some(code),
        stdout,
        stderr: stderr.as_bytes().to_vec(),
    }
}

/// A made-up reply with markers in every free-text field Codator must not keep.
fn reply(status: Value, groups: Value) -> Value {
    json!({"status": status, "conversation_id": "", "num_turns": 0, "response": MARK,
        "error": MARK, "usage": {"total_tokens": 0},
        "command": {"name": MARK, "data": {"description": MARK, "groups": groups}}})
}

fn bucket(name: &str, fraction: Value, reset: &str) -> Value {
    json!({"id": MARK, "name": format!("{name} {MARK}"), "description": MARK,
        "remaining_fraction": fraction, "reset_time": reset, "window": MARK})
}

fn group(name: &str, buckets: Vec<Value>) -> Value {
    json!({"name": format!("{name} {MARK}"), "description": MARK, "buckets": buckets})
}

fn good() -> Value {
    let gemini = group(
        "Gemini Models",
        vec![
            bucket("Weekly", json!(0.25), "2026-12-12T00:00:00Z"),
            bucket("5-hour", json!(0), "2026-12-09T14:00:00+02:00"),
        ],
    );
    reply(json!("SUCCESS"), json!([gemini, group("Claude", vec![])]))
}

fn outcome(run: &Bounded) -> Outcome {
    decode(run).0
}

#[test]
fn decode_rules_apply_in_order() {
    let usable = |status: &str| {
        outcome(&run(
            0,
            &reply(json!(status), good()["command"]["data"]["groups"].clone()),
            "",
        ))
    };
    assert!(matches!(usable("success"), Outcome::Usable(_)));
    assert!(matches!(usable("Done"), Outcome::Usable(_)));
    assert_eq!(outcome(&Bounded::Cancelled), Outcome::Cancelled);
    for failed in [Bounded::TimedOut, Bounded::Overflow] {
        assert_eq!(outcome(&failed), Outcome::Failed(agy::FAILED));
    }
    assert_eq!(outcome(&Bounded::SpawnFailed), Outcome::Failed(NOT_FOUND));
    let verify = format!("{MARK} Verify your account {MARK}");
    assert_eq!(outcome(&run(1, &good(), &verify)), Outcome::Verify);
    assert_eq!(
        outcome(&run(1, &good(), MARK)),
        Outcome::Failed(agy::FAILED)
    );
    for raw in ["not json", "[1]", ""] {
        assert_eq!(
            outcome(&run(0, &json!(raw), &verify)),
            Outcome::Layout(NOT_UNDERSTOOD)
        );
    }
    let mut error = good();
    error["status"] = json!("ERROR");
    assert_eq!(
        outcome(&run(0, &error, &verify)),
        Outcome::Failed(agy::FAILED)
    );
    error["error"] = json!({"message": verify});
    assert_eq!(outcome(&run(0, &error, "")), Outcome::Verify);
    for status in [json!("FAILED"), json!(null), json!(1)] {
        let mut other = good();
        other["status"] = status;
        assert_eq!(outcome(&run(0, &other, "")), Outcome::Layout(UNRECOGNISED));
    }
    for groups in [json!(null), json!([]), json!({"a": 1})] {
        let reply = reply(json!("OK"), groups);
        assert_eq!(
            outcome(&run(0, &reply, "")),
            Outcome::Layout(NOT_UNDERSTOOD)
        );
    }
    let unreadable = [
        vec![],
        vec![bucket("Weekly", json!(0), ""), bucket("5h", json!("x"), "")],
        vec![bucket("Weekly", json!(1.5), "")],
        vec![json!({"name": "Requests", "remaining_amount": 40})],
    ];
    let groups: Vec<_> = unreadable.into_iter().map(|b| group("Gemini", b)).collect();
    let Outcome::Usable(groups) = outcome(&run(0, &reply(json!("OK"), json!(groups)), "")) else {
        panic!("groups are usable")
    };
    assert!(groups.iter().all(|group| group.windows.is_none()));
}

#[test]
fn labels_are_fixed_and_repeats_are_numbered() {
    let names = [
        "Gemini 3 Pro",
        "GEMINI flash",
        "Claude Opus",
        "Anthropic",
        "Partner",
        "GPT-OSS",
    ];
    let buckets = [
        "Weekly limit",
        "5-hour",
        "5 HOUR",
        "per 5h",
        "Daily",
        "Requests",
    ];
    let mut buckets: Vec<_> = buckets.iter().map(|n| bucket(n, json!(0.5), "x")).collect();
    buckets.push(json!({"name": "Other", "window": "1 week", "remaining_fraction": 1}));
    let groups: Vec<_> = names.iter().map(|n| group(n, buckets.clone())).collect();
    let (Outcome::Usable(groups), check) = decode(&run(0, &reply(json!("OK"), json!(groups)), ""))
    else {
        panic!("usable")
    };
    let labels: Vec<_> = groups.iter().map(|g| g.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "gemini",
            "gemini-2",
            "partner",
            "partner-2",
            "partner-3",
            "other"
        ]
    );
    let windows: Vec<_> = groups[0]
        .windows
        .iter()
        .flatten()
        .map(|w| w.label.as_str())
        .collect();
    assert_eq!(
        windows,
        [
            "weekly", "5h", "5h-2", "5h-3", "limit-1", "limit-2", "weekly-2"
        ]
    );
    for (key, count) in [
        ("groups", 6),
        ("group_partner", 3),
        ("bucket_other", 12),
        ("reset_other", 36),
    ] {
        assert_eq!(check.counts[key], count, "{key}");
    }
    assert_eq!(
        (
            check.counts["window_present"],
            check.counts["reset_missing"]
        ),
        (42, 6)
    );
}

#[test]
fn freshness_follows_reads_failures_and_resets() {
    let t0 = agy::parse_time("2026-12-09T11:00:00Z").unwrap();
    let at = |minutes: u64| t0 + Duration::from_secs(minutes * 60);
    let mut cache = Cache::default();
    let idle = cache.rows(t0, "no reading yet");
    assert_eq!(
        (idle[0].account.as_str(), idle[0].reason.as_deref()),
        ("agy", Some("no reading yet"))
    );
    let read = |cache: &mut Cache, reply: &Bounded, now| {
        let (outcome, check) = decode(reply);
        cache.record(outcome, check, now);
    };
    read(&mut cache, &run(0, &good(), ""), t0);
    let rows = cache.rows(at(1), "");
    assert_eq!(
        (rows[0].state, rows[0].headroom_percent),
        ("exhausted", Some(0.0))
    );
    assert_eq!(
        rows[0].available_at.as_deref(),
        Some("2026-12-09T12:00:00Z")
    );
    assert_eq!(
        (rows[1].account.as_str(), rows[1].reason.as_deref()),
        ("partner", Some(agy::UNREADABLE))
    );
    read(&mut cache, &Bounded::TimedOut, at(2));
    let stale = &cache.rows(at(2), "")[0];
    assert_eq!(
        (stale.state, stale.reason.as_deref()),
        ("unknown", Some("stale since 11:02Z"))
    );
    assert!(stale.windows.is_empty() && stale.headroom_percent.is_none());
    assert!(stale.last_good_windows.iter().all(|w| w.stale_display));
    assert_eq!(stale.observed_at.as_deref(), Some("2026-12-09T11:00:00Z"));
    // A second failure inside the six minutes keeps the first onset.
    read(&mut cache, &run(0, &json!("not json"), ""), at(3));
    assert_eq!(
        cache.rows(at(3), "")[0].reason.as_deref(),
        Some("stale since 11:02Z")
    );
    let mut later = good();
    later["command"]["data"]["groups"][0]["buckets"][1]["remaining_fraction"] = json!(0.5);
    later["command"]["data"]["groups"][0]["buckets"][0]["reset_time"] =
        json!("2026-12-09T11:05:00Z");
    read(&mut cache, &run(0, &later, ""), at(3));
    let current = &cache.rows(at(4), "")[0];
    assert_eq!(
        (current.state, current.headroom_percent),
        ("available", Some(25.0))
    );
    assert_eq!(
        cache.rows(at(5), "")[0].reason.as_deref(),
        Some("stale since 11:05Z")
    );
    read(&mut cache, &run(0, &good(), ""), at(10));
    assert_eq!(cache.rows(at(15), "")[0].state, "exhausted");
    assert_eq!(
        cache.rows(at(16), "")[0].reason.as_deref(),
        Some("stale since 11:16Z")
    );
    read(
        &mut cache,
        &run(1, &json!(""), "Verify your account"),
        at(17),
    );
    assert!(cache.verify());
    assert_eq!(
        cache.rows(at(17), "")[0].reason.as_deref(),
        Some("agy asks to verify the account; stale since 11:16Z")
    );
}

#[test]
fn verify_reason_shows_on_unreadable_rows() {
    let now = agy::parse_time("2026-12-09T11:00:00Z").unwrap();
    let counts = vec![json!({"name": "Requests", "remaining_amount": 40})];
    let reply = reply(json!("OK"), json!([group("Gemini", counts)]));
    let mut cache = Cache::default();
    let (outcome, check) = decode(&run(0, &reply, ""));
    cache.record(outcome, check, now);
    assert_eq!(
        cache.rows(now, "")[0].reason.as_deref(),
        Some(agy::UNREADABLE)
    );
    let (outcome, check) = decode(&run(1, &json!(""), "Verify your account"));
    cache.record(outcome, check, now + Duration::from_secs(60));
    let rows = cache.rows(now + Duration::from_secs(60), "");
    assert_eq!(rows[0].reason.as_deref(), Some(agy::VERIFY));
}

#[test]
fn reset_keeps_fractional_seconds() {
    let at = |text: &str| agy::parse_time(text).unwrap();
    let buckets = vec![bucket("5h", json!(0), "2026-12-09T12:00:00.900Z")];
    let reply = reply(json!("OK"), json!([group("Gemini", buckets)]));
    let mut cache = Cache::default();
    let (outcome, check) = decode(&run(0, &reply, ""));
    cache.record(outcome, check, at("2026-12-09T11:58:00Z"));
    let saved = serde_json::to_string(&cache).unwrap();
    assert!(saved.contains("2026-12-09T12:00:00.9Z"), "{saved}");
    let row = &cache.rows(at("2026-12-09T12:00:00.5Z"), "")[0];
    assert_eq!(
        (row.state, row.available_at.as_deref()),
        ("exhausted", Some("2026-12-09T12:00:01Z"))
    );
    assert_eq!(
        row.windows[0].resets_at.as_deref(),
        Some("2026-12-09T12:00:01Z")
    );
    let row = &cache.rows(at("2026-12-09T12:00:00.9Z"), "")[0];
    assert_eq!(row.state, "unknown");
}

#[test]
fn report_json_keeps_no_reply_text() {
    let now = agy::parse_time("2026-12-09T11:00:00Z").unwrap();
    let mut cache = Cache::default();
    let mut reply = good();
    reply["conversation_id"] = json!(MARK);
    let (outcome, check) = decode(&run(0, &reply, MARK));
    assert_eq!(
        (check.conversation_id.as_str(), check.poll_evidence.as_str()),
        ("nonempty", "inconclusive")
    );
    cache.record(outcome, check, now);
    let report = StatusReport {
        schema_version: STATUS_SCHEMA_VERSION,
        generated_at: agy::timestamp(now),
        evaluated_model: None,
        providers: vec![agy::provider("ok", None)],
        accounts: cache.rows(now, ""),
        agy_check: cache.agy_check.clone(),
    };
    let wire = serde_json::to_string(&report).unwrap();
    let back = serde_json::from_str::<StatusReport>(&wire).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), wire);
    assert_eq!(back.accounts[0].windows.len(), 2);
    let saved = serde_json::to_string(&cache).unwrap();
    assert_eq!(serde_json::from_str::<Cache>(&saved).unwrap(), cache);
    for text in [&wire, &saved] {
        for marker in ["MARK", "\\u001b", "\x1b[", "Models", "Weekly"] {
            assert!(!text.contains(marker), "{marker} in {text}");
        }
    }
    assert!(wire.contains(r#""account":"gemini""#) && wire.contains(r#""label":"weekly""#));
}

#[test]
fn evidence_needs_explicit_zero_counters_and_an_empty_conversation() {
    let evidence = |run: &Bounded| {
        let check = decode(run).1;
        (check.poll_evidence.clone(), check)
    };
    let (eligible, check) = evidence(&run(0, &good(), ""));
    assert_eq!(eligible, "eligible", "{check:?}");
    let classes = serde_json::to_string(&check).unwrap();
    assert!(
        !classes.contains("MARK") && !classes.contains("\\u001b"),
        "{classes}"
    );
    assert_eq!(
        (check.status_word.as_str(), check.conversation_id.as_str()),
        ("success", "empty")
    );
    let mut error = json!({"status": "ERROR", "conversation_id": ""});
    assert_eq!(evidence(&run(0, &error, "")).1.num_turns, "missing");
    error["num_turns"] = json!("x");
    let (verdict, check) = evidence(&run(0, &error, ""));
    assert_eq!(
        (verdict.as_str(), check.num_turns.as_str()),
        ("inconclusive", "invalid")
    );
    assert!(
        check
            .evidence_reasons
            .contains(&"status not a success word".into())
    );
    assert_eq!(evidence(&run(0, &json!("{"), "")).1.json, "invalid");
    // Valid JSON that is not an object stays an unknown layout.
    let (verdict, check) = evidence(&run(0, &json!("[]"), ""));
    assert_eq!(
        (verdict.as_str(), check.json.as_str()),
        ("inconclusive", "valid")
    );
    let mut missing = good();
    missing.as_object_mut().unwrap().remove("conversation_id");
    let (verdict, check) = evidence(&run(0, &missing, ""));
    assert_eq!(
        (verdict.as_str(), check.evidence_reasons.as_slice()),
        (
            "inconclusive",
            ["conversation_id not empty".to_owned()].as_slice()
        )
    );
    let mut tokens = good();
    tokens["usage"]["total_tokens"] = json!(12);
    let (verdict, check) = evidence(&run(0, &tokens, ""));
    assert_eq!(
        (verdict.as_str(), check.total_tokens.as_str()),
        ("inconclusive", "nonzero")
    );
    assert_eq!(evidence(&Bounded::TimedOut).1.exit, "timeout");
}
