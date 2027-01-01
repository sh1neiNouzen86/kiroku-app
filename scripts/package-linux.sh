#!/usr/bin/env bash
set -euo pipefail

# Builds Linux release artifacts:
#   - raw binary (kiroku-app-<ver>-linux-<arch>)
#   - portable tarball (.tar.gz with .desktop, .svg, LICENSE)
#   - .deb, .rpm, .pkg.tar.zst, .apk (via nfpm)
#   - .AppImage (via appimagetool, with APPIMAGE_EXTRACT_AND_RUN=1)
#   - SHA256SUMS-linux-<arch> covering every artifact
#   - optional GPG detached .asc signatures on every artifact + checksum file
#
# Usage: scripts/package-linux.sh [--sign-gpg] [--arch x86_64|aarch64] [--require-all]

SIGN_GPG=0
REQUIRE_ALL=0
ARCH="$(uname -m)"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --sign-gpg) SIGN_GPG=1; shift ;;
    --require-all) REQUIRE_ALL=1; shift ;;
    --arch) ARCH="${2:-}"; shift 2 ;;
    *) echo "Unknown flag: $1" >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  x86_64|amd64)
    ARCH_LABEL="x86_64"
    NFPM_ARCH="amd64"
    APPIMAGE_ARCH="x86_64"
    ;;
  aarch64|arm64)
    ARCH_LABEL="aarch64"
    NFPM_ARCH="arm64"
    APPIMAGE_ARCH="aarch64"
    ;;
  *) echo "Unsupported arch: $ARCH" >&2; exit 2 ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(cargo metadata --no-deps --format-version 1 --manifest-path "$REPO_ROOT/Cargo.toml" \
  | python3 -c 'import json,sys; m=json.load(sys.stdin); print(next(p["version"] for p in m["packages"] if p["name"]=="kiroku-app"))')"

BIN_PATH="$REPO_ROOT/target/release/kiroku-app"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Release binary missing: $BIN_PATH (run cargo build --release -p kiroku-app first)" >&2
  exit 1
fi

DIST_DIR="$REPO_ROOT/dist"
PKG_NAME="kiroku-app-${VERSION}-linux-${ARCH_LABEL}"
rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"

# 1. Raw binary
RAW_BIN="$DIST_DIR/$PKG_NAME"
cp "$BIN_PATH" "$RAW_BIN"
chmod 755 "$RAW_BIN"

# 2. Portable tarball (.tar.gz)
STAGE="$DIST_DIR/$PKG_NAME-stage"
TARBALL="$DIST_DIR/${PKG_NAME}.tar.gz"
mkdir -p "$STAGE/share/applications" "$STAGE/share/icons/hicolor/scalable/apps"
cp "$BIN_PATH" "$STAGE/kiroku-app"
chmod 755 "$STAGE/kiroku-app"
cp "$REPO_ROOT/LICENSE" "$STAGE/LICENSE"
cp "$REPO_ROOT/share/kiroku-app.desktop" "$STAGE/share/applications/kiroku-app.desktop"
cp "$REPO_ROOT/share/kiroku-app.svg" "$STAGE/share/icons/hicolor/scalable/apps/kiroku-app.svg"
tar -C "$DIST_DIR" -czf "$TARBALL" --transform "s|^${PKG_NAME}-stage|${PKG_NAME}|" "$PKG_NAME-stage"
rm -rf "$STAGE"

# 3. Distro installers via nfpm (.deb, .rpm, .pkg.tar.zst, .apk)
if command -v nfpm >/dev/null 2>&1; then
  NFPM_CFG="$DIST_DIR/.nfpm-resolved.yaml"
  VERSION="$VERSION" NFPM_ARCH="$NFPM_ARCH" BIN_PATH="$BIN_PATH" REPO_ROOT="$REPO_ROOT" \
    python3 -c '
import os, pathlib, sys
src = pathlib.Path(sys.argv[1]).read_text()
for k in ("VERSION", "NFPM_ARCH", "BIN_PATH", "REPO_ROOT"):
    src = src.replace("${" + k + "}", os.environ[k])
pathlib.Path(sys.argv[2]).write_text(src)
' "$REPO_ROOT/packaging/nfpm/nfpm.yaml" "$NFPM_CFG"
  for fmt in deb rpm archlinux apk; do
    case "$fmt" in
      deb)       ext="deb" ;;
      rpm)       ext="rpm" ;;
      archlinux) ext="pkg.tar.zst" ;;
      apk)       ext="apk" ;;
    esac
    nfpm package \
      --config "$NFPM_CFG" \
      --packager "$fmt" \
      --target "$DIST_DIR/${PKG_NAME}.${ext}"
    echo "[PACKAGED] ${PKG_NAME}.${ext}"
  done
  rm -f "$NFPM_CFG"
else
  msg="nfpm not found — skipped .deb, .rpm, .pkg.tar.zst, .apk"
  if [[ "$REQUIRE_ALL" -eq 1 ]]; then
    echo "$msg" >&2
    exit 1
  fi
  echo "[WARN] $msg" >&2
fi

# 4. Universal AppImage (.AppImage)
if command -v appimagetool >/dev/null 2>&1; then
  APPDIR="$DIST_DIR/Kiroku.AppDir"
  mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/scalable/apps"
  cp "$BIN_PATH" "$APPDIR/usr/bin/kiroku-app"
  chmod 755 "$APPDIR/usr/bin/kiroku-app"
  cp "$REPO_ROOT/share/kiroku-app.desktop" "$APPDIR/kiroku-app.desktop"
  cp "$REPO_ROOT/share/kiroku-app.desktop" "$APPDIR/usr/share/applications/kiroku-app.desktop"
  cp "$REPO_ROOT/share/kiroku-app.svg" "$APPDIR/kiroku-app.svg"
  cp "$REPO_ROOT/share/kiroku-app.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/kiroku-app.svg"
  cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/kiroku-app" "$@"
EOF
  chmod 755 "$APPDIR/AppRun"
  ARCH="$APPIMAGE_ARCH" APPIMAGE_EXTRACT_AND_RUN=1 \
    appimagetool "$APPDIR" "$DIST_DIR/${PKG_NAME}.AppImage"
  rm -rf "$APPDIR"
  echo "[PACKAGED] ${PKG_NAME}.AppImage"
else
  msg="appimagetool not found — skipped .AppImage"
  if [[ "$REQUIRE_ALL" -eq 1 ]]; then
    echo "$msg" >&2
    exit 1
  fi
  echo "[WARN] $msg" >&2
fi

# 5. SHA-256 checksums for every produced artifact
SUMS="$DIST_DIR/SHA256SUMS-linux-${ARCH_LABEL}"
(
  cd "$DIST_DIR"
  rm -f SHA256SUMS-linux-* *.asc
  sha256sum -- * > "$(basename "$SUMS")"
)

# 6. Optional GPG detached signatures on every artifact + checksums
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
  for f in "$DIST_DIR"/*; do
    [[ -f "$f" && "$f" != *.asc ]] || continue
    gpg "${GPG_ARGS[@]}" "$f"
  done
  echo "[SIGNED] Linux GPG detached signatures created"
fi

echo "[DONE] Linux artifacts in $DIST_DIR:"
ls -lh "$DIST_DIR"
