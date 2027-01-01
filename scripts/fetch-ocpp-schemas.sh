#!/usr/bin/env bash
# Downloads the official OCPP JSON schemas that the conformance tests validate against.
# The schemas belong to the Open Charge Alliance, so they are fetched for tests instead of being
# redistributed in this repository.
set -euo pipefail

readonly SOURCE=https://github.com/mobilityhouse/ocpp.git
# Pins the content, not only the version.
readonly COMMIT=636562e6be5f3c91ddd8f2b1020d2952717bca46

target="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/crates/ocpp/schemas"
checkout="$(mktemp -d)"
trap 'rm -rf "$checkout"' EXIT

git -C "$checkout" init --quiet
git -C "$checkout" fetch --quiet --depth 1 "$SOURCE" "$COMMIT"
git -C "$checkout" checkout --quiet FETCH_HEAD

for version in v16 v201; do
    mkdir -p "$target/$version"
    cp "$checkout/ocpp/$version/schemas/"*.json "$target/$version/"
done
echo "OCPP schemas written to $target"
