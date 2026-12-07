use codator_core::account::{Account, Provider};
use codator_core::quota::{Candidate, Quota, can_launch_explicit};
use codator_core::status::ProbeOutcome;
use codator_core::store::{AccountEntry, Store};

pub fn profile(
    accounts: Vec<AccountEntry>,
    provider: Provider,
    name: &str,
) -> Result<Account, String> {
    accounts
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| format!("no {provider} account named {name:?}"))?
        .account
        .map_err(|_| "selected profile has an unsafe native directory".into())
}

pub fn validate_profile(store: &Store, account: &Account) -> Result<(), String> {
    store
        .native_dir(account)
        .map(|_| ())
        .map_err(|_| "selected profile has an unsafe native directory".into())
}

pub fn explicit_candidate(account: Account, outcome: ProbeOutcome) -> Result<Candidate, String> {
    let quota = outcome.quota;
    if outcome.failed && !quota.subscription {
        return Err(verification_error(
            "cannot verify the selected subscription profile",
            &quota,
        ));
    }
    if outcome.failed && quota.known {
        return Err(verification_error(
            "cannot verify usage for the selected subscription profile",
            &quota,
        ));
    }
    if !quota.subscription {
        return Err(verification_error(
            "selected profile is not verified as a subscription account",
            &quota,
        ));
    }
    if !can_launch_explicit(&quota) {
        return Err(format!("selected account is ineligible: {}", quota.reason));
    }
    Ok(Candidate { account, quota })
}

pub fn automatic_candidate(account: Account, outcome: ProbeOutcome) -> Result<Candidate, String> {
    let quota = outcome.quota;
    if outcome.failed || !quota.subscription || !quota.eligible {
        return Err(format!("{}: {}", account.name, quota_reason(&quota)));
    }
    Ok(Candidate { account, quota })
}

pub const CLAUDE_RETRY_PREFIX: &str = "Claude usage probe cooling down; retry after ";

fn quota_reason(quota: &Quota) -> &str {
    if quota.reason.is_empty() {
        "usage unknown"
    } else if quota.probe_failure.is_some()
        || quota.reason.contains(CLAUDE_RETRY_PREFIX)
        || (quota.known && !quota.eligible)
    {
        &quota.reason
    } else {
        "usage unknown"
    }
}

fn verification_error(message: &str, quota: &Quota) -> String {
    if quota.probe_failure.is_some() || quota.reason.contains(CLAUDE_RETRY_PREFIX) {
        format!("{message}: {}", quota.reason)
    } else {
        message.into()
    }
}
