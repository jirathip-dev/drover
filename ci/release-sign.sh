#!/bin/sh
# release-sign FILE (#302): sign FILE with the Developer ID Application certificate (hardened runtime, secure
# timestamp, identifier drover, no entitlements), notarize it with the App Store Connect API key, and verify both.
# release.yml runs it on macOS for main builds and milestones, with the five secrets only in that step. Any failure
# exits non-zero, so the run publishes nothing. The .p12 and .p8 are base64. It follows shed's scripts/release-sign.sh.
set -eu
f=${1:?usage: release-sign.sh FILE}
: "${MACOS_CERT_P12:?}" "${MACOS_CERT_PASSWORD:?}" "${ASC_API_KEY_P8:?}" "${ASC_API_KEY_ID:?}" "${ASC_API_ISSUER_ID:?}"
dir=$(mktemp -d)
kc="$dir/release.keychain-db"
trap 'security delete-keychain "$kc" >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT
trap 'exit 1' HUP INT TERM

pw=$(openssl rand -hex 16)
security create-keychain -p "$pw" "$kc"
security set-keychain-settings -lut 3600 "$kc"
security unlock-keychain -p "$pw" "$kc"
printf %s "$MACOS_CERT_P12" | base64 --decode > "$dir/cert.p12"
security import "$dir/cert.p12" -k "$kc" -P "$MACOS_CERT_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$pw" "$kc" >/dev/null
# shellcheck disable=SC2046
security list-keychains -d user -s "$kc" $(security list-keychains -d user | tr -d '"')
codesign --force --options runtime --timestamp --identifier drover --keychain "$kc" \
  --sign "Developer ID Application" "$f"

printf %s "$ASC_API_KEY_P8" | base64 --decode > "$dir/key.p8"
notary() {
  verb=$1
  shift
  xcrun notarytool "$verb" "$@" --key "$dir/key.p8" --key-id "$ASC_API_KEY_ID" --issuer "$ASC_API_ISSUER_ID"
}
ditto -c -k --keepParent "$f" "$dir/drover.zip"
notary submit "$dir/drover.zip" --wait --timeout 30m --output-format json > "$dir/answer" || true
cat "$dir/answer"
if ! grep -q '"status" *: *"Accepted"' "$dir/answer"; then
  echo "::error::notarization was not accepted" >&2
  id=$(sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p' "$dir/answer" | head -n 1)
  [ -z "$id" ] || notary log "$id" >&2 || true
  exit 1
fi

# One grep per line: `set -e` ignores a failure on the left of `&&`.
codesign -dvv "$f" 2> "$dir/signature"
cat "$dir/signature"
grep -q '^Authority=Developer ID Application: ' "$dir/signature"
grep -q '^Identifier=drover$' "$dir/signature"
grep -q '^CodeDirectory .*flags=.*(runtime)' "$dir/signature"
grep -q '^Timestamp=' "$dir/signature"
codesign -v -R=notarized --check-notarization "$f"
