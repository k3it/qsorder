#!/usr/bin/env bash
# Stamps the build number into the version, for CI builds: the third number becomes the number
# of commits up to this one (4.2.0 in Cargo.toml becomes 4.2.231). Major and minor are set by
# hand in Cargo.toml. Needs the full history (actions/checkout with fetch-depth: 0). The
# installers, the MSIX package (4.2.231.0) and the app's own "v4.2.231" all take it from here.
set -euo pipefail
cd "$(dirname "$0")/../.."
n=$(git rev-list --count HEAD)
base=$(sed -n 's/^version = "\([0-9]*\.[0-9]*\)\.[0-9]*".*/\1/p' Cargo.toml | head -1)
v="$base.$n"
# The package's own version is the first `version =` line of each manifest.
perl -0pi -e "s/^version = \"[^\"]*\"/version = \"$v\"/m" Cargo.toml src-tauri/Cargo.toml
# And the lock files' entries for the two packages, so --locked builds still pass.
perl -0pi -e "s/(name = \"qsorder(?:-app)?\"\r?\nversion = )\"[^\"]*\"/\${1}\"$v\"/g" Cargo.lock src-tauri/Cargo.lock
echo "version $v"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && echo "Version **$v**" >> "$GITHUB_STEP_SUMMARY"
true
