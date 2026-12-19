# Provider contract v2 (Rust)

Contract v2 governs the Rust rewrite (`crates/`). It replaces `docs/provider-contract.md` once the Rust
binary is cut over. Until cutover the Go binary stays installed as the active selector and keeps the v1
contract. Before cutover the Rust binary runs only against disposable stores and fixtures, or read-only on
the live store (no probes that spawn native CLIs, no state writes). The two selectors share the native
login directories, the account `.lock` and `<store>/codex-mcp-shared.json` (Go's format and version field,
kept byte-compatible). Each selector uses its own usage state. Preserve the Go selector files across
cutover and rollback, and run `status --refresh` with the active selector before the first launch.
Retire the Go selector files separately once rollback to Go is no longer needed.

Codator has one user, so v2 is a clean break for Codator's own state and JSON output. It keeps every
native login directory and every native argument exactly as they are today.

Source anchors such as `app.go:435` refer to the Go implementation at `336e7ca`. `cswap/` refers to
`claude-swap/src/claude_swap/`.

## 1. Invariants

1. **Native login directories are never migrated or rewritten.** `<store>/<provider>/<name>/native/` keeps
   its layout, its files and its modes. Codator writes inside it only where Go already does: the Claude
   setup recovery of `.config.json` / `.claude.json` (`claude_setup.go`), the `shareConfig` links and
   merges (`share.go`), and the Codex MCP config through Codex's config API (`mcp_share.go`). It writes
   `.credentials.json` only through the Phase 2 refresh coordinator (§6).
2. **Go state files are never touched.** Rust does not read, write, rename or delete `.claude-usage.json`,
   `.claude-usage.tmp`, `.codex-probe.json` or `.codex-probe.tmp`. Rust state lives in `state-v2.json` (§4).
   Rolling back to Go means reinstalling the Go binary; Go ignores `state-v2.json`.
3. **The account `.lock` is the only cross-process exclusion authority** for Go, the Rust CLI and
   `codatord` (§3). No IPC lease or TTL replaces it.
4. **Codator never forwards its own flags inside native arguments.** For launch it consumes only a leading
   `--account NAME` pair. Daemon bypass is the environment variable `CODATOR_NO_DAEMON=1`, never a flag, so
   `codator codex --no-daemon …` reaches Codex unchanged.
5. **Raw provider bodies, tokens and credential bytes never appear** in output, diagnostics, logs or
   Codator state. State and output carry only fixed cause/fix text, failure classes, timestamps, sanitized
   usage numbers and SHA-256 fingerprints of tokens. The one exception is the Phase 2 refresh
   coordinator's private credential files (`.credentials.json.prev`, `.unclaimed-<uuid>.json`, §6).
6. **Codex credentials are native-owned in Phases 1–2.** Codator never writes Codex `auth.json` or keyring
   entries, and never asks `app-server` to refresh (`refreshToken: false`, `codex.go:201`).

## 2. CLI surface

```
codator login codex|claude NAME [-- native-login-options]
codator mcp login SERVER [--account NAME] [--timeout 30m] [--scopes SCOPE,...]
codator mcp share
codator doctor [codex|claude]
codator status [--json] [--refresh] [--model MODEL] [codex|claude]
codator status [--json] [--refresh] agy                        (COD-12)
codator status --watch [codex|claude|agy]                      (Phase 3)
codator daemon status|stop                                     (Phase 2)
codator snapshot export | import FILE [--hold SECONDS]         (Phase 3)
codator codex [--account NAME] [native arguments]
codator claude [--account NAME] [native arguments]
codator --help
```

- **Grammar is the Go grammar** (`cli.go`), plus `--model MODEL` for `status`. `--model` takes one value, may
  appear once, before or after the provider, and combines with `--json` and `--refresh`. It is refused with
  `--watch`. A command that is not yet built in the current phase is a usage error (exit 2).
- **`status agy`** is a read-only quota view answered only by `codatord` (§9). It never starts the daemon,
  looks up a native CLI or enrolls accounts; `codator agy` stays an unknown command. `agy` with `--model`
  or a second provider is a usage error. Without a daemon that answers it, the CLI prints an agy-only
  `unavailable` panel ("codatord unavailable") and exits 0. `--watch agy` and the plain `status` table only
  ask for the saved result, so they never run agy.
- **Argv[0] dispatch:** when the binary is invoked as `codex` or `claude` (basename of argv[0]) it behaves
  as `codator codex …` / `codator claude …` (`main.go:12-20`). The only supported shim layout is a
  provider-named **symlink** whose target resolves to the real file named `codator` (`install.sh:211`).
  The installed binary is a real file named `codator`, never a symlink to a differently named file. Copies
  or hard links named `codex`/`claude` are unsupported: native lookup cannot tell them from the native
  CLI after the binary is replaced.
- **Native info bypass:** a launch whose first native argument is Codex `-h|--help|-V|--version` or Claude
  `-h|--help|-v|--version` execs the native CLI with the filtered environment and no account
  (`app.go:63-75`). Only the first argument counts.
- **`cdx` / `cdl`** stay POSIX shell scripts with today's behavior, including `cdx mcp login` → `codator
  mcp login … [--account NAME]` (`scripts/cdx`).
- **Exit codes:** 0 success; 1 Codator error (`codator: …` on stderr); 2 usage error (message plus usage
  text on stderr). A successful launch, login, info bypass or native MCP command **execs** the native CLI,
  so its exit status and terminating signal are the native ones (for example 42), with Codator out of the
  process tree.
- **Native lookup** walks `PATH` in order, accepts only absolute directories, requires an executable regular
  file, and skips any candidate that resolves to a file named `codator` or that is the running executable
  (`process.go:72-97`). It always runs in the caller's process, never in `codatord`.

## 3. Locks and exec

Lock order for one account operation, outermost first. A holder never takes an earlier lock while holding
a later one. **Exception — sharing runs first and separately:** `shareConfig` and `mcp share` run before
the launch/login account lock is taken (`app.go:100-115,316-328`). `mcp share` holds
`<store>/.codex-mcp-shared.lock` and, under it, takes each dirty profile's account `.lock` non-blocking
to check and write that profile, skipping busy profiles (`mcp_share.go:454-459,575-605`).

1. **`<store>/<provider>/<name>/.lock`** — `flock(LOCK_EX|LOCK_NB)`, file mode 0600, created `O_EXCL` if
   absent and refused if it is not a private regular file. `EWOULDBLOCK` means *busy*: automatic selection
   skips the account and reports `NAME: busy`; explicit selection fails. Status reports `state: "busy"`
   without probing.
   - **Inherited across exec for credential mutation.** `login`, and a launch whose native arguments contain
     `login` or `logout` (and for Claude `setup-token`), clear `FD_CLOEXEC` on the lock fd and exec with it
     held, so the kernel releases it only when the native process tree exits. Claude scans past `--`;
     Codex stops at `--` (`app.go:530-547`). `mcp login` holds the lock for its whole run (`mcp.go`).
   - Ordinary launches release the lock just before exec.
   - `codatord` (Phase 2) takes this lock non-blocking around every probe, refresh and state write, and
     skips the account while anyone else holds it.
2. **`<store>/.config-share.lock` and `<store>/.codex-mcp-shared.lock`** — blocking `flock` with
   cancellation, held only around `shareConfig` and `mcp share` mutations (see the exception above).
3. **`codatord` in-process single-flight** (Phase 2) per `(provider, account, token_fp)`.
4. **Claude Code's own `proper-lockfile` directories** (Phase 2 refresh only, §6).

Before exec the CLI must have: re-validated the selected account under its `.lock`; run `shareConfig`
(and for Codex `mcp share`) in the caller's context; built the environment from the caller's environment
(§7); and `chdir`ed into the native directory for `login`.

## 4. State file `state-v2.json`

One file per account: `<store>/<provider>/<name>/state-v2.json`, mode 0600, `schema_version: 2`. Writers
hold the account `.lock` and replace the file atomically (exclusive temp `state-v2.json.tmp` in the same
directory, `fsync`, `rename`, `fsync` directory). Readers refuse symlinks, foreign owners and non-0600
modes. Unknown fields are **accepted and preserved** on rewrite; an unknown `schema_version` is treated as
absent state with a 60-second fail-closed reservation, exactly like corruption.

```json
{
  "schema_version": 2,
  "provider": "claude",
  "probe": {
    "outcome": "usable | unknown | transport | rate_limit | malformed | auth | reserved",
    "attempted_at": "RFC 3339", "observed_at": "RFC 3339|null", "next_probe_at": "RFC 3339",
    "subscription": true, "subscription_until": "RFC 3339|null",
    "snapshot": { "…sanitized usage, the same projection as Go's v3 cache…" },
    "allowance_models": ["opus", "sonnet"],
    "denials": [{ "scope": "all|opus|…", "until": "RFC 3339", "observed_at": "RFC 3339" }],
    "last_good": { "observed_at": "RFC 3339", "windows": [ "…status windows…" ] }
  },
  "auth": {
    "status": "ok | auth_expired | auth_dead | fate_unknown",
    "credential_fp": "sha256 of the refresh token the decision applies to, or null",
    "struck_fp": "sha256 of the refresh token that got invalid_grant, or null",
    "pending_refresh_fp": "Phase 2: sha256 of a refresh token possibly spent by a POST, or null",
    "since": "RFC 3339"
  }
}
```

`Loaded::Valid` verifies only the envelope. A provider validates its `probe` section (dates, snapshot
contents, allowance bits, deadlines) before using it and treats an invalid section like corruption
(60-second fail-closed reservation, `claude_cache.go:430-476`).

`login PROVIDER NAME` removes the `probe` section under the account `.lock` before exec, so the first
post-login probe is immediate. It keeps the `auth` section: `auth_dead`, `fate_unknown` and
`pending_refresh_fp` clear only when the on-disk refresh token's fingerprint changes (§5), so a
cancelled login cannot erase a spent-generation guard. In Phase 1, where `auth` holds only `ok` or
`auth_expired`, login also resets `auth_expired`. Phase 2 adds `.unclaimed-<uuid>.json` beside the
state file (§6).

**Durable probe transitions** (both providers, under the account `.lock`):
1. Before starting a native probe, commit a reservation: `outcome: reserved` (an existing `auth` outcome
   stays `auth`), `attempted_at = now`, `next_probe_at = now + 60 s`, allowance bits cleared, fresh
   denials kept. If that write fails, do not probe (`claude_cache.go:87-108`).
2. Expose a new allowance only after the completed result is written. If the result write fails, report
   only the reservation's deadline (`claude_cache.go:160-164`).
3. A prior auth denial survives cancellation, transport failure, malformed data and partial/unknown quota.
   Only a completed usable result (Claude) or a validated known quota result (Codex) clears it.
4. Codex writes state only for its auth marker: before retrying a stored denial (the 10-second fence)
   and on the outcome (`codex_probe_state.go:32-60`).

## 5. Probing, freshness and failure policy

### Claude probe source

- **Phase 1:** the native control-protocol probe, ported exactly (`claude.go:187-288`): native `claude` in
  stream-json mode, `get_usage` control request, 20-second timeout per account, process group killed on
  completion or cancel, the probe environment allow-list of `claudeProbeEnv`. The native CLI keeps owning
  token refresh. For `login_expires_at` on macOS, Codator reads `loginExpiresAt` from the
  profile's isolated `claude auth status --json` output. An unavailable date stays unknown.
  Other platforms read only `refreshTokenExpiresAt` from the credentials file for this field.
- **Phase 2:** `codatord` adds a direct `GET https://api.anthropic.com/api/oauth/usage` with the stored
  access token. Subscription identity requires a known `.credentials.json` `subscriptionType` and a
  `/api/oauth/profile` whose `account.email` and `organization.uuid` match the native config's
  `oauthAccount`. The plan is the profile's, mapped as native claude 2.1.337 maps it:
  `organization.organization_type` `claude_max`/`claude_pro`/`claude_team`/`claude_enterprise` (also
  accepted bare, and `free`/`claude_free` as free). `organization.subscription_type`, then
  `account.has_claude_max`/`has_claude_pro`, apply only when every stronger field is absent or
  null; a present field decides alone, even when unrecognised or malformed. When the credentials'
  `subscriptionType` lags the profile, the profile's plan wins, as it does in native. An identity
  mismatch or an unrecognised plan is unconfirmed (hidden, not launchable, not exported), never
  "no subscription". Rate-limit availability comes from a
  validated mapping of the usage response to Go's `rate_limits_available` / `rate_limits` decision
  (`claude.go:342-366`). A profile confirmation is reused for up to 24 hours while the refresh
  fingerprint and the native config's email and organization match it, and the credentials'
  `subscriptionType` equals the confirmed plan or the lagging plan seen at confirmation (retired once
  the credentials show the confirmed plan). A native config lock that times out (contention) leaves a
  cached confirmation usable; any other lock failure, or no cached confirmation, is unconfirmed. A
  local identity that differs from the cached one is unconfirmed before re-confirmation starts, so a
  failed or rate-limited profile request cannot keep the previous identity's allowance launchable. Incomplete evidence stays `unknown` and never grants eligibility. Parity with the native parser is shown with golden fixtures first. With refresh enabled,
  an expired access token follows §6 and the native fallback handles non-auth direct failures. With
  refresh disabled, an expired access token uses the Phase 1 probe when the caller supplied a native
  path, even while another process uses the same profile, and otherwise yields `unknown`; the reason says
  the sign-in is valid and the token renews at the next launch or status check only while a refresh
  token is stored and its `refreshTokenExpiresAt` has not passed, and asks for a new sign-in otherwise.
  A spent-generation guard (`pending_refresh_fp`, `fate_unknown`,
  `auth_dead`) blocks either native fallback.

### Retry and freshness

| Observation | `outcome` | Next probe | Launch effect |
| --- | --- | --- | --- |
| Complete usable response (including a known exhausted window) | `usable` | 5 min | Fresh: eligible when headroom > 0 for the evaluated model |
| Valid but partial response (some model windows unusable) | `unknown` | 60 s | Per model: a model whose allowance bit was validated in this observation is treated as fresh usable for that model; other models: explicit only |
| Transport, DNS, timeout, process failure | `transport` | 60 s | Automatic skips; explicit may use a retained verified subscription |
| Rate limit (429 or native equivalent) | `rate_limit` | see below | As transport; never automatic |
| Malformed or unrecognized native error | `malformed` | 60 s | Never launches |
| Auth rejection on the **usage** call (401/403, native auth code, recognized login error) | `auth` | not retried until `status --refresh`, login or a fingerprint change | Both paths refuse; `auth.status = auth_expired` |
| Interrupted probe | `reserved` | reservation expires 60 s after `attempted_at` | Fail closed |

- **429 wait:** `Retry-After` present and > 0 → `Retry-After + 900 s`; `Retry-After: 0` → 300 s; absent,
  invalid, beyond one year or a past HTTP date → 900 s. `ProbeFailure.retry_at` carries this **final
  absolute deadline**; the classifier computes it once and no later stage adds to it. In Phase 2 polling,
  any `429` in the last hour also sets a 360-second floor between later *successful* polls for that
  account. Jitter is applied before the final clamp, never after.
- **Usage budget (Phase 2):** about 28–30 requests per hour per account across all machines. Exactly one
  host polls a given account. Other hosts get its numbers only through `snapshot import` (Phase 3). In
  Phase 2 the budget, the designated host and the provider 429 deadline bind **every** direct request,
  including `status --refresh`.
- `status --refresh` bypasses the success and failure deadlines and a stored `auth` outcome, but never the
  `.lock`, and allows at most one attempt per account per 10 s measured from the last attempt. In Phase 1
  this is Go's manual override for the native probe; Codex non-auth probes stay live.
- **Freshness for launch:** usable evidence for the evaluated model — its validated allowance bit from an
  observation younger than 5 minutes (`observed_at` in `[now − 5 min, now]`), a verified subscription, and
  no applicable window exhaustion or denial — is required for automatic eligibility. A prior or
  `last_good` snapshot never supplies an allowance after a failure. Known exhausted windows and denials
  survive later failures until their reset time.

### Auth classes

| Signal | Class | Effect |
| --- | --- | --- |
| 401/403 or recognized login error from the **usage** call | `auth_expired` | Refused until a later usable probe, `status --refresh` success, login, or a change of credential fingerprint (Phase 2) |
| Top-level `"error": "invalid_grant"` from **`/v1/oauth/token`** (Phase 2) | `auth_dead`, `struck_fp = sha256(posted refresh token)` | Refused until the on-disk refresh token's fingerprint differs from `struck_fp` (re-login), which clears it on the next read |
| POST to `/v1/oauth/token` possibly sent and no successor persisted (lost response or process death found on restart via `pending_refresh_fp`) (Phase 2) | `fate_unknown` | Never refresh again with that refresh token; clears only when the on-disk refresh token's fingerprint changes. A successful usage GET proves access only: it allows explicit launch while the access token lasts but never clears the guard |
| `invalid_client`, org-policy 403 on the token endpoint, 429, 5xx, timeouts before send | `transport` / `rate_limit` | Never a strike |

Codex keeps today's semantics (`codex_probe_state.go`): an auth rejection persists as `auth_expired` and
is retried only by `status --refresh` (10 s fence) or login; transport, malformed, empty or partial results
do not clear it; a validated known quota result (eligible or exhausted) clears it. Codex has no usage
cooldown in Phase 1: each status or launch probes live. Codex probe identity and quota come from an
isolated native `app-server` (`account/read` with `refreshToken: false`, then the quota call), one bounded
worker per account, with the Go probe environment.

### Selection

- **Automatic:** among accounts that are not busy, verified subscriptions that are eligible for the
  evaluated model. Claude ranks by weekly all-model headroom, then the model's weekly headroom, then session
  headroom. Codex ranks by minimum headroom. Ties go to the lexically smallest name. When none qualify, the
  error is `no eligible <provider> accounts (<name>: <reason>; …)` (`app.go:435`). A Codex account that is
  eligible only on credits stays eligible with zero headroom.
- **Explicit (`--account NAME`):** a verified subscription with unknown quota may launch unless a retained
  denial or an `auth`/`malformed` outcome applies (`usage.go:32-35`). A known exhaustion that applies to the
  evaluated model refuses.
- **Evaluated model (Claude):** the caller's `--model` hint, `ANTHROPIC_MODEL`, the account's saved model and
  the runtime default, resolved in the caller's process and working directory exactly as
  `claude_model.go:18-46`. When unresolvable, every model's windows apply (conservative).

## 6. Claude single-writer refresh (Phase 2, `codatord` only)

The refresh coordinator is the only Codator code that writes `.credentials.json`.

1. Enter on a `401` from the direct usage call (recording `rejected_access_fp`), when observation finds
   the access token expired or its expiry unavailable, or at launch when the token expires within 10
   minutes. Skip when another live Claude process on this host owns the login. A credential bound to a
   different OAuth client ID remains native-owned.
2. Native interoperation was **verified statically against 2.1.337**. Take the account `.lock`
   (non-blocking), single-flight, then `<native>/.oauth_refresh.lock` and `<realpath(native)>.lock` in
   that order. The latter is the legacy refresh lock. Both are stale after 60 s and updated every 5 s.
   Native acquisition retries contention at 1–2 s intervals. Codator waits within its caller deadline.
   During credential install or stash adoption, additionally take `<native>/.storage-write.lock`
   (15 s stale, 7.5 s update, ten retries starting at 100 ms and capped at 1 s). Hold the write lock
   for the on-disk read, comparison, and replace, and release it before any HTTP request. Config
   writers use a sibling `.lock` for the selected `.config.json` or `.claude.json` (10 s stale).
   Config locks are scoped to local I/O.
   Native detects missing directories or changed mtime as compromise. Its optional early takeover
   requires a matching `.oauth_refresh.lock.owner` record with a proven-dead holder in the same PID
   domain and namespace, an unchanged lock mtime, and matching directory birthtimes. Codator relies
   on the interoperable mtime heartbeat and stale path. Codator stale takeover uses a sibling
   `<lock>.takeover` directory, rechecks mtime inside it, and removes only a still-stale original before
   creating a fresh lock. A stale takeover directory can itself be removed. The native fallback gives
   a fresh refresh lock up to 10 seconds to clear before killing the child group.
3. Re-read `.credentials.json`. Adopt a matching `.unclaimed-<uuid>.json` first (step 6). **Adopt the
   on-disk token and skip the POST only if** its access-token fingerprint ≠ `rejected_access_fp` **and** it
   expires more than 10 minutes from now.
4. Before sending, durably write `auth.pending_refresh_fp = sha256(refresh token)` to `state-v2.json`;
   if that write fails, do not send. Then `POST https://platform.claude.com/v1/oauth/token`, 30-second
   timeout. After transmission starts, the POST continues until the response or deadline even if the
   caller cancels. If the response is lost, re-read the file once and set `fate_unknown` (§5) if it still
   holds the posted refresh token. On start, a `pending_refresh_fp` whose
   refresh token is still on disk with no complete matching stash becomes `fate_unknown`; one whose token
   is gone is cleared.
5. On 200, build the new record from the on-disk record, **preserving every unknown key**, and keep the
   posted refresh token if the response omits a new one. If the whole file (bytes hash) is unchanged since
   step 3, write `.credentials.json.prev` (0600), then temp + `fsync` + `rename` (0600), then clear
   `pending_refresh_fp`. If the file changed meanwhile or the primary write fails, publish
   `.unclaimed-<uuid>.json` atomically (temp + `fsync` + `rename`, 0600) holding only
   `{account, consumed_fp, oauth_fields, observed_at}` — the token fields returned by the server, never a
   whole derived record. If both writes fail, set `fate_unknown`.
6. On start and before any POST, adopt an `.unclaimed-<uuid>.json` only while the file on disk still holds
   the refresh token whose fingerprint is `consumed_fp`. Adoption takes the native locks of step 2,
   re-reads `.credentials.json`, keeps its current sibling fields and replaces only the OAuth token fields
   from the stash. A different refresh token on disk (another login) wins and the stash is retired.
   `.prev` is never replayed automatically.
7. Only a top-level `invalid_grant` sets `auth_dead` (§5).

## 7. Environment and sharing (always in the caller's process)

- Launch, login and info environments are the Go ones: `claudeEnv` (deny-list plus `CLAUDE_CONFIG_DIR` and
  `CLAUDE_SECURESTORAGE_CONFIG_DIR`) and `codexEnv` (forced `CODEX_HOME`, refresh-URL override stripped).
  Codex launches get the marketplace `-c` setting prepended so a later user `-c` wins (`codexArgs`).
- Probe environments are the Go allow-lists (`claudeProbeEnv`, `codexProbeEnv`, including D-Bus variables
  for native credential-store discovery).
- `shareConfig` (`share.go`) and `mcp share` (`mcp_share.go`, `expectedVersion` writes, content checks even
  when links are unchanged) are ported unchanged. A `shareConfig` failure always warns and launch continues
  (`shareConfigForSession`). An `mcp share` failure warns and continues for ordinary launches but fails a
  launch whose native arguments (before any `--`) include `mcp`.
- `codatord` never resolves native binaries, `shareConfig` paths, model hints or environments from its own
  `PATH`, `HOME` or working directory. The CLI does those and execs.

## 8. `status --json` schema 2

```json
{
  "schema_version": 2,
  "generated_at": "RFC 3339 (UTC, whole seconds)",
  "evaluated_model": "opus | sonnet | haiku | fable | null",
  "providers": [{ "provider": "claude", "status": "ok | no_accounts | unavailable", "error": "…" }],
  "accounts": [{
    "provider": "claude", "account": "work",
    "email": "… | null", "org_uuid": "… | null",
    "state": "available | exhausted | ineligible | unknown | busy",
    "launchable": true,
    "evaluated_model": "opus | null",
    "headroom_percent": 42.0,
    "reason": "…",
    "available_at": "RFC 3339 | null",
    "observed_at": "…|null", "next_probe_at": "…|null", "login_expires_at": "…|null",
    "auth_status": "ok | auth_expired | auth_dead | fate_unknown | unknown",
    "reset_credits": 0, "credits_balance": "…", "on_credits": false,
    "windows": [{ "label": "…", "used_percent": 12.0, "remaining_percent": 88.0, "exhausted": false,
                  "resets_at": "…|null", "unavailable": "…" }],
    "last_good_windows": [{ "…same shape…": "", "stale_display": true }],
    "known_exhausted": [{ "scope": "…", "until": "…", "observed_at": "…" }]
  }]
}
```

- Every key is always present; absent values are `null` (or `[]` for lists, `0`/`false` for counters).
- `launchable` is evaluated for `--model MODEL` when given, otherwise for the account's resolved default
  model (§5 Selection), using only fresh usable data. `last_good_windows` hold the previous usable windows
  after a transient or rate-limit failure, for display only; they **never** make an account launchable.
- `available_at` is set only when a known exhaustion or retained denial applies to the evaluated model;
  busy, unknown and auth rows have `null`. Consumers must treat `null` as "no known time", not "now".
- `auth_status` is `unknown` for busy or never-probed rows. Phase 1 emits only `ok`, `auth_expired` and
  `unknown`.
- `--model MODEL` accepts a family name or a full model id; an unrecognized value is a usage error.
- **agy (COD-12).** `status --json agy` uses the same schema with `"provider": "agy"`. Rows carry percentages
  only, under fixed labels: the account is `gemini`, `partner` or `other` (repeats numbered `-2`, `-3`) and
  windows are `weekly`, `5h` or `limit-n`; no text from agy's reply is copied. `state` is `available` or
  `exhausted` while the read is current (six minutes, or until the earliest reset), and `unknown` with the
  previous windows in `last_good_windows` and the reason `stale since HH:MMZ` after that. `launchable` is
  always `false` and `auth_status` is `unknown`. The report adds `agy_check`, a closed set of classes about
  the last reply (exit, JSON, status word, counters, conversation id, counts and `poll_evidence`); it is
  absent from every other report, so plain `status --json` is unchanged.

## 9. Daemon contract (Phase 2)

- Socket and spawn lock live together in one runtime directory: `$XDG_RUNTIME_DIR/codator/` when it exists
  as a private 0700 directory, else `<store>/.runtime/`. Names are `codatord-<h>.sock` and
  `codatord-<h>.spawn.lock`, with `h = hex(sha256(canonical store root))[..12]`.
- A store-level singleton `flock` on `<store>/.codatord.lock` ensures one daemon per store.
- The server checks `SO_PEERCRED` uid equals its own. The first frame from each side is
  `{"protocol_version": 2, "store_root": "<canonical path>"}`; a mismatch closes with `E_STORE_MISMATCH`.
  Frames are newline-delimited JSON, 1 MiB maximum.
- Connect deadline 250 ms and a per-request deadline; after a lost reply to a mutating request the CLI
  reconciles from `state-v2.json` before falling back to daemonless mode.
- The CLI never spawns `codatord` when `CODATOR_NO_SPAWN=1` or when the `systemd --user` unit
  `codatord.socket` exists; then only socket activation starts it. `CODATOR_NO_DAEMON=1` makes the CLI
  daemonless for that invocation.
- The daemon returns launch metadata (account, native dir, quota summary) only. It never returns tokens.
  The CLI keeps the `.lock`, environment, sharing and exec.
- Optional `<store>/codatord.json` (private 0600): `{"poll": false, "claude_refresh": []}`. `poll: true`
  makes this host the designated poller for the store's Claude accounts (§5 budget); a polling daemon
  does not idle-exit. Codex is never polled in the background: its probes stay live on demand (§5), so
  the daemon keeps no Codex cache and the warm-read/launch latency targets apply to cached Claude state. `claude_refresh` names the
  Claude accounts whose single-writer refresh (§6) is enabled. A missing file is the read-only stage: no
  background polling and no refresh; an expired Claude access token then uses the Phase 1 native probe
  through the caller's native path, as daemonless does (§5). On-demand observations from CLI requests obey
  the same budget and deadlines.
- The daemon never resolves native binaries from its own environment: requests carry the native paths the
  CLI resolved in the caller's process. For Claude, the CLI sends `PrepareLaunch` (proactive refresh
  check, which takes and releases the account `.lock` in the daemon) before it takes the lock for exec.
- **agy designation (COD-12).** Optional `<store>/codatord-agy.json` (private 0600):
  `{"mode": "off | once | poll", "agy": "/abs/path/agy", "home": "/abs/home"}`. A missing, `off` or invalid file
  means the daemon never runs agy. The daemon runs the unmodified `agy usage --json` itself, with only `HOME`
  (the designated home), `PATH=/usr/bin:/bin` and `LANG=C.UTF-8`, with a 20 s limit, 1 MiB stdout and 64 KiB stderr; the process group is killed at the limit or on
  stop. Each read runs in a new private (0700) empty directory `codatord-<h>.agy-<pid>-<n>` in the socket's
  runtime directory, removed afterwards; if it cannot be created, agy is not run and the read fails. It
  never opens agy's own files. The daemon reads the designation only at start, so restart it after a change. `once` allows a single read, on an explicit `status agy`; the
  attempt is saved before agy starts, so a stop or a failure still spends it. `poll` reads at start and
  every 5 minutes, stops after "Verify your account", allows `--refresh` at most once a minute, and keeps
  the daemon from idle-exiting; the next due time, the hold and the refresh fence survive a restart. The
  result lives in `<store>/codatord-agy-state.json` (0600); in `once` mode a saved record without its
  attempt counts as spent. If that file cannot be written, the reply keeps the reading and sets the
  provider `error` to `agy reading not saved`. The request
  is `{"type": "agy_status", "read": "cached | read | refresh"}`; an older daemon cannot decode it and
  drops the connection, which the CLI shows as unavailable.
- `state-v2.json` stays `schema_version: 2` in Phase 2. Phase 2 fields are additive, so a Phase 1 binary
  on rollback reads them as valid and writes unknown fields back unchanged.

## 10. Snapshot exchange and Kumo preflight (Phase 3)

- `snapshot export` writes one row per account keyed by `(email, org_uuid)`: provider, identity, the
  usable window metrics, `observed_at` and `resets_at`. Never tokens, auth state, reservations or labels.
- `snapshot import FILE [--hold SECONDS]` validates the whole payload before writing anything. It matches
  only locally enrolled accounts by `(email, org_uuid)` (a duplicate match rejects the row; unknown
  identities are skipped, never created). It imports only usable metrics with their original
  `observed_at` and `resets_at`, and only when newer than the local observation (monotonic). It never
  changes local `auth`, reservations, denials or `.lock` state, and skips busy accounts. Imported data is
  fresh until `min(observed_at + 5 min, observed_at + hold, earliest reset)`; import time never extends it.
  A fresh Claude import with typed windows supplies status and launch eligibility and suppresses
  ordinary usage probes subject to local auth guards, reservations, locks, newer observations and
  known exhaustion, while `status --refresh` follows the normal probe budget and Codex imports
  supply display data only.
- Kumo's preflight uses `codator status --json [--model <lane model>] <provider>` as advisory only (it
  passes `--model` for Claude lanes only, since Codex model ids are a usage error), across the herdr,
  headless and tmux drivers; it treats `available_at: null` as "no known time" and keeps the post-claim
  failure path.

## 11. Validation boundary

Phase gates run against disposable stores (`XDG_DATA_HOME` in a temp directory) with fake native binaries
and fake HTTP servers. They prove process, argv, lock, exit-code, state and protocol behavior. They do not
prove current provider wire compatibility, real token rotation or deployment. Those need separate
owner-authorized checks on an independently enrolled profile before cutover.
