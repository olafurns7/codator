# Codator

Codator lets you keep several [Codex](https://learn.chatgpt.com/docs/codex/cli) and [Claude Code](https://code.claude.com/docs/en/setup) subscription accounts side by side and start whichever one has the most quota left. Each account gets a local label (such as `personal` or `work`). Before a launch, Codator checks quota and picks the eligible account with the most headroom. You can also choose one yourself.

Claude checks quota for the launch model and ranks eligible accounts by weekly all-model headroom, then model weekly headroom, then session headroom. Status evaluates the default model while showing all reported model windows; `available_at` includes only limits that apply to that model. Codex keeps its minimum-headroom ranking.

Rust v2 runs on Linux and macOS (amd64 and arm64). Linux ships `codator` and `codatord`. macOS ships the CLI and runs daemonless. The Linux release binaries need the GNU C library (glibc) 2.34 or newer, as in Ubuntu 22.04, Debian 12 and RHEL 9; musl systems such as Alpine are unsupported. `getconf GNU_LIBC_VERSION` prints your version. Codator is not affiliated with OpenAI or Anthropic and does not provide or alter account access.

## Quick start

**1. Install the native CLI you want to use.** You can use one or both.

~~~sh
# Codex
curl -fsSL https://chatgpt.com/codex/install.sh | sh

# Claude Code (needs macOS 13+ on a Mac)
curl -fsSL https://claude.ai/install.sh | bash
~~~

On Linux, Codex also needs `bubblewrap` for its sandbox: `sudo apt install bubblewrap`, or your distribution's equivalent.

**2. Install Codator.**

Set `CODATOR_VERSION` to the tag of a published Rust release before running this snippet.

~~~sh
(
set -eu
version=${CODATOR_VERSION:?set CODATOR_VERSION to a published Rust release tag}
installer=$(mktemp)
trap 'rm -f "$installer"' EXIT
curl -fsSL -o "$installer" "https://github.com/olafurns7/codator/releases/download/$version/install.sh"
CODATOR_VERSION="$version" sh "$installer"
)
~~~

The installer verifies the release checksums and installs `codator` into `~/.local/bin`, with `codatord` beside it on Linux. It then runs `codator doctor` for each native CLI it finds. If `~/.local/bin` is missing from your `PATH`, the installer prints the line to add to your shell profile. Set `CODATOR_INSTALL_DIR` to install elsewhere. From a current checkout, `sh install.sh` uses the latest published release by default and requires Rust v2 assets.

**3. Sign in to each account under a label.**

~~~sh
codator login codex personal
codator login codex work -- --device-auth   # headless or SSH machine
codator login claude personal
~~~

Everything after `--` goes to the native login command unchanged.

**4. Run it.**

~~~sh
codator codex                       # picks the Codex account with the most quota left
codator claude --account personal   # or choose a label yourself
codator status                      # show every account's remaining quota
codator status --refresh claude     # retry Claude usage despite its normal cooldown
~~~

That's all you need. `codator codex` and `codator claude` keep the native CLI's normal sandbox and approval prompts. The rest of this page covers optional shortcuts (which turn all of those off), MCP servers, and reference details.

## Optional shortcuts: `cdx` and `cdl`

> [!WARNING]
> **`cdx` and `cdl` turn off every safety check.** With no sandbox and no approval prompts, the agent can run any command, read or change any file your user account can reach, use your credentials and SSH keys, and reach the network without asking you first. A malicious repository, prompt injection, MCP server, or plugin gets the same access. Use them only on machines and in repositories you would trust with a shell logged in as you. If you are not sure, use `codator codex` or `codator claude`, which keep the native sandbox and approval prompts.

`cdx` and `cdl` are small shell wrappers that start Codex or Claude through Codator **with every permission bypassed**:

- `cdx` runs `codator codex` with `approval_policy="never"` and `sandbox_mode="danger-full-access"`.
- `cdl` runs `codator claude` with `--dangerously-skip-permissions --permission-mode bypassPermissions`.

Install them by running the step 2 snippet with one extra variable:

~~~sh
export CODATOR_SHORTCUTS=1
# then paste the install snippet from step 2
~~~

The installer verifies both wrappers against the release checksums and puts them next to `codator`. It replaces an existing `cdx` or `cdl` only if that file already calls Codator; any other command with the same name is left alone and reported.

~~~sh
cdx
cdl --account work --model sonnet
~~~

Both helpers accept a leading `--account NAME` and pass everything else through. If you previously defined `alias cdx=...` or `alias cdl=...` in your shell config, remove it so the alias does not shadow the helper.

## Optional shims: bare `codex` and `claude`

Set `CODATOR_SHIMS=1` to make the installer create `codator-shims/codex` and `codator-shims/claude` next to `codator` as symlinks to it. Put that directory first on `PATH`. Then a bare `codex` or `claude` selects an account like `codator codex` and `codator claude`, including when a terminal multiplexer or another tool relaunches or resumes a session with the plain native command. Codator skips its own shims when it looks for the native CLI. Every bare invocation selects an account, including one made from inside a running session. A leading `--account NAME` still pins the account.

Install them by running the step 2 snippet with one extra variable:

~~~sh
export CODATOR_SHIMS=1
# then paste the install snippet from step 2
~~~

## Commands

~~~text
codator login codex|claude NAME [-- native-login-options]
codator codex  [--account NAME] [native arguments]
codator claude [--account NAME] [native arguments]
codator status [--json] [--refresh] [--model MODEL] [codex|claude]
codator status [--json] [--refresh] agy
codator status --watch [codex|claude|agy]
codator daemon status|stop
codator snapshot export | import FILE [--hold SECONDS]
codator doctor [codex|claude]
codator mcp login SERVER [--account NAME] [--timeout 30m] [--scopes a,b]
codator mcp share
~~~

Codator reads only a leading `--account NAME`. All other arguments, including `--`, go to the native CLI unchanged and in the same order:

~~~sh
codator codex --account personal exec -- "explain this repository"
~~~

`doctor` is read-only. It checks that the native CLI and, on Linux, the Codex sandbox work. It never changes accounts or credentials.

Add `--json` to `codator status` for schema 2 JSON with UTC timestamps. Use
`codator status --json --model opus claude` to evaluate Claude eligibility for a
specific model. A null `available_at` means there is no known retry time.

`codator status --watch [codex|claude]` redraws every five seconds without the
old interactive keys. Use Ctrl-C to exit. Watch runs ordinary status checks and
cannot be combined with `--json`, `--refresh` or `--model`.

`WatchSubscribe` IPC and the interactive TUI are unimplemented.

`codator status agy` shows agy quota as percentages, read by `codatord` from the
unmodified `agy usage --json`. It is read-only: Codator does not log in to agy,
launch or rotate it, and never starts the daemon for it. Reading is off until
`<store>/codatord-agy.json` designates it (`once` or `poll`, see
[Provider contract v2](docs/provider-contract-v2.md) §9); the daemon reads that
file only when it starts, so start or restart `codatord` after writing it. Use
`codator status --json agy` to see the reading's diagnostic classes (`agy_check`). Where it is designated,
the plain `codator status` table also shows the saved agy panel; plain
`status --json` is unchanged.

## How accounts are chosen

Automatic selection uses verified subscriptions with fresh quota for the
requested model. Each status row shows the account state and any known quota
windows. A busy row means a Codator operation holds the account lock. A launch
waits up to 30 seconds for a busy account when no other account is free, which
covers a status or selection check running at the same time. A
previously verified subscription may be selected explicitly with `--account`
during a probe outage if it has no applicable auth or quota denial. An exhausted
Codex account with usable credits stays eligible with zero headroom.

A Claude row saying the sign-in is valid and the access token renews at the
next launch or status check is normal for an idle account: the stored sign-in
renews it, even while another process uses the profile. "Sign in again" or "not
signed in" means the account needs `codator login claude NAME`.

Claude evaluates the requested model or the account's default and applies all
model windows if it cannot resolve the model. The CLI caches usable Claude
usage for five minutes. Codex probes quota on demand.

Use `codator status --refresh [codex|claude]` to retry a cached result or
remembered login failure. It still honors profile locks and the manual retry
interval. Direct Claude requests also honor the daemon's request budget and
429 wait. Where Claude login expiry is available, status and
`codator doctor claude` report it. On macOS, Codator asks the native Claude CLI
for each profile’s login expiry because the local credentials file can be stale
after a Keychain login. If Claude supplies no date, the expiry is unknown.
See [Provider contract v2](docs/provider-contract-v2.md)
for selection, rate-limit and auth rules.

## Linux daemon

The CLI connects to the daemon for the current store and starts its sibling
`codatord` on demand by default. `codator daemon status` reports its mode and
`codator daemon stop` shuts down the current process. Set `CODATOR_NO_DAEMON=1`
to use the CLI's daemonless path for an invocation.

Use the supplied systemd user socket and service to let systemd activate the
daemon and keep its output in the user journal. The socket name depends on the
canonical store path. Install the units with the commands in the
[cutover runbook](docs/cutover-runbook.md#install-the-linux-user-service).

The default daemon handles on-demand probes. Background Claude polling and
single-writer refresh require a private `codatord.json` in the store and explicit
configuration. `codator snapshot export` and `codator snapshot import FILE --hold 300`
exchange usable quota observations between stores. See the
[runbook](docs/cutover-runbook.md#optional-polling-and-snapshot-exchange) for how
to designate a poller and exchange snapshots.

## Shared configuration

A setting you change under one account applies to every account, and to the plain `claude` and `codex` commands. Codator links these items in each profile to the native default folder:

- **Claude**, from `~/.claude`: `settings.json`, `CLAUDE.md`, `keybindings.json`, and the `agents`, `commands`, `output-styles`, `routines`, `rules`, `skills`, `themes`, and `workflows` folders.
- **Codex**, from `~/.codex`: `config.toml`, `AGENTS.md`, `AGENTS.override.md`, `hooks.json`, and the `prompts`, `rules`, `skills`, and `themes` folders. Codator also links `.tmp/bundled-marketplaces`, `plugins/cache/openai-bundled`, and `computer-use` from `~/.codex` when present, so profiles can access the bundled marketplace, its installed plugins such as computer use and browser, and the computer use client app that the Codex desktop app installed there. Codex accepts that marketplace only from the profile's own folder, but the shared `config.toml` names the copy in `~/.codex`. So when a profile has `.tmp/bundled-marketplaces/openai-bundled`, Codator starts Codex in that account with `-c marketplaces.openai-bundled.source=<profile>/.tmp/bundled-marketplaces/openai-bundled`. It does not change `config.toml` or turn any plugin on, and a `-c` you pass for the same setting wins.

Codator checks the links before each launch and login, and adds any that are missing. When you linked a folder that contains an item, such as a profile's `plugins` folder for `plugins/cache/openai-bundled`, Codator leaves that item alone for that profile, wherever the link points. When a profile has its own copy of an item, Codator moves it into the shared folder if nothing is there yet. If several accounts have a copy, the most recently changed one wins. Files from a profile's folder that the shared folder lacks are moved into it, and identical files are dropped. A copy that differs is saved inside the profile as `NAME.before-sharing-TIMESTAMP`, and Codator prints its path, so no configuration is lost. Differing settings files, such as `settings.json`, `hooks.json`, and `config.toml`, are also merged key by key. Codator adds the settings the shared file lacks, and a setting present in both keeps the shared value. Codex's own editor merges `config.toml`, which carries over trusted folders, MCP servers, and hook trust, which Codex records separately for each profile. To keep an item separate for one account, replace its link with your own symlink. Codator leaves symlinks alone.

Codator never shares a Codex `config.toml` that sets `forced_login_method` or `forced_chatgpt_workspace_id`. Codex signs out, and revokes, any account that does not match those settings.

Session transcripts are shared so any account can resume a session; Claude's per-project memory lives with the transcripts and is shared too, with each account's memory index lines added to the shared index while its original is saved beside the profile. Credentials, prompt history, and other plugin installs stay per account. So does Claude's `.claude.json`, which holds the login along with folder-trust answers, per-project allowed tools, and user-scope MCP servers. For Codex, each plugin's writable data in `plugins/data`, the plugins installed for a ChatGPT account, which Codex syncs and prunes for each account, and Codex's cache of that account's apps also stay per account. Provider or API-key settings in a shared file, such as `apiKeyHelper` or `model_provider`, apply to every account. Start a new session after sharing bundled plugin files. Availability also depends on Codex loading the plugin, the desktop app, and OS permissions.

## Codex MCP servers

### Logging in to an MCP server over SSH

When Codex runs on a remote machine, the OAuth redirect to `127.0.0.1` cannot reach it from your browser. `codator mcp login` handles this case:

~~~sh
codator mcp login posthog --account personal   # or: cdx mcp login posthog
~~~

1. Open the printed URL in your browser and approve.
2. If the browser then shows an error page for a `127.0.0.1` address, copy that page's full URL from the address bar.
3. Paste the URL into the waiting terminal and press Enter.

If the browser runs on the same machine, or the callback port is forwarded over SSH, the login finishes without pasting. The command waits 30 minutes; `--timeout` changes this. If it expires, run the command again and use the new URL, because old callback URLs will not work. After logging in, reconnect the MCP server or restart Codex.

`--account` is optional inside a Codator-launched Codex session, when only one profile exists, or when MCP sharing is enabled. Scopes come from the server unless you override them with `--scopes`; the server defaults are usually the right choice. It needs a recent Codex (tested with 0.155.1). `codator codex mcp login ...` still runs the plain native command.

*For agents that drive this flow:* keep the `codator mcp login` process running in a persistent PTY and write the callback URL plus a newline to its stdin. Do not start a second login to submit the URL.

### Sharing MCP logins across Codex accounts

~~~sh
codator mcp share          # once
codator mcp login posthog  # now signed in for every Codex account
~~~

Every account reads the same `[mcp_servers]` entries from the shared `~/.codex/config.toml`. `codator mcp share` also stores MCP OAuth credentials in the OS keyring (`mcp_oauth_credentials_store = "keyring"`), so one login works for every account, and so does one logout. A profile that keeps its own `config.toml` still has server additions, edits, and removals copied to and from the others before each launch. Codator reports conflicting edits to the same server so you can resolve them. If sync fails during a normal launch, Codator prints a warning and starts with each profile's existing settings. `mcp` commands stop with the error instead.

Sharing requires a working OS keyring. Codator does not copy token files: if a profile uses file-based MCP credentials, switch it to the keyring and sign in again. Codator saves the original config as `config.toml.before-mcp-sharing`.

## Profiles and security

Each label has its own credentials, account state, and prompt history in `${XDG_DATA_HOME:-~/.local/share}/codator/`, created with private permissions; session transcripts are shared so any account can resume a session. Configuration is shared as described in [Shared configuration](#shared-configuration). This separates profiles for the same Unix user; it is not OS-level isolation or encryption. Codator trusts your home directory, environment, `PATH`, the native CLIs, and their plugins. Credentials stay with the native CLIs.

Commands that change credentials hold an exclusive lock on the profile. Normal sessions release the lock once an account is selected, so several sessions can use the same profile at once.

See [SECURITY.md](SECURITY.md) for the release trust model, the optional attestation-verified install (`CODATOR_VERIFY_ATTESTATION=1`, requires `gh` 2.86+), and how to report a vulnerability.

## Troubleshooting

**`doctor codex` reports a blocked user namespace on Ubuntu 24.04.** Install the AppArmor profile for bubblewrap, as described in the [Codex sandbox prerequisites](https://learn.chatgpt.com/docs/sandboxing#prerequisites):

~~~sh
sudo apt install bubblewrap apparmor-profiles apparmor-utils
sudo install -m 0644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/
sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict
~~~

Do not disable the sandbox or the system-wide namespace restriction.

**Claude asks you to choose a login method again for a profile that is already signed in.** Some Claude versions show this when a profile's config has no `hasCompletedOnboarding`. Before launch, Codator adds only that field, and only when `claude auth status` confirms a logged-in Claude.ai subscription. It does not change anything else. A profile that is actually signed out still needs `codator login claude NAME`.

## Update and uninstall

To update, run the step 2 snippet with a newer Rust release tag. The installer
replaces `codatord` before `codator`, so the new CLI never runs without its
daemon beside it. A running daemon keeps the old binary until it restarts, so
restart it before you rely on the new CLI:

~~~sh
(
set -eu
bin=${CODATOR_INSTALL_DIR:-$HOME/.local/bin}
units=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
lock=${XDG_DATA_HOME:-$HOME/.local/share}/codator/.codatord.lock
if [ -e "$units/codatord.socket" ]; then
    systemctl --user restart codatord.service
elif [ -e "$lock" ] && ! flock -n "$lock" true; then
    CODATOR_NO_DAEMON=0 "$bin/codator" daemon stop
    for attempt in $(seq 60); do
        if flock -n "$lock" true; then exit 0; fi
        sleep 1
    done
    echo 'The old codatord is still running; stop it before using the new CLI' >&2
    exit 1
fi
)
~~~

With the user service installed, systemd restarts the daemon from the new file.
Without it, any running daemon was started by the CLI, and it exits on its own
only after 15 minutes without connections, and never while it polls. A running
daemon holds the store's `.codatord.lock` until it has removed its socket. The
block stops it and waits up to a minute for that lock, and fails if the daemon
cannot be asked to stop or does not exit. The next `codator` command then starts
the new `codatord`. On macOS there is no daemon to restart.

To uninstall, disable the socket and stop the service if installed, then remove
the two user unit files and run `systemctl --user daemon-reload`. Remove
`~/.local/bin/codator`, the Linux sibling `codatord`, and any optional
shortcuts or shims you installed. This leaves the profile store in place.

## Building from source

Build with Rust 1.99.0 and your platform's native linker. On Linux, build and
install the binaries as siblings:

~~~sh
cargo build --release --locked -p codator-cli -p codatord
mkdir -p "$HOME/.local/bin"
install -m 0755 target/release/codator "$HOME/.local/bin/codator.new"
install -m 0755 target/release/codatord "$HOME/.local/bin/codatord.new"
mv -f "$HOME/.local/bin/codatord.new" "$HOME/.local/bin/codatord"
mv -f "$HOME/.local/bin/codator.new" "$HOME/.local/bin/codator"
~~~

On macOS, build with `cargo build --release --locked -p codator-cli` and
install only `codator`. Use `cargo test --locked --workspace` to run the Rust
tests. For an existing Go installation, follow the
[cutover runbook](docs/cutover-runbook.md) to switch selectors.

Maintainers can build a platform's release assets from a clean checkout of the
release tag with `RELEASE_TAG="$tag" scripts/release.sh TARGET`.
See [Releasing Codator](docs/RELEASING.md) for all targets and the packaging and
signing workflow.

## License

[MIT](LICENSE)
