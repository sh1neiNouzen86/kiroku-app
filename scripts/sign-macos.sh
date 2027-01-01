#!/usr/bin/env bash
set -euo pipefail

# Codesign, notarize, and staple a macOS .app / .dmg bundle.
# NOTE: kuro-ui v0.2.0 only provides Windows and Linux backends; macOS GUI packaging
# is gated until kuro-ui adds a macOS backend.
#
# Required env vars:
#   APPLE_SIGNING_IDENTITY  e.g. "Developer ID Application: Name (TEAMID)"
#   APPLE_NOTARY_KEY_PATH   App Store Connect API key (.p8)
#   APPLE_NOTARY_KEY_ID     Key ID
#   APPLE_NOTARY_ISSUER_ID  Issuer UUID

TARGET="${1:-}"
if [[ -z "$TARGET" || ! -e "$TARGET" ]]; then
  echo "Usage: scripts/sign-macos.sh <path-to-.app-or-.dmg>" >&2
  exit 2
fi

: "${APPLE_SIGNING_IDENTITY:?Missing APPLE_SIGNING_IDENTITY}"
: "${APPLE_NOTARY_KEY_PATH:?Missing APPLE_NOTARY_KEY_PATH}"
: "${APPLE_NOTARY_KEY_ID:?Missing APPLE_NOTARY_KEY_ID}"
: "${APPLE_NOTARY_ISSUER_ID:?Missing APPLE_NOTARY_ISSUER_ID}"

codesign --force --deep --options runtime --timestamp \
  --sign "$APPLE_SIGNING_IDENTITY" "$TARGET"
codesign --verify --deep --strict --verbose=2 "$TARGET"

ARCHIVE="$TARGET"
CLEANUP=""
if [[ "$TARGET" == *.app ]]; then
  ARCHIVE="$(mktemp -u /tmp/kiroku-notary-XXXXXX).zip"
  ditto -c -k --keepParent "$TARGET" "$ARCHIVE"
  CLEANUP="$ARCHIVE"
fi

xcrun notarytool submit "$ARCHIVE" \
  --key "$APPLE_NOTARY_KEY_PATH" \
  --key-id "$APPLE_NOTARY_KEY_ID" \
  --issuer "$APPLE_NOTARY_ISSUER_ID" \
  --wait

xcrun stapler staple "$TARGET"
spctl --assess --type open --context context:primary-signature --verbose "$TARGET" || \
  spctl --assess --type execute --verbose "$TARGET"

[[ -n "$CLEANUP" ]] && rm -f "$CLEANUP"
echo "[SIGNED & NOTARIZED] $TARGET"
