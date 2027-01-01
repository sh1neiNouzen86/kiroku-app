#!/usr/bin/env bash
set -euo pipefail

# Builds Linux portable tarball + SHA256SUMS + optional GPG detached signatures.
# Usage: scripts/package-linux.sh [--sign-gpg] [--arch x86_64|aarch64]

SIGN_GPG=0
ARCH="$(uname -m)"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --sign-gpg) SIGN_GPG=1; shift ;;
    --arch) ARCH="${2:-}"; shift 2 ;;
    *) echo "Unknown flag: $1" >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  x86_64|amd64) ARCH_LABEL="x86_64" ;;
  aarch64|arm64) ARCH_LABEL="aarch64" ;;
  *) echo "Unsupported arch: $ARCH" >&2; exit 2 ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(cargo metadata --no-deps --format-version 1 --manifest-path "$REPO_ROOT/Cargo.toml" \
  | python3 -c 'import json,sys; m=json.load(sys.stdin); print(next(p["version"] for p in m["packages"] if p["name"]=="kiroku-app"))')"

DIST_DIR="$REPO_ROOT/dist"
PKG_NAME="kiroku-app-${VERSION}-linux-${ARCH_LABEL}"
STAGE="$DIST_DIR/$PKG_NAME"
TARBALL="$DIST_DIR/${PKG_NAME}.tar.gz"

rm -rf "$STAGE" "$TARBALL" "$TARBALL.asc"
mkdir -p "$STAGE/share/applications" "$STAGE/share/icons/hicolor/scalable/apps"

cp "$REPO_ROOT/target/release/kiroku-app" "$STAGE/kiroku-app"
chmod 755 "$STAGE/kiroku-app"
cp "$REPO_ROOT/LICENSE" "$STAGE/LICENSE"
cp "$REPO_ROOT/share/kiroku-app.desktop" "$STAGE/share/applications/kiroku-app.desktop"
cp "$REPO_ROOT/share/kiroku-app.svg" "$STAGE/share/icons/hicolor/scalable/apps/kiroku-app.svg"

tar -C "$DIST_DIR" -czf "$TARBALL" "$PKG_NAME"
rm -rf "$STAGE"

(cd "$DIST_DIR" && sha256sum "$(basename "$TARBALL")" > "SHA256SUMS-linux-${ARCH_LABEL}")

if [[ "$SIGN_GPG" -eq 1 ]]; then
  if ! command -v gpg >/dev/null 2>&1; then
    echo "gpg not found; cannot sign Linux artifacts" >&2
    exit 1
  fi
  GPG_ARGS=(--batch --yes --armor --detach-sign)
  if [[ -n "${LINUX_GPG_KEY_ID:-}" ]]; then
    GPG_ARGS+=(--local-user "$LINUX_GPG_KEY_ID")
  fi
  if [[ -n "${LINUX_GPG_PASSPHRASE:-}" ]]; then
    GPG_ARGS+=(--pinentry-mode loopback --passphrase "$LINUX_GPG_PASSPHRASE")
  fi
  gpg "${GPG_ARGS[@]}" "$TARBALL"
  gpg "${GPG_ARGS[@]}" "$DIST_DIR/SHA256SUMS-linux-${ARCH_LABEL}"
  echo "[SIGNED] Linux GPG detached signatures created"
fi

echo "[PACKAGED] $TARBALL"
