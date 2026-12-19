use crate::signals::check_cancel;
use codator_core::account::Provider;
use codator_core::cancel::Cancel;
use codator_core::process::find_native;
use codator_core::store::Store;
use codator_provider_claude as claude;
use codator_provider_codex as codex;
use std::io::Write;
use std::time::SystemTime;

pub fn doctor(
    out: &mut dyn Write,
    provider: Option<Provider>,
    cancel: &Cancel,
) -> Result<(), String> {
    let mut failed = false;
    for provider in providers(provider.as_ref()) {
        check_cancel(cancel)?;
        let result = match find_native(*provider) {
            Ok(path) => {
                writeln!(out, "{provider}: installed ({})", path.display())
                    .map_err(|err| err.to_string())?;
                match provider {
                    Provider::Claude => {
                        claude_logins(out, SystemTime::now(), cancel)?;
                        true
                    }
                    Provider::Codex => codex_sandbox(out, cancel)?,
                }
            }
            Err(err) => {
                writeln!(out, "{provider}: missing native CLI ({err})")
                    .map_err(|err| err.to_string())?;
                false
            }
        };
        failed |= !result;
    }
    check_cancel(cancel)?;
    if failed {
        Err("selected checks need attention".into())
    } else {
        Ok(())
    }
}

fn claude_logins(out: &mut dyn Write, now: SystemTime, cancel: &Cancel) -> Result<(), String> {
    let Ok(store) = Store::open_existing_from_env() else {
        return Ok(());
    };
    let Ok(accounts) = store.accounts(Provider::Claude) else {
        return Ok(());
    };
    for entry in accounts {
        let expires = entry
            .account
            .as_ref()
            .ok()
            .and_then(|account| claude::login_expiry(&store, account, cancel));
        check_cancel(cancel)?;
        let text = if let Some(expires) = expires {
            let (mut text, warn) = claude::login_expiry_text(expires, now);
            if warn {
                text.push_str("; run: codator login claude ");
                text.push_str(&entry.name);
            }
            text
        } else {
            "login expiry unknown".into()
        };
        writeln!(out, "claude: account {} {text}", entry.name).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn codex_sandbox(out: &mut dyn Write, cancel: &Cancel) -> Result<bool, String> {
    match std::env::consts::OS {
        "linux" => return Ok(codex::doctor_linux_sandbox(out, cancel)),
        "macos" => writeln!(out, "codex: sandbox ready (macOS uses Seatbelt; bwrap is not required)"),
        platform => writeln!(
            out,
            "codex: sandbox prerequisites are not checked on {platform}; see https://learn.chatgpt.com/docs/sandboxing#prerequisites",
        ),
    }.map_err(|err| err.to_string())?;
    Ok(true)
}

pub(crate) fn providers(selected: Option<&Provider>) -> &[Provider] {
    selected.map_or(&Provider::ALL, std::slice::from_ref)
}
