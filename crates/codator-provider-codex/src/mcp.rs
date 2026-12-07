use std::ffi::OsString;
use std::io::Write;
use std::os::fd::BorrowedFd;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use codator_core::account::{Account, Provider, valid_label};
use codator_core::cancel::Cancel;
use codator_core::env::current_env;
use codator_core::process::{find_native, probe_command};
use codator_core::store::Store;
use rustix::event::{PollFd, PollFlags};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::callback::{authorization_url, relay};
use crate::mcp_share::sync_shared_mcp;
use crate::rpc::{APP_SERVER, Rpc, RpcError, check_deadline, wait_ready};

const MINUTE: Duration = Duration::from_secs(60);
const CALLBACK_LIMIT: usize = 64 << 10;
const USAGE: &str =
    "expected mcp share or mcp login SERVER [--account NAME] [--timeout 30m] [--scopes SCOPE,...]";
const OPTIONS: &str = "invalid MCP login options";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpInvocation {
    Help,
    Share,
    Login {
        server: String,
        account: Option<String>,
        timeout: Duration,
        scopes: Vec<String>,
    },
}

pub fn parse_mcp_invocation(args: &[String]) -> Result<McpInvocation, String> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let (server, flags) = match args.as_slice() {
        ["share"] => return Ok(McpInvocation::Share),
        ["--help" | "-h"] | ["login" | "share", "--help" | "-h"] => return Ok(McpInvocation::Help),
        ["login", server, flags @ ..]
            if !server.is_empty()
                && !server.starts_with('-')
                && !server.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            (*server, flags)
        }
        _ => return Err(USAGE.into()),
    };
    let mut account = None;
    let mut scope_arg = "";
    let mut nanos = 30 * 60 * 1_000_000_000;
    let mut flags = flags.iter().copied();
    while let Some(flag) = flags.next() {
        if flag == "--" && flags.len() == 0 {
            break;
        }
        let flag = flag
            .strip_prefix("--")
            .or_else(|| flag.strip_prefix('-'))
            .ok_or(OPTIONS)?;
        let (key, attached) = flag
            .split_once('=')
            .map_or((flag, None), |(key, value)| (key, Some(value)));
        if matches!(key, "h" | "help") {
            return Ok(McpInvocation::Help);
        }
        let value = attached.or_else(|| flags.next()).ok_or(OPTIONS)?;
        match key {
            "account" => account = Some(value),
            "scopes" => scope_arg = value,
            "timeout" => nanos = parse_duration_nanos(value).ok_or(OPTIONS)?,
            _ => return Err(OPTIONS.into()),
        }
    }
    if account.is_some_and(|name| !valid_label(name)) {
        return Err("--account needs a valid profile name".into());
    }
    if !(1_000_000_000..=86_400_000_000_000).contains(&nanos) || nanos % 1_000_000_000 != 0 {
        return Err("--timeout must be whole seconds between 1s and 24h".into());
    }
    let mut scopes = Vec::new();
    if !scope_arg.is_empty() {
        for scope in scope_arg.split(',').map(str::trim) {
            if scope.is_empty()
                || scope
                    .bytes()
                    .any(|b| !(33..=126).contains(&b) || matches!(b, b'"' | b'\\'))
            {
                return Err("--scopes needs comma-separated OAuth scope names".into());
            }
            scopes.push(scope.to_owned());
        }
    }
    Ok(McpInvocation::Login {
        server: server.to_owned(),
        account: account.map(str::to_owned),
        timeout: Duration::from_nanos(nanos as u64),
        scopes,
    })
}

fn parse_duration_nanos(value: &str) -> Option<i128> {
    let negative = value.starts_with('-');
    let mut rest = value.strip_prefix(['+', '-']).unwrap_or(value);
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut sum = 0_i128;
    while !rest.is_empty() {
        let whole_end = rest.find(|c: char| !c.is_ascii_digit())?;
        let whole = &rest[..whole_end];
        rest = &rest[whole_end..];
        let mut fractional = "";
        if let Some(tail) = rest.strip_prefix('.') {
            let frac_end = tail.find(|c: char| !c.is_ascii_digit())?;
            fractional = &tail[..frac_end];
            rest = &tail[frac_end..];
        }
        if whole.is_empty() && fractional.is_empty() {
            return None;
        }
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = match &rest[..unit_end] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return None,
        };
        let fraction = fractional.bytes().rev().fold(0_i128, |n, digit| {
            (n + i128::from(digit - b'0') * unit) / 10
        });
        let whole = if whole.is_empty() {
            0
        } else {
            whole.parse::<i128>().ok()?
        };
        sum = sum.checked_add(whole.checked_mul(unit)?.checked_add(fraction)?)?;
        rest = &rest[unit_end..];
    }
    let signed = if negative { -sum } else { sum };
    i64::try_from(signed).ok().map(i128::from)
}

fn clean_path(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if clean.has_root() || clean.file_name().is_some_and(|name| name != "..") =>
            {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    clean
}

fn login_account(
    store: &Store,
    name: Option<&str>,
    inherited_home: Option<&Path>,
    shared: bool,
) -> Result<Account, String> {
    let accounts = store.accounts(Provider::Codex)?;
    let count = accounts.len();
    let inherited_home = inherited_home
        .filter(|path| !path.as_os_str().is_empty())
        .map(clean_path);
    let mut fallback = None;
    for (index, entry) in accounts.into_iter().enumerate() {
        let matches = match (name, &inherited_home) {
            (Some(name), _) => entry.name == name,
            (None, Some(home)) => entry.account.as_ref().is_ok_and(|a| a.native_dir == *home),
            (None, None) => count == 1,
        };
        if matches {
            return entry
                .account
                .map_err(|_| "selected profile has an unsafe native directory".into());
        }
        if shared && name.is_none() && index == 0 {
            fallback = entry.account.ok();
        }
    }
    if let Some(account) = fallback {
        return Ok(account);
    }
    if let Some(name) = name {
        return Err(format!("no codex account named {name:?}"));
    }
    Err("choose a Codator profile with --account NAME, or run MCP login inside that profile's Codex session".into())
}

pub fn login_mcp(
    store: &Store,
    inv: &McpInvocation,
    input: BorrowedFd<'_>,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let McpInvocation::Login { account, .. } = inv else {
        return Err(USAGE.into());
    };
    if cancel.is_cancelled() {
        return Err("operation cancelled".into());
    }
    let shared = sync_shared_mcp(store, false, out, cancel)?;
    let inherited = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    let account = login_account(store, account.as_deref(), inherited.as_deref(), shared)?;
    let native = find_native(Provider::Codex)?;
    login_selected(store, (&account, shared), &native, inv, input, out, cancel)
}

fn login_selected(
    store: &Store,
    selection: (&Account, bool),
    native: &Path,
    inv: &McpInvocation,
    input: BorrowedFd<'_>,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let McpInvocation::Login { server, .. } = inv else {
        return Err(USAGE.into());
    };
    let (account, shared) = selection;
    let _lock = store
        .lock(Provider::Codex, &account.name)
        .map_err(|err| err.to_string())?;
    store
        .native_dir(account)
        .map_err(|_| "selected profile has an unsafe native directory")?;
    writeln!(
        out,
        "codator: MCP login for {server} using codex account {}",
        account.name
    )
    .map_err(|err| err.to_string())?;
    if shared {
        let _ = writeln!(
            out,
            "MCP credentials are shared by all Codator Codex accounts through the native keyring."
        );
    }
    run_login(native, account, inv, input, out, cancel)
}

fn rpc_error(error: RpcError, fallback: &str) -> String {
    if let Some(code) = error.rpc_code() {
        return format!(
            "Codex rejected the MCP login request (RPC {code}); check the server is configured in this profile and update Codex if needed"
        );
    }
    match error {
        RpcError::Cancelled => "operation cancelled",
        RpcError::Malformed => "Codex app-server returned an invalid or empty response",
        _ => fallback,
    }
    .into()
}

fn run_login(
    path: &Path,
    account: &Account,
    inv: &McpInvocation,
    input: BorrowedFd<'_>,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let McpInvocation::Login {
        server,
        timeout,
        scopes,
        ..
    } = inv
    else {
        return Err(USAGE.into());
    };
    if cancel.is_cancelled() {
        return Err("operation cancelled".into());
    }
    let mut rpc = Rpc::start(
        probe_command(path, &APP_SERVER.map(OsString::from))
            .env_clear()
            .envs(crate::env(Some(&account.native_dir), &current_env())),
    )
    .map_err(|_| "cannot start Codex app-server for MCP login")?;
    let deadline = Instant::now() + MINUTE;
    let result = rpc
        .request(
            "initialize",
            1,
            Some(json!({
                "clientInfo": {"name": "codator-mcp-login", "version": "0.1.0"},
                "capabilities": {"experimentalApi": true},
            })),
            deadline,
            cancel,
        )
        .map_err(|err| {
            rpc_error(
                err,
                "Codex app-server closed or timed out before initialization",
            )
        })?;
    if result["codexHome"].as_str().map(std::ffi::OsStr::new)
        != Some(account.native_dir.as_os_str())
    {
        return Err(
            "Codex app-server did not confirm the selected profile; update Codex if needed".into(),
        );
    }
    rpc.send("initialized", None, None, deadline, cancel)
        .map_err(|err| rpc_error(err, "cannot finish Codex app-server initialization"))?;
    let mut params = json!({"name": server, "timeoutSecs": timeout.as_secs()});
    if !scopes.is_empty() {
        params["scopes"] = json!(scopes);
    }
    rpc.send(
        "mcpServer/oauth/login",
        Some(2),
        Some(params),
        Instant::now() + MINUTE,
        cancel,
    )
    .map_err(|err| rpc_error(err, "cannot start Codex MCP OAuth login"))?;
    wait_oauth(&mut rpc, server, *timeout, input, out, cancel)
}

fn wait_oauth(
    rpc: &mut Rpc,
    server: &str,
    timeout: Duration,
    input: BorrowedFd<'_>,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let mut deadline = Instant::now() + MINUTE;
    let mut auth = None::<String>;
    let mut completion: Option<bool> = None;
    let mut callbacks = Callbacks::default();
    loop {
        let timed_out = if auth.is_none() {
            "Codex did not return an MCP authorization URL within one minute"
        } else {
            "MCP OAuth login timed out; start a new login for a fresh authorization URL"
        };
        check_deadline(deadline, cancel).map_err(|err| rpc_error(err, timed_out))?;
        if auth.is_some()
            && let Some(success) = completion
        {
            if !success {
                return Err("Codex reported MCP OAuth failure; start a fresh login and check the provider's consent and scopes".into());
            }
            return writeln!(out, "OAuth login completed and credentials saved by Codex. Reconnect the MCP server or restart the Codex session to load its tools. Tool access still depends on the provider's permissions.")
                .map_err(|err| err.to_string());
        }
        let event = rpc
            .try_message()
            .map_err(|err| rpc_error(err, "Codex app-server closed before confirming MCP login"))?;
        if let Some(event) = event {
            if auth.is_none() && event.id.as_u64() == Some(2) {
                let response = event.response().map_err(|err| {
                    rpc_error(err, "Codex returned an invalid MCP login response")
                })?;
                let url = response["authorizationUrl"]
                    .as_str()
                    .filter(|url| authorization_url(url))
                    .ok_or("Codex returned an invalid MCP authorization URL")?;
                writeln!(out, "Open this URL to authorize {server}:\n{url}\n\nOAuth callback timeout: {}. Keep this command running.\nIf your browser is on another machine, paste its full callback URL here.", go_duration(timeout))
                    .and_then(|_| out.flush()).map_err(|err| err.to_string())?;
                auth = Some(url.to_owned());
                deadline = Instant::now() + timeout + Duration::from_secs(10);
            } else if event.method.as_str() == Some("mcpServer/oauthLogin/completed") {
                completion = oauth_completion(event.params, server)?.or(completion);
            }
            continue;
        }
        if let Some(url) = &auth
            && !callbacks.closed
        {
            let mut fds = [
                rpc.poll_read(),
                PollFd::from_borrowed_fd(input, PollFlags::IN),
            ];
            wait_ready(&mut fds, deadline, cancel).map_err(|err| rpc_error(err, timed_out))?;
            if !fds[1].revents().is_empty() {
                callbacks.read(
                    input,
                    |line, out| {
                        let result = match std::str::from_utf8(line) {
                            Ok(line) if line.trim().is_empty() => return,
                            Ok(line) => relay(url, line, deadline, cancel),
                            Err(_) => Err("callback URL is invalid".into()),
                        };
                        let _ = match result {
                            Ok(()) => writeln!(
                                out,
                                "Callback delivered; waiting for Codex to confirm login."
                            ),
                            Err(err) => writeln!(out, "Callback not accepted: {err}"),
                        };
                    },
                    out,
                );
            }
        } else {
            wait_ready(&mut [rpc.poll_read()], deadline, cancel)
                .map_err(|err| rpc_error(err, timed_out))?;
        }
    }
}

fn oauth_completion(params: Value, server: &str) -> Result<Option<bool>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Completion {
        name: Option<String>,
        #[serde(rename = "threadId")]
        thread_id: Option<String>,
        success: Option<bool>,
    }
    let done: Completion = serde_json::from_value(params)
        .map_err(|_| "Codex returned an invalid OAuth completion notification")?;
    if done.name.as_deref() == Some(server) && done.thread_id.is_none() {
        return done
            .success
            .map(Some)
            .ok_or_else(|| "Codex did not confirm the OAuth result".into());
    }
    Ok(None)
}

fn go_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 {
        format!(
            "{}h{}m{}s",
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

#[derive(Default)]
struct Callbacks {
    line: Vec<u8>,
    closed: bool,
}

impl Callbacks {
    fn read(
        &mut self,
        input: BorrowedFd<'_>,
        mut handle: impl FnMut(&[u8], &mut dyn Write),
        out: &mut dyn Write,
    ) {
        let mut bytes = [0; 4096];
        match rustix::io::read(input, &mut bytes) {
            Ok(0) => {
                self.closed = true;
                handle(&self.line, out);
                self.line.clear();
            }
            Ok(count) => {
                for part in bytes[..count].split_inclusive(|&byte| byte == b'\n') {
                    if self.line.len() + part.len() > CALLBACK_LIMIT {
                        self.unreadable(out);
                        break;
                    }
                    self.line.extend_from_slice(part);
                    if part.ends_with(b"\n") {
                        handle(&self.line, out);
                        self.line.clear();
                    }
                }
            }
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
            Err(_) => self.unreadable(out),
        }
    }

    fn unreadable(&mut self, out: &mut dyn Write) {
        self.closed = true;
        self.line.clear();
        let _ = writeln!(
            out,
            "callback input was too long or unreadable; complete the login through the browser"
        );
    }
}

#[cfg(test)]
#[path = "tests/mcp.rs"]
mod tests;
