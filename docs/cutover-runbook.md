# Codator Rust v2 cutover and rollback

Use this procedure on the worker host first, then on the hub host. The owner
executes live changes. The commands use the default store and install directory.
For a custom store, use its canonical path for cleanup and socket hashing, and
set the same `XDG_DATA_HOME` in the service and its callers.

The Rust changes landed in Codator PRs [#44](https://github.com/olafurns7/codator/pull/44),
[#45](https://github.com/olafurns7/codator/pull/45),
[#47](https://github.com/olafurns7/codator/pull/47), and
[#48](https://github.com/olafurns7/codator/pull/48). Kumo's advisory preflight
and quota message matching landed in [Kumo #10](https://github.com/trip-to-japan/kumo/pull/10).
The owner waived the 48-hour wait between hosts for this cutover.

## Before either host switches

Wait for the host's lanes and any active Codator commands, including logins, to
finish. Keep callers paused until refresh succeeds. In the host's user shell,
record whether its Kumo runner was active and stop it if so. On the hub host,
also pause any manual launches.

```sh
runner_was_active=no
if systemctl --user is-active --quiet kumo-runner.service; then
    systemctl --user stop kumo-runner.service && runner_was_active=yes
fi
systemctl --user is-active kumo-runner.service
systemctl --user list-unit-files kumo-codator-sync.timer
```

If the legacy timer is listed, disable it and stop any in-flight sync on that
host before continuing. Wait for the runner to be inactive. Keep the legacy
cache sync disabled across the switch in either direction.

```sh
systemctl --user disable --now kumo-codator-sync.timer
systemctl --user stop kumo-codator-sync.service
```

## Cut over the worker host

Build on the worker host and stage both binaries beside the installed CLI.
The backup is the local Go binary. Preserve it for rollback.

```sh
(
set -eu
cd "$HOME/code/codator"
git switch main
git pull --ff-only
cargo build --release --locked -p codator-cli -p codatord

bin="$HOME/.local/bin"
test -f "$bin/codator" && test ! -L "$bin/codator" || exit 1
test ! -e "$bin/codator.v1" || exit 1
cp -p "$bin/codator" "$bin/codator.v1"
install -m 0755 target/release/codatord "$bin/codatord.new"
install -m 0755 target/release/codator "$bin/codator.new"
mv -f "$bin/codatord.new" "$bin/codatord"
mv -f "$bin/codator.new" "$bin/codator"
)
```

Continue with [State and first launch](#state-and-first-launch) on the worker
host. Keep `codator` a real file and `codatord` its sibling. Existing shims
in `codator-shims/` still point to `../codator`.

## Cut over the hub host by copying the worker binaries

Set `HUB_SSH` to the SSH destination for the hub host. From the worker host,
transfer the installed pair into a private staging directory on the hub host.
This path requires matching Linux architectures. Keep the directory path for
the next step.

```sh
(
set -eu
: "${HUB_SSH:?set HUB_SSH to the hub host SSH destination}"
bin="$HOME/.local/bin"
transfer=$(mktemp -d)
trap 'rm -rf "$transfer"' EXIT
(cd "$bin" && sha256sum codator codatord) > "$transfer/SHA256SUMS"
incoming=$(ssh "$HUB_SSH" 'umask 077; mktemp -d /tmp/codator-cutover.XXXXXX')
scp "$bin/codator" "$bin/codatord" "$transfer/SHA256SUMS" "$HUB_SSH:$incoming/"
printf '%s\n' "$incoming"
)
```

On the hub host, set `incoming` to that directory. Check both hashes before
saving the hub host's own Go binary and swapping in the pair.

```sh
(
set -eu
cd "${incoming:?set incoming to the transfer directory}"
sha256sum -c SHA256SUMS

bin="$HOME/.local/bin"
test -f "$bin/codator" && test ! -L "$bin/codator" || exit 1
test ! -e "$bin/codator.v1" || exit 1
cp -p "$bin/codator" "$bin/codator.v1"
install -m 0755 codatord "$bin/codatord.new"
install -m 0755 codator "$bin/codator.new"
mv -f "$bin/codatord.new" "$bin/codatord"
mv -f "$bin/codator.new" "$bin/codator"
)
```

Once verified, remove the staged copies and manifest from the transfer directory.

## State and first launch

On each host, preserve the Go selector files for rollback and run a Rust
refresh before the first launch, as required by [provider contract v2](provider-contract-v2.md).
Leave native login directories, profile locks and shared MCP settings in place.
Install the socket units first if you want the refresh to use the managed daemon.

```sh
(
set -eu
bin="$HOME/.local/bin"
"$bin/codator" status --refresh
"$bin/codator" daemon status
)
```

Check the refreshed output for the expected eligible accounts. Run one
interactive `codator claude` and one `codator codex` smoke launch after refresh.
Treat JSON status and the daemon status as private operational output.

## Install the Linux user service

Run this block locally on the worker host and again on the hub host, with
callers paused as above. Use a checkout of this repository containing the unit
files on each host. Run it from a user session with `XDG_RUNTIME_DIR` set.
For hosts already on Rust, start with this step and skip the binary swaps.

On a host with the socket unit installed, compare the installed service to the
new template before upgrading. Carry any local settings into the service copy
you install. The upgrade keeps the installed socket unit and restarts the
service with the new file. A fresh installation enables the socket after
stopping any CLI-spawned daemon.

```sh
(
set -eu
cd "$HOME/code/codator"
bin="$HOME/.local/bin"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

test -x "$bin/codatord"
if [ -f "$units/codatord.socket" ]; then
    diff -u "$units/codatord.service" contrib/systemd/codatord.service || test "$?" -eq 1
    install -m 0644 contrib/systemd/codatord.service "$units/codatord.service"
    systemctl --user daemon-reload
    systemctl --user restart codatord.service
else
    store=$(realpath -e "$HOME/.local/share/codator")
    hash=$(printf '%s' "$store" | sha256sum | cut -c1-12)
    socket="${XDG_RUNTIME_DIR:?use a systemd user session}/codator/codatord-$hash.sock"
    if [ -S "$socket" ]; then
        if "$bin/codator" daemon status >/dev/null 2>&1; then
            "$bin/codator" daemon stop
            for attempt in $(seq 45); do
                [ -S "$socket" ] || break
                sleep 1
            done
            test ! -S "$socket" || { echo 'Previous codatord socket still exists' >&2; exit 1; }
        else
            (umask 077; flock -n "$store/.codatord.lock" rm -f -- "$socket") ||
                { echo 'Cannot clear stale socket while codatord may still be running' >&2; exit 1; }
        fi
    fi

    mkdir -p "$units"
    install -m 0644 contrib/systemd/codatord.service "$units/codatord.service"
    sed "s/STORE_HASH/$hash/g" contrib/systemd/codatord.socket > "$units/codatord.socket"
    chmod 0644 "$units/codatord.socket"
    systemctl --user daemon-reload
    systemctl --user enable --now codatord.socket
fi
"$bin/codator" daemon status
)
```

If daemon status fails against an existing unmanaged socket, the fresh install
and rollback paths remove the socket only while holding the store's daemon
lock with `flock`. An unresponsive daemon holding the lock requires operator
attention.

Expect `"activation": "socket_activated"`. The socket keeps listening after a
clean `codator daemon stop` and starts a fresh service on the next connection.
Use `journalctl --user -u codatord.service` for diagnostics. With no
`codatord.json`, the daemon handles on-demand probes without background polling
or Claude single-writer refresh.

## Resume Kumo

On each host that runs Kumo, ensure its deployed checkout includes PR #10.
If it needs the update, deploy the approved ref before starting the runner. For
a checkout that follows `origin/main`, the fast-forward path is:

```sh
(
set -eu
cd "$HOME/code/kumo"
git fetch origin main
git merge --ff-only origin/main
git merge-base --is-ancestor 998c001 HEAD
)
```

Run `git -C "$HOME/code/kumo" merge-base --is-ancestor 998c001 HEAD` to check a
checkout that already has the update. After refreshing Codator, start the
runner again on each host where it was active. Check one dispatch per lane
family in its journal. If a lane exhausts its quota, check that a known retry
time causes a pre-claim deferral.

```sh
if [ "$runner_was_active" = yes ]; then
    systemctl --user restart kumo-runner.service
    journalctl --user -u kumo-runner.service -n 50 --no-pager
fi
```

## Roll back on either host

Run the pause steps on the worker host or hub host before rolling that host
back. Each host restores its own `codator.v1` with the retained Go selector
files in place for the first refresh. Kumo #10 can stay deployed.
On Go, the advisory preflight skips results with a schema other than 2 or a
status command error, so the usual post-claim launch handling takes over.
If #10 itself must be undone, revert it in the Kumo deployment checkout
(`git -C "$HOME/code/kumo" revert --no-edit 998c001`) and resolve any conflicts
before restarting the runner.

The Go binary comes from the host's own `codator.v1`, never from this
repository, which no longer contains the Go source. If a host lost its
`codator.v1`, restore the last published Go release,
[v0.10.2](https://github.com/olafurns7/codator/releases/tag/v0.10.2), as
`codator.v1` first. That release predates the Claude model-hint fixes of
[#40](https://github.com/olafurns7/codator/pull/40) and
[#43](https://github.com/olafurns7/codator/pull/43), so it can behave
differently from a backup built from later Go source.

```sh
(
set -eu
bin="$HOME/.local/bin"
test ! -e "$bin/codator.v1"
case "$(uname -m)" in
    x86_64) asset=codator-linux-amd64 ;;
    aarch64) asset=codator-linux-arm64 ;;
    *) echo 'No Go release for this architecture' >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
release=https://github.com/olafurns7/codator/releases/download/v0.10.2
curl -fsSL -o "$tmp/SHA256SUMS" "$release/SHA256SUMS"
curl -fsSL -o "$tmp/$asset" "$release/$asset"
(cd "$tmp" && grep " $asset\$" SHA256SUMS | sha256sum -c -)
install -m 0755 "$tmp/$asset" "$bin/codator.v1"
)
```

```sh
(
set -eu
bin="$HOME/.local/bin"
store="$HOME/.local/share/codator"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
test -x "$bin/codator.v1"

if [ -f "$units/codatord.socket" ]; then
    systemctl --user disable --now codatord.socket
    systemctl --user stop codatord.service
    rm -f -- "$units/codatord.socket" "$units/codatord.service"
    systemctl --user daemon-reload
else
    store=$(realpath -e "$store")
    hash=$(printf '%s' "$store" | sha256sum | cut -c1-12)
    socket="${XDG_RUNTIME_DIR:?use the same user session as cutover}/codator/codatord-$hash.sock"
    if [ -S "$socket" ]; then
        if "$bin/codator" daemon status >/dev/null 2>&1; then
            "$bin/codator" daemon stop
            for attempt in $(seq 45); do
                [ -S "$socket" ] || break
                sleep 1
            done
            test ! -S "$socket" || { echo 'Previous codatord socket still exists' >&2; exit 1; }
        else
            (umask 077; flock -n "$store/.codatord.lock" rm -f -- "$socket") ||
                { echo 'Cannot clear stale socket while codatord may still be running' >&2; exit 1; }
        fi
    fi
fi

install -m 0755 "$bin/codator.v1" "$bin/codator.new"
mv -f "$bin/codator.new" "$bin/codator"
rm -f -- "$bin/codatord"
for provider in claude codex; do
    if [ -d "$store/$provider" ]; then
        find "$store/$provider" -mindepth 2 -maxdepth 2 \
            \( -type f -o -type l \) \
            \( -name state-v2.json -o -name state-v2.json.tmp \) -delete
    fi
done
"$bin/codator" status --refresh
)
```

Check for expected eligible accounts before launches or runner restart. Repeat
the Rust refresh on any later switch back to Rust. Before using these steps on a
host where Claude single-writer refresh has been enabled, reconcile any
unfinished refresh through v2 under the provider contract. Native credentials
and refresh recovery files are outside the selector-cache cleanup.

## Retire the Go selector files

Run this separately on each host after the owner has closed the rollback window
and retired the Go selector. It removes only the old selector files.

```sh
(
set -eu
store="$HOME/.local/share/codator"
for provider in claude codex; do
    if [ -d "$store/$provider" ]; then
        find "$store/$provider" -mindepth 2 -maxdepth 2 \
            \( -type f -o -type l \) \
            \( -name .claude-usage.json -o -name .claude-usage.tmp \
               -o -name .codex-probe.json -o -name .codex-probe.tmp \) -delete
    fi
done
)
```

## Optional polling and snapshot exchange

Designate one poller per Claude account. On the polling host, a private
`codatord.json` in the store can set `{"poll": true, "claude_refresh": []}`.
Restart `codatord.service` to load a changed config. Before enabling
single-writer refresh for an account, complete the throwaway-store live wire
check in [provider contract v2](provider-contract-v2.md#11-validation-boundary)
and recheck native lock compatibility after native upgrades.

For snapshot exchange, use a private temporary file on the destination host.
From that host, set `POLLER_SSH` to the SSH destination for the poller:

```sh
(
set -eu
: "${POLLER_SSH:?set POLLER_SSH to the poller SSH destination}"
snapshot=$(mktemp)
trap 'rm -f "$snapshot"' EXIT
ssh "$POLLER_SSH" '~/.local/bin/codator snapshot export' > "$snapshot"
"$HOME/.local/bin/codator" snapshot import "$snapshot" --hold 300
)
```

Exchange only the usable quota snapshot. Fresh imports can serve Claude status
and selection, while imported Codex windows are for display.

## Executed

- **Worker host, 2026-12-07T22:12Z.** Swapped in the Rust CLI and daemon.
- **Hub host, 2026-12-08T09:51Z.** Copied the same binaries from the worker host
  and verified matching checksums.

Both hosts ran without `codatord.json`, so the deployment exercised on-demand
probes. Background polling and Claude single-writer refresh were unexercised.
The recorded cutover used CLI-spawned daemons. Both hosts later installed the
earlier socket and service units. The unit upgrade and live rollback in this
runbook remain unexercised.
