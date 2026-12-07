use std::cell::Cell;
use std::io::ErrorKind;
use std::time::{Duration, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind::*};
use codator_core::quota::{ModelFamily, ModelFamily::*, can_launch_explicit};
use codator_core::state::{AuthStatus, Loaded, MemoryStateIo, StateIo};
use codator_core::status::ProbeOutcome;
use serde_json::{Value, json};

use super::{RESET, at, complete, now, rates};
use crate::native::NativeProbeError;
use crate::probe_state::run;

fn memory_account() -> Account {
    Account {
        provider: Provider::Claude,
        name: "work".into(),
        account_dir: "/fixture/claude/work".into(),
        native_dir: "/fixture/claude/work/native".into(),
    }
}

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn step(
    io: &MemoryStateIo,
    account: &Account,
    clock: SystemTime,
    model: Option<ModelFamily>,
    force: bool,
    result: Result<Value, ProbeFailure>,
) -> ProbeOutcome {
    run(
        None,
        io,
        account,
        model,
        force,
        &Cancel::new(),
        || clock,
        || result.map_err(Into::into),
    )
}

fn cached(
    io: &MemoryStateIo,
    account: &Account,
    clock: SystemTime,
    model: Option<ModelFamily>,
    force: bool,
) -> ProbeOutcome {
    run(
        None,
        io,
        account,
        model,
        force,
        &Cancel::new(),
        || clock,
        || panic!("cached observation started a probe"),
    )
}

fn raw(io: &MemoryStateIo, account: &Account) -> Value {
    serde_json::from_slice(&io.raw(account).unwrap()).unwrap()
}

#[test]
fn partial_observation_reuses_only_validated_model_allowances() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let payload = rates(json!({"five_hour":{"utilization":0},"model_scoped":[
        {"display_name":"Sonnet","utilization":20,"resets_at":RESET},
        {"display_name":"Fable","utilization":60,"resets_at":RESET},
        {"display_name":"Haiku","utilization":"bad","resets_at":RESET},
    ]}));
    let sonnet = step(&io, &account, now(), Some(Sonnet), false, Ok(payload));
    assert!(sonnet.quota.eligible && sonnet.quota.known);
    assert_eq!(sonnet.quota.headroom, 80.0);
    assert_eq!(sonnet.details.next_probe_at, Some(now() + secs(60)));
    let fable = cached(&io, &account, now() + secs(20), Some(Fable), false);
    assert!(fable.quota.eligible && fable.quota.known);
    assert_eq!(fable.quota.headroom, 40.0);
    for model in [None, Some(Haiku)] {
        let q = cached(&io, &account, now() + secs(20), model, false).quota;
        assert!(q.subscription && !q.eligible && !q.known && can_launch_explicit(&q));
    }
    let stored = raw(&io, &account);
    assert_eq!(stored["probe"]["outcome"], "unknown");
    assert_eq!(
        stored["probe"]["allowance_models"],
        json!(["opus", "sonnet", "fable"])
    );
}

#[test]
fn legacy_model_denials_only_apply_to_their_families() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let mut payload = complete(20.0, 20.0);
    for key in ["seven_day_opus", "seven_day_sonnet"] {
        payload["rate_limits"][key] = json!({"utilization":100,"resets_at":RESET});
    }
    assert!(
        step(&io, &account, now(), Some(Opus), false, Ok(payload))
            .quota
            .known
    );
    let probe = &raw(&io, &account)["probe"];
    assert_eq!(probe["denials"][0]["scope"], "opus");
    assert_eq!(probe["denials"][1]["scope"], "sonnet");
    for model in [None, Some(Opus), Some(Sonnet)] {
        let q = cached(&io, &account, now(), model, false).quota;
        assert!(q.subscription && q.known && !q.eligible);
    }
    for model in [Fable, Haiku] {
        assert!(
            cached(&io, &account, now(), Some(model), false)
                .quota
                .eligible
        );
    }
}

#[test]
fn unknown_scope_denial_applies_to_every_model_on_reload() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let mut payload = complete(20.0, 20.0);
    payload["rate_limits"]["model_scoped"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "display_name":"fixture-scope","utilization":100,"resets_at":RESET,
        }));
    let outcome = step(&io, &account, now(), Some(Sonnet), false, Ok(payload));
    assert!(outcome.quota.known && !can_launch_explicit(&outcome.quota));
    let state = raw(&io, &account);
    assert_eq!(state["probe"]["outcome"], "usable");
    assert_eq!(state["probe"]["denials"][0]["scope"], "unknown");
    assert!(!state.to_string().contains("fixture-scope"));
    let cached = cached(&io, &account, now() + secs(20), Some(Fable), false);
    assert!(cached.quota.known && !can_launch_explicit(&cached.quota));
}

#[test]
fn unusable_refreshes_keep_shared_denial_until_its_far_future_reset() {
    let account = memory_account();
    let resets = at(RESET);
    for reply in [
        Ok(rates(Value::Null)),
        Ok(json!([])),
        Err(ProbeFailure::new(Transport)),
    ] {
        let io = MemoryStateIo::default();
        let initial = step(&io, &account, now(), None, false, Ok(complete(100.0, 10.0)));
        assert!(initial.quota.known && !initial.quota.eligible);
        assert!(
            initial.details.known_exhausted.is_empty(),
            "visible windows represent current denials"
        );
        let later = now() + secs(6 * 60);
        let refreshed = step(&io, &account, later, Some(Fable), false, reply);
        assert!(refreshed.quota.known && !can_launch_explicit(&refreshed.quota));
        assert_eq!(
            refreshed.details.known_exhausted[0].until_for_state,
            Some(resets)
        );
        assert_eq!(refreshed.details.known_exhausted[0].claude_scope, "");
        assert!(
            cached(&io, &account, later + secs(1), Some(Opus), false)
                .quota
                .known
        );
        let expired = step(
            &io,
            &account,
            resets,
            Some(Opus),
            false,
            Ok(rates(Value::Null)),
        );
        assert!(!expired.quota.known);
        assert!(expired.details.known_exhausted.is_empty());
    }
}

#[test]
fn status_shows_model_specific_reset_and_retained_unshown_denial() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let mut payload = complete(85.0, 100.0);
    let session_reset = now() + secs(7200);
    payload["rate_limits"]["five_hour"] =
        json!({"utilization":100,"resets_at":crate::timestamp::format(session_reset)});
    let original = step(&io, &account, now(), Some(Opus), false, Ok(payload));
    assert_eq!(original.details.model, Some(Opus));
    assert_eq!(
        original
            .details
            .windows
            .iter()
            .find(|window| window.exhausted && window.claude_scope.is_empty())
            .unwrap()
            .reset_for_state,
        Some(session_reset)
    );
    assert!(
        original
            .details
            .windows
            .iter()
            .any(|window| window.exhausted && window.claude_scope == "Fable")
    );
    let mut partial = complete(31.0, 25.0);
    partial["rate_limits"]["model_scoped"][0]["utilization"] = json!("invalid");
    let later = now() + secs(10);
    let details = step(&io, &account, later, Some(Fable), true, Ok(partial)).details;
    let fable = details
        .windows
        .iter()
        .find(|window| window.claude_scope == "Fable")
        .unwrap();
    assert_eq!(fable.unavailable.as_deref(), Some("malformed utilization"));
    assert!(
        details
            .known_exhausted
            .iter()
            .any(|denial| denial.claude_scope == "Fable")
    );
}

#[test]
fn transport_and_rate_limit_keep_last_good_for_display_and_identity_for_explicit() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let initial = step(
        &io,
        &account,
        now(),
        Some(Opus),
        false,
        Ok(complete(31.0, 100.0)),
    );
    assert!(initial.quota.eligible);
    assert!(initial.details.last_good_windows.is_empty());
    let after = now() + secs(360);
    let transport = step(
        &io,
        &account,
        after,
        Some(Opus),
        false,
        Err(ProbeFailure::new(Transport)),
    );
    assert!(
        !transport.quota.known
            && !transport.quota.eligible
            && can_launch_explicit(&transport.quota)
    );
    assert_eq!(transport.quota.probe_failure, Some(Transport));
    assert_eq!(transport.details.observed_at, Some(now()));
    assert_eq!(transport.details.next_probe_at, Some(after + secs(60)));
    assert_eq!(
        transport.details.unavailable.as_deref(),
        Some("last probe failed (transport)")
    );
    assert!(transport.details.windows.is_empty());
    assert_eq!(
        transport.details.last_good_windows[1].remaining_percent,
        Some(69.0)
    );
    assert!(
        transport
            .details
            .last_good_windows
            .iter()
            .all(|w| w.stale_display && w.reset_for_state.is_none())
    );
    let fable = cached(&io, &account, after + secs(1), Some(Fable), false);
    assert!(fable.quota.known && !can_launch_explicit(&fable.quota));
    assert_eq!(fable.details.known_exhausted[0].scope, "Weekly (Fable)");

    let after = after + secs(60);
    let limited = step(
        &io,
        &account,
        after,
        Some(Opus),
        false,
        Ok(json!({
            "error":{"code":429,"headers":{"Retry-After":"23"},"message":"fixture-private-diagnostic"}
        })),
    );
    assert_eq!(limited.quota.probe_failure, Some(RateLimit));
    assert_eq!(limited.details.next_probe_at, Some(after + secs(923)));
    assert_eq!(
        limited.details.last_good_windows,
        transport.details.last_good_windows
    );
    assert!(!limited.quota.reason.contains("fixture"));
    assert!(!raw(&io, &account).to_string().contains("fixture"));
}

#[test]
fn native_auth_rejection_survives_refresh_failures_and_partial_data() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let denied = step(
        &io,
        &account,
        now(),
        Some(Opus),
        false,
        Ok(json!({"error":{"status":401}})),
    );
    assert_eq!(denied.details.auth_status, Some(AuthStatus::AuthExpired));
    assert_eq!(denied.details.next_probe_at, None);
    assert!(!can_launch_explicit(&denied.quota));
    assert_eq!(
        cached(&io, &account, now() + secs(10_000), None, false)
            .quota
            .probe_failure,
        Some(Auth)
    );
    cached(&io, &account, now() + secs(9), None, true);
    for (index, reply) in [
        Err(ProbeFailure::new(Transport)),
        Ok(json!({"error":"fixture-unrecognized"})),
        Ok(rates(Value::Null)),
        Ok(rates(json!({"five_hour":{"utilization":0}}))),
    ]
    .into_iter()
    .enumerate()
    {
        let after = now() + secs((index as u64 + 1) * 10);
        let checked = step(&io, &account, after, None, true, reply);
        assert_eq!(checked.quota.probe_failure, Some(Auth));
        assert_eq!(checked.details.auth_status, Some(AuthStatus::AuthExpired));
        assert_eq!(raw(&io, &account)["probe"]["outcome"], "auth");
    }
    let recovered = step(
        &io,
        &account,
        now() + secs(50),
        Some(Opus),
        true,
        Ok(complete(10.0, 100.0)),
    );
    assert!(recovered.quota.eligible);
    assert_eq!(recovered.details.auth_status, Some(AuthStatus::Ok));
    let state = raw(&io, &account);
    assert_eq!(state["auth"]["credential_fp"], Value::Null);
    assert_eq!(state["auth"]["struck_fp"], Value::Null);
}

#[test]
fn rate_deadlines_do_not_apply_padding_twice_and_force_obeys_refresh_fence() {
    let account = memory_account();
    for (retry_after, delay) in [(Value::Null, 900), (json!(0), 300), (json!(42), 942)] {
        let io = MemoryStateIo::default();
        let checked = step(
            &io,
            &account,
            now(),
            None,
            false,
            Ok(json!({
                "error":{"code":429,"retry_after":retry_after}
            })),
        );
        assert_eq!(checked.details.next_probe_at, Some(now() + secs(delay)));
        cached(&io, &account, now() + secs(delay - 1), None, false);
        cached(&io, &account, now() + secs(9), None, true);
        let forced = step(
            &io,
            &account,
            now() + secs(10),
            Some(Opus),
            true,
            Ok(complete(10.0, 100.0)),
        );
        assert!(forced.quota.eligible);
    }
}

#[test]
fn null_quota_and_transport_respect_one_minute_retry() {
    let account = memory_account();
    for result in [Ok(rates(Value::Null)), Err(ProbeFailure::new(Transport))] {
        let explicit = result.is_ok();
        let io = MemoryStateIo::default();
        let outcome = step(&io, &account, now(), Some(Opus), false, result);
        assert!(!outcome.quota.known && !outcome.quota.eligible);
        assert_eq!(can_launch_explicit(&outcome.quota), explicit);
        assert_eq!(outcome.details.next_probe_at, Some(now() + secs(60)));
        cached(&io, &account, now() + secs(59), None, false);
        assert!(
            step(
                &io,
                &account,
                now() + secs(60),
                Some(Opus),
                false,
                Ok(complete(10.0, 20.0))
            )
            .quota
            .eligible
        );
    }
}

#[test]
fn probe_scores_resets_when_native_completes() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let time = Cell::new(now());
    let mut payload = complete(10.0, 20.0);
    payload["rate_limits"]["five_hour"] =
        json!({"utilization":80,"resets_at":crate::timestamp::format(now()+secs(1))});
    let result = run(
        None,
        &io,
        &account,
        None,
        false,
        &Cancel::new(),
        || time.get(),
        || {
            time.set(now() + secs(2));
            Ok(payload)
        },
    );
    assert!(!result.quota.known && !result.quota.eligible);
    assert_eq!(result.details.observed_at, Some(now() + secs(2)));
    assert_eq!(result.details.next_probe_at, Some(now() + secs(60)));
    assert_eq!(
        result.details.windows[0].unavailable.as_deref(),
        Some("window expired")
    );
}

#[test]
fn cancelled_probe_keeps_durable_reservation_and_existing_auth() {
    let account = memory_account();
    for auth in [false, true] {
        let io = MemoryStateIo::default();
        if auth {
            step(
                &io,
                &account,
                now() - secs(60),
                None,
                false,
                Err(ProbeFailure::new(Auth)),
            );
        }
        let cancel = Cancel::new();
        let outcome = run(None, &io, &account, None, auth, &cancel, now, || {
            let state = raw(&io, &account);
            assert_eq!(
                state["probe"]["outcome"],
                if auth { "auth" } else { "reserved" }
            );
            assert_eq!(state["probe"]["allowance_models"], json!([]));
            cancel.cancel();
            Err(NativeProbeError::Cancelled)
        });
        assert!(outcome.cancelled && !can_launch_explicit(&outcome.quota));
        let cached = cached(&io, &account, now() + secs(59), None, false);
        assert!(!cached.quota.eligible && !can_launch_explicit(&cached.quota));
        if auth {
            assert_eq!(cached.quota.probe_failure, Some(Auth));
            assert_eq!(cached.details.auth_status, Some(AuthStatus::AuthExpired));
        } else {
            assert_eq!(
                cached.details.unavailable.as_deref(),
                Some("probe reservation is unresolved")
            );
            assert!(
                cached
                    .quota
                    .reason
                    .contains("Claude usage probe cooling down")
            );
        }
    }
}

#[test]
fn completed_exhaustion_and_auth_reply_are_persisted_before_returning_cancelled() {
    let account = memory_account();
    for (reply, expected) in [
        (Ok(complete(100.0, 10.0)), "usable"),
        (Ok(json!({"error":{"status":401}})), "auth"),
        (Err(ProbeFailure::new(Auth).into()), "auth"),
    ] {
        let io = MemoryStateIo::default();
        let cancel = Cancel::new();
        let outcome = run(None, &io, &account, Some(Opus), false, &cancel, now, || {
            cancel.cancel();
            reply
        });
        assert!(outcome.cancelled && !can_launch_explicit(&outcome.quota));
        assert_eq!(raw(&io, &account)["probe"]["outcome"], expected);
        let quota = cached(&io, &account, now() + secs(1), Some(Opus), false).quota;
        if expected == "auth" {
            assert_eq!(quota.probe_failure, Some(Auth));
        } else {
            assert!(quota.known && !quota.eligible);
            assert_eq!(raw(&io, &account)["probe"]["denials"][0]["scope"], "all");
        }
    }
}

#[test]
fn spent_generation_guards_block_every_probe_including_forced_refresh() {
    let account = memory_account();
    for auth in [
        json!({"status":"auth_dead", "struck_fp":"fixture-spent"}),
        json!({"status":"fate_unknown"}),
        json!({"status":"ok", "pending_refresh_fp":"fixture-pending"}),
    ] {
        for with_probe in [false, true] {
            let io = MemoryStateIo::default();
            step(
                &io,
                &account,
                now(),
                Some(Opus),
                false,
                Ok(complete(15.0, 20.0)),
            );
            let mut state = raw(&io, &account);
            state["auth"] = auth.clone();
            state["auth"]["since"] = json!(crate::timestamp::format(now()));
            if !with_probe {
                state.as_object_mut().unwrap().remove("probe");
            }
            let saved = serde_json::to_vec(&state).unwrap();
            io.put_raw(&account, saved.clone());
            for force in [false, true] {
                let result = cached(&io, &account, now() + secs(600), Some(Opus), force);
                assert_eq!(result.quota.probe_failure, Some(Auth));
                assert!(!can_launch_explicit(&result.quota));
                assert_eq!(io.raw(&account).unwrap(), saved);
            }
        }
    }
}

#[test]
fn failed_state_writes_fail_closed_and_keep_reservation_deadline() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    *io.fail_store.lock().unwrap() = Some(ErrorKind::PermissionDenied);
    let blocked = cached(&io, &account, now(), None, false);
    assert!(blocked.failed && !can_launch_explicit(&blocked.quota));
    *io.fail_store.lock().unwrap() = None;

    for response in [
        complete(10.0, 10.0),
        json!({"error":{"code":429,"retry_after":90}}),
        rates(
            json!({"five_hour":{"utilization":100,"resets_at":RESET},"model_scoped":vec![json!({});129]}),
        ),
    ] {
        io.remove(&account).unwrap();
        let result = run(
            None,
            &io,
            &account,
            None,
            false,
            &Cancel::new(),
            now,
            || {
                *io.fail_store.lock().unwrap() = Some(ErrorKind::PermissionDenied);
                Ok(response)
            },
        );
        assert!(!can_launch_explicit(&result.quota));
        assert_eq!(result.details.next_probe_at, Some(now() + secs(60)));
        assert!(
            result
                .quota
                .reason
                .contains(&crate::timestamp::format(now() + secs(60)))
        );
        *io.fail_store.lock().unwrap() = None;
        let stored = raw(&io, &account);
        assert_eq!(stored["probe"]["outcome"], "reserved");
        assert_eq!(stored["probe"]["allowance_models"], json!([]));
        assert_eq!(stored["probe"]["denials"], json!([]));
        assert!(!can_launch_explicit(
            &cached(&io, &account, now() + secs(20), None, false).quota
        ));
    }
}

#[test]
fn uncacheable_observation_preserves_proven_exhaustion_without_allowance() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let payload = rates(json!({
        "five_hour":{"utilization":100,"resets_at":RESET}, "model_scoped":vec![json!({});129]
    }));
    let out = step(&io, &account, now(), Some(Fable), false, Ok(payload));
    assert!(out.quota.known && !can_launch_explicit(&out.quota));
    let state = raw(&io, &account);
    assert_eq!(state["probe"]["outcome"], "malformed");
    assert_eq!(state["probe"]["denials"][0]["scope"], "all");
    assert_eq!(state["probe"]["snapshot"], Value::Null);
    assert!(
        cached(&io, &account, now() + secs(1), Some(Opus), false)
            .quota
            .known
    );
}

#[test]
fn invalid_v2_envelopes_and_provider_sections_reserve_without_probing() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    for invalid in [
        b"{".to_vec(),
        br#"{"schema_version":3,"provider":"claude"}"#.to_vec(),
        br#"{"schema_version":2,"provider":"claude","probe":{"outcome":"new_kind"}}"#.to_vec(),
    ] {
        io.put_raw(&account, invalid);
        let state = cached(&io, &account, now(), None, true);
        assert!(!state.quota.eligible);
        assert_eq!(state.details.next_probe_at, Some(now() + secs(60)));
        assert_eq!(raw(&io, &account)["probe"]["outcome"], "reserved");
    }
    let _ = step(
        &io,
        &account,
        now() + secs(60),
        Some(Opus),
        false,
        Ok(complete(20.0, 30.0)),
    );
    let valid = raw(&io, &account);
    for (field, invalid) in [
        ("next_probe_at", json!(RESET)),
        ("allowance_models", json!(["bogus-model"])),
        ("observed_at", json!(RESET)),
        (
            "snapshot",
            json!({"subscription_type":"max","rate_limits_available":true}),
        ),
    ] {
        let mut corrupt = valid.clone();
        corrupt["probe"][field] = invalid;
        io.put_raw(&account, serde_json::to_vec(&corrupt).unwrap());
        let rejected = cached(&io, &account, now() + secs(61), None, false);
        assert_eq!(rejected.details.next_probe_at, Some(now() + secs(121)));
        assert_eq!(raw(&io, &account)["probe"]["outcome"], "reserved");
    }
}

#[test]
fn stale_observation_is_not_corrupt_and_login_removing_probe_allows_immediate_refresh() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    step(
        &io,
        &account,
        now(),
        Some(Opus),
        false,
        Ok(complete(10.0, 20.0)),
    );
    let after = now() + secs(310);
    let result = step(
        &io,
        &account,
        after,
        Some(Opus),
        false,
        Err(ProbeFailure::new(Transport)),
    );
    assert_eq!(result.quota.probe_failure, Some(Transport));
    assert!(!result.quota.eligible && can_launch_explicit(&result.quota));
    assert_eq!(result.details.last_good_windows.len(), 3);

    let Loaded::Valid(mut file) = io.load(&account).unwrap() else {
        panic!("expected state")
    };
    file.probe = None;
    io.store(&account, &file).unwrap();
    assert!(
        step(
            &io,
            &account,
            after,
            Some(Opus),
            false,
            Ok(complete(10.0, 20.0))
        )
        .quota
        .eligible
    );
}

#[test]
fn rewrites_preserve_unknown_state_fields() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    step(
        &io,
        &account,
        now(),
        Some(Opus),
        false,
        Ok(complete(10.0, 100.0)),
    );
    let mut state = raw(&io, &account);
    let paths = [
        "/future",
        "/auth/future",
        "/probe/future",
        "/probe/denials/0/future",
        "/probe/snapshot/future",
        "/probe/snapshot/rate_limits/seven_day/future",
        "/probe/last_good/future",
        "/probe/last_good/windows/0/future",
    ];
    state["future"] = json!(1);
    state["auth"]["future"] = json!(1);
    state["probe"]["future"] = json!(1);
    state["probe"]["denials"][0]["future"] = json!(1);
    state["probe"]["snapshot"]["future"] = json!(1);
    state["probe"]["snapshot"]["rate_limits"]["seven_day"]["future"] = json!(1);
    state["probe"]["last_good"]["future"] = json!(1);
    state["probe"]["last_good"]["windows"][0]["future"] = json!(1);
    io.put_raw(&account, serde_json::to_vec(&state).unwrap());
    assert!(
        cached(&io, &account, now(), Some(Opus), false)
            .quota
            .eligible
    );
    assert!(
        step(
            &io,
            &account,
            now() + secs(10),
            Some(Opus),
            true,
            Ok(complete(20.0, 100.0))
        )
        .quota
        .eligible
    );
    let updated = raw(&io, &account);
    for path in paths {
        assert_eq!(updated.pointer(path), Some(&json!(1)), "{path}");
    }
}

#[test]
fn failed_denial_write_keeps_original_subscription_expiry() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let original = step(
        &io,
        &account,
        now(),
        Some(Sonnet),
        false,
        Ok(complete(10.0, 20.0)),
    );
    assert!(original.quota.eligible);
    let expiry = raw(&io, &account)["probe"]["subscription_until"].clone();
    let after = now() + secs(301);
    let payload = rates(
        json!({"five_hour":{"utilization":100,"resets_at":RESET},"model_scoped":vec![json!({});129]}),
    );
    let out = run(
        None,
        &io,
        &account,
        Some(Sonnet),
        false,
        &Cancel::new(),
        || after,
        || {
            *io.fail_store.lock().unwrap() = Some(ErrorKind::PermissionDenied);
            Ok(payload)
        },
    );
    assert!(out.quota.known && !can_launch_explicit(&out.quota));
    let durable = raw(&io, &account);
    assert_eq!(durable["probe"]["subscription_until"], expiry);
    assert_eq!(durable["probe"]["outcome"], "reserved");
    assert_eq!(durable["probe"]["denials"], json!([]));
    let reread = cached(&io, &account, after + secs(1), None, false);
    assert!(!can_launch_explicit(&reread.quota));
    assert_eq!(reread.details.next_probe_at, Some(after + secs(60)));
}

#[test]
fn stale_reservation_shows_denial_without_reviving_snapshot() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    step(
        &io,
        &account,
        now(),
        Some(Opus),
        false,
        Ok(complete(20.0, 100.0)),
    );
    let after = now() + secs(420);
    let cancel = Cancel::new();
    let interrupted = run(
        None,
        &io,
        &account,
        Some(Opus),
        false,
        &cancel,
        || after,
        || {
            cancel.cancel();
            Err(NativeProbeError::Cancelled)
        },
    );
    assert!(interrupted.cancelled);
    let checked = cached(&io, &account, after + secs(1), Some(Opus), false);
    assert!(!checked.quota.eligible && !can_launch_explicit(&checked.quota));
    assert!(checked.details.windows.is_empty() && checked.details.last_good_windows.is_empty());
    assert_eq!(checked.details.known_exhausted[0].claude_scope, "Fable");
    assert_eq!(
        checked.details.unavailable.as_deref(),
        Some("probe reservation is unresolved")
    );
}

#[test]
fn full_combined_window_budget_round_trips_as_usable() {
    let account = memory_account();
    let io = MemoryStateIo::default();
    let mut payload = complete(20.0, 20.0);
    payload["rate_limits"]["model_scoped"] = json!(vec![
        json!({
            "display_name":"Fable","utilization":20,"resets_at":RESET,
        });
        100
    ]);
    payload["rate_limits"]["limits"] = json!(vec![
        json!({
            "kind":"weekly_scoped","percent":20,"resets_at":RESET,
            "scope":{"model":{"display_name":"fixture-scope"}},
        });
        28
    ]);
    assert!(
        step(&io, &account, now(), Some(Sonnet), false, Ok(payload))
            .quota
            .eligible
    );
    let state = raw(&io, &account);
    assert_eq!(
        state["probe"]["snapshot"]["rate_limits"]["model_scoped"]
            .as_array()
            .unwrap()
            .len(),
        128
    );
    assert!(
        cached(&io, &account, now() + secs(1), Some(Sonnet), false)
            .quota
            .eligible
    );
}
