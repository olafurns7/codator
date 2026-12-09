use codator_core::agy::{self, NOT_FOUND, NOT_UNDERSTOOD, Outcome, UNRECOGNISED, decode};
use codator_core::process::Bounded;
use serde_json::{Value, json};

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
