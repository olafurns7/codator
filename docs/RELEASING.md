# Releasing Codator

The owner runs this sequence from an approved commit on `main` after CI passes,
including the Rust workspace checks, daemon loopback tests and release builds.

## Release targets

| Platform | Rust target | Assets |
| --- | --- | --- |
| Linux amd64 | `x86_64-unknown-linux-gnu` | `codator-v2-linux-amd64`, `codatord-linux-amd64` |
| Linux arm64 | `aarch64-unknown-linux-gnu` | `codator-v2-linux-arm64`, `codatord-linux-arm64` |
| macOS Intel | `x86_64-apple-darwin` | `codator-v2-darwin-amd64` |
| macOS Apple Silicon | `aarch64-apple-darwin` | `codator-v2-darwin-arm64` |

Linux builds use Ubuntu 22.04 runners and link the GNU C library dynamically.
The binaries from those runners need glibc 2.34 or newer; README states that
floor, so recheck it when the runner image changes. To check a host, run
`getconf GNU_LIBC_VERSION`. To check a binary, list the newest glibc symbol
version it requires (weak references, marked `w`, are optional):

~~~sh
objdump -T codator-v2-linux-amd64 | awk '$2 != "w"' | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -n1
~~~

macOS ships the daemonless CLI. The package also includes the two optional
shortcuts, `install.sh`, `LICENSE` and `SHA256SUMS`. See the
[cutover runbook](cutover-runbook.md#install-the-linux-user-service) for
installing the Linux systemd user units from a checkout.

## Build and stage the release

Set `tag` to the intended `vMAJOR.MINOR.PATCH` and run the local Rust gates
with Rust 1.99.0 before tagging:

~~~sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo clippy --locked -p codatord --features test-endpoints --all-targets -- -D warnings
cargo test --locked -p codatord --features test-endpoints
for script in install.sh scripts/cdx scripts/cdl scripts/release.sh; do sh -n "$script"; done
~~~

Create and verify the annotated tag, then dispatch the build with an empty
checksum input:

~~~sh
git tag -a "$tag" -m "Codator $tag"
test "$(git rev-parse HEAD)" = "$(git rev-list -n1 "$tag")"
git push origin "refs/tags/$tag"
gh workflow run release.yml --repo olafurns7/codator --ref "$tag" -f checksums_sha256=
~~~

The workflow refuses to build unless it runs from a `vMAJOR.MINOR.PATCH` tag
that still names the commit it checked out. It then runs
`RELEASE_TAG="$tag" scripts/release.sh TARGET` on each runner using Rust 1.99.0.
The script refuses to build or assemble when `HEAD` is not the commit the tag
names or the checkout has any change or untracked file. Test builds that are never released, such as the
pull request packaging check, set `CODATOR_UNTAGGED_BUILD=1` in place of a tag.
On Linux it builds both packages with
`cargo build --release --locked -p codator-cli -p codatord --target TARGET`.
On macOS it builds `codator-cli`. It smoke-tests the binaries on their native
runners, then runs `scripts/release.sh --manifest` to assemble and verify the
package. The build jobs upload Actions artifacts and have read-only repository
access.

For a local build, check out the tag and run
`RELEASE_TAG="$tag" scripts/release.sh TARGET` with that Rust target and
linker installed. To assemble the full package locally, place the six binaries
in one fresh `DIST_DIR` (defaults to `dist/`) and run
`RELEASE_TAG="$tag" DIST_DIR="$dist" scripts/release.sh --manifest` from the
same clean checkout of the tag. Both modes refuse any tracked change or
untracked file in the checkout; ignored paths such as `dist/` and `target/`
are allowed.

Once the tagged workflow succeeds, set `build_run` to its Actions run ID.
Check that the run built the tag's commit, download and check the package,
then upload the eleven files to a draft. The subshell stops at the first
failed check, before anything is uploaded:

~~~sh
dist=$(mktemp -d)
(
set -eu
test -d "$dist" # stop here if mktemp failed and dist is empty
test "$(gh run view "$build_run" --repo olafurns7/codator \
  --json workflowName,event,headBranch,headSha,conclusion \
  --jq '[.workflowName, .event, .headBranch, .headSha, .conclusion] | join(" ")')" = \
  "Release workflow_dispatch $tag $(git rev-list -n1 "$tag") success"
gh run download "$build_run" --repo olafurns7/codator --name codator-release --dir "$dist"
(cd "$dist" && shasum -a 256 -c SHA256SUMS)

gh release create "$tag" --repo olafurns7/codator --draft --verify-tag \
  --title "Codator $tag" \
  "$dist/codator-v2-linux-amd64" \
  "$dist/codatord-linux-amd64" \
  "$dist/codator-v2-linux-arm64" \
  "$dist/codatord-linux-arm64" \
  "$dist/codator-v2-darwin-amd64" \
  "$dist/codator-v2-darwin-arm64" \
  "$dist/cdx" "$dist/cdl" "$dist/install.sh" "$dist/LICENSE" "$dist/SHA256SUMS"
)
~~~

## Sign and publish

Dispatch the signing job with the hash of the manifest from the checked package:

~~~sh
checksums_sha256=$(shasum -a 256 "$dist/SHA256SUMS" | awk '{print $1}')
gh workflow run release.yml --repo olafurns7/codator --ref "$tag" \
  -f checksums_sha256="$checksums_sha256"
~~~

The signing job downloads only `SHA256SUMS` from the matching draft. It checks
the digest, attests the manifest and uploads `attestations.jsonl`. Verify
that bundle and the payloads before publishing:

~~~sh
verify_dir=$(mktemp -d)
trap 'rm -rf "$verify_dir"' EXIT
gh release download "$tag" --repo olafurns7/codator --dir "$verify_dir" --pattern SHA256SUMS
gh release download "$tag" --repo olafurns7/codator --dir "$verify_dir" --pattern attestations.jsonl
cmp "$dist/SHA256SUMS" "$verify_dir/SHA256SUMS"
gh attestation verify "$verify_dir/SHA256SUMS" \
  --bundle "$verify_dir/attestations.jsonl" \
  --repo olafurns7/codator \
  --cert-identity "https://github.com/olafurns7/codator/.github/workflows/release.yml@refs/tags/$tag" \
  --source-ref "refs/tags/$tag" \
  --deny-self-hosted-runners \
  --hostname github.com
(cd "$dist" && shasum -a 256 -c SHA256SUMS)
~~~

Publish after all checks succeed:

~~~sh
gh release edit "$tag" --repo olafurns7/codator --draft=false
~~~
