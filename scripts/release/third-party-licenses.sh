#!/bin/sh
# Regenerates THIRD_PARTY_LICENSES.md at the repository root from Cargo.lock:
#
#   sh scripts/release/third-party-licenses.sh
#
# Needs cargo-about (`cargo install cargo-about --locked`). It reads about.toml (the accepted
# licenses, no network lookups) and the template scripts/release/third-party-licenses.hbs. Every
# package of the
# normal (not dev) dependency graph of the workspace is listed with its license texts; a package
# under a license that about.toml does not accept fails the run and leaves the file unchanged.
# Exit code: 0 written, 1 failed (nothing written).
set -eu

LC_ALL=C
export LC_ALL

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
root=$(dirname -- "$(dirname -- "$here")")
cd -- "$root"

if ! cargo about --version >/dev/null 2>&1; then
    echo "third-party-licenses: cargo-about is not installed (cargo install cargo-about --locked)" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM

# --fail: an unaccepted or unknown license is an error, not a warning.
cargo about generate --locked --offline --fail --workspace -c about.toml \
    -o "$work/out.md" scripts/release/third-party-licenses.hbs

# Nothing is written before the whole file is complete.
mv -f -- "$work/out.md" THIRD_PARTY_LICENSES.md
echo THIRD_PARTY_LICENSES.md
