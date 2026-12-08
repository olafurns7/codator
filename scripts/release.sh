#!/bin/sh
# Build one target's binaries or assemble the complete release manifest.
set -eu

root=$(CDPATH= cd "$(dirname "$0")/.." && pwd)
dist=${DIST_DIR:-$root/dist}
mkdir -p "$dist"
dist=$(CDPATH= cd "$dist" && pwd)
cd "$root"

case "${1:-}" in
	--manifest)
		cp LICENSE scripts/cdx scripts/cdl install.sh "$dist/"
		cd "$dist"
		set -- codator-v2-linux-amd64 codatord-linux-amd64 \
			codator-v2-linux-arm64 codatord-linux-arm64 \
			codator-v2-darwin-amd64 codator-v2-darwin-arm64 cdx cdl install.sh LICENSE
		for asset do
			test -s "$asset" || { printf 'Missing release asset: %s\n' "$asset" >&2; exit 1; }
		done
		if command -v sha256sum >/dev/null 2>&1; then
			sha256sum "$@" > SHA256SUMS
		else
			shasum -a 256 "$@" > SHA256SUMS
		fi
		exit 0
		;;
	x86_64-unknown-linux-gnu) platform=linux-amd64 ;;
	aarch64-unknown-linux-gnu) platform=linux-arm64 ;;
	x86_64-apple-darwin) platform=darwin-amd64 ;;
	aarch64-apple-darwin) platform=darwin-arm64 ;;
	*) printf 'Usage: %s <Rust release target | --manifest>\n' "$0" >&2; exit 2 ;;
esac

target=$1
build_dir=${CARGO_TARGET_DIR:-target}
case "$platform" in
	linux-*)
		cargo build --release --locked -p codator-cli -p codatord --target "$target"
		cp "$build_dir/$target/release/codatord" "$dist/codatord-$platform"
		;;
	darwin-*)
		MACOSX_DEPLOYMENT_TARGET=12.0 cargo build --release --locked -p codator-cli --target "$target"
		;;
esac
cp "$build_dir/$target/release/codator" "$dist/codator-v2-$platform"
