# Kiroku App

Native local and clustered desktop app for **Kiroku**, built on [`kuro-ui`](https://github.com/sh1neiNouzen86/kuro-ui) (`v0.2.0`) with direct SQLite WAL ABI access and signed auto-updates via [`kuro-update`](https://github.com/sh1neiNouzen86/kuro-update) (`v0.1.0`).

## Workspace Layout

This repository is kept separate from the `kiroku` CLI/daemon repo while following a shareable Cargo workspace layout:

```text
kiroku-app/
├── Cargo.toml                 # Workspace root (default-members = ["crates/kiroku-app"])
├── crates/
│   ├── kiroku-search/         # Pure Rust query/regex/tag/FTS5 crate (zero UI deps)
│   └── kiroku-app/            # Native desktop app (kuro-ui, kuro-update, rusqlite, reqwest)
├── packaging/
│   ├── assets/kiroku-app.ico  # Multi-size Windows icon generated from share/kiroku-app.svg
│   ├── msi/kiroku-app.wxs     # WiX v5 per-user MSI installer (%LOCALAPPDATA%\Kiroku)
│   └── update.pub             # Minisign public key used by kuro-update
├── scripts/
│   ├── build-windows.ps1      # Test, release EXE, WiX v5 MSI, portable ZIP, optional signing
│   ├── sign.ps1               # Authenticode SHA-256 + RFC 3161 timestamp
│   ├── verify-signatures.ps1  # Verifies signed & timestamped EXE/MSI outputs
│   ├── release-assets.ps1     # Stages Windows release outputs
│   ├── package-linux.sh       # Linux tarball + SHA256SUMS + optional GPG signatures
│   └── sign-macos.sh          # Codesign, notarize, and staple helper (for future macOS backend)
├── share/
│   ├── kiroku-app.desktop
│   └── kiroku-app.svg
└── .github/workflows/release.yml
```

### Sharing `kiroku-search` with `kiroku` CLI / daemon

Because `crates/kiroku-search` has zero UI, SQLite, or HTTP dependencies, the `kiroku` CLI/daemon repo can depend on it directly as a git dependency:

```toml
[dependencies]
kiroku-search = { git = "https://github.com/sh1neiNouzen86/kiroku-app.git", tag = "v0.2.0" }
```

If both repos are later merged into a single monorepo, `crates/kiroku-search` and `crates/kiroku-app` move in verbatim as workspace members.

## Search Syntax (`kiroku-search`)

Shared consistently across Sessions, Memories, In-Session Find, and transcript highlighting:

| Syntax | Meaning |
| --- | --- |
| `foo bar` | Implicit AND (case-insensitive substring / FTS5 word-prefix for transcripts) |
| `"exact phrase"` | Literal quoted phrase |
| `foo OR bar` / `a \| b` | Alternation (binds tighter than implicit AND) |
| `-term`, `-"a b"`, `-tag:x`, `-/re/` | Exclusion / negation |
| `depl*` | Word-prefix wildcard |
| `/pattern/ism` or `re:pattern` / `regex:pattern` | Linear-time Rust `regex` search |
| `agent:`, `repo:`, `model:`, `collection:`, `branch:`, `title:`, `status:`, `id:`, `file:`, `tool:` | Session field qualifiers |
| `title:`, `repo:`, `collection:`, `kind:`, `scope:`, `agent:` | Memory field qualifiers |
| `role:`/`type:`, `tool:`, `file:`, `content:`/`text:` | In-session event qualifiers |
| `tag:<name>`, `#<name>` | Tag type-in filter (reactive chips + prefix suggestions) |
| `is:pinned`, `pinned:true\|false`, `has:error`, `is:error` | Boolean session/memory filters |

**Regex rule:** A `/pattern/` literal requires **both** an opening and closing `/` (with optional `i`, `s`, `m` flags before a token boundary) so paths like `src/main.rs` or `/home/shin` stay plain text. Syntax follows Rust's linear-time `regex` crate (as in `ripgrep`), `/pattern/flags` follows Vim/JS/Elasticsearch, and `re:` follows Sourcegraph/GitHub/VS Code. Matching is case-insensitive unless opted out with `(?-i)`. Invalid regexes surface a WCAG-safe inline error instead of returning silently empty results.

## Accessibility & Keyboard Controls

- **WCAG 2.1 AA contrast** enforced across every `kuro-ui` `ThemePreset` (unit-tested):
  - Text, placeholders, counters, tag chips, and error messages: `>= 4.5:1`
  - Icons, borders, focus ring, clear button, and caret: `>= 3.0:1`
- **Shortcuts:**
  - `/` or `Ctrl+F`: Focus search (`In-Session Find` when a transcript is open)
  - `ArrowLeft` / `ArrowRight`, `Backspace`, `Delete`, `Ctrl+U`, `Ctrl+V`: Cursor-aware editing
  - `ArrowUp` / `ArrowDown`: Navigate tag suggestions when open, list rows in global search, or matching events in In-Session Find (works accurately in both **Matches** and **All** modes)
  - `Tab` / `Enter`: Accept active tag suggestion (or jump next match in In-Session Find)
  - `Esc`: Close dropdowns/unfocus/clear in-session query/close transcript
  - `Ctrl+T`: Cycle themes live
  - `V`: Toggle formatted blocks vs raw JSONL
  - `D`: Toggle transcript order (`Oldest` / `Newest` first) while a transcript is open
  - Note: `Home` and `End` are not yet mapped in `kuro-ui v0.2.0`'s Linux key handler (`app_linux.rs`).

## Auto-Updates (`kuro-update`)

Configured in `crates/kiroku-app/src/updater.rs` against `sh1neiNouzen86/kiroku-app` releases using minisign-verified `update.json` + `update.json.minisig`.

- Generate a signing key once with `kuro-release keygen <dir>` (from `kuro-update --features release-tool`).
- Place the single-line base64 public key in `packaging/update.pub` and store the secret key in GitHub Actions secret `KURO_UPDATE_KEY` (with `KURO_UPDATE_KEY_PASSWORD`).
- Controls live under **Cluster & Themes → APP UPDATES** (`Check for Updates`, `Install Update`, `Auto-Update: On/Off`).
- Development builds (`target/debug`, `target/release`) are never self-replaced. Set `KURO_UPDATE_DISABLE=1` to disable background checks.

## Signing, Packaging & Release

Tagging `v*.*.*` triggers `.github/workflows/release.yml`, which refuses unsigned releases when required secrets are missing:

| Platform | Outputs | Signing & Checksums | Status |
| --- | --- | --- | --- |
| Windows x64 | `kiroku-app-<ver>-x64.msi` (WiX v5, `%LOCALAPPDATA%\Kiroku`), `kiroku-app-<ver>-x64-portable.zip`, `kiroku-app.exe` | Authenticode SHA-256 + RFC 3161 timestamp (`signtool.exe`), `SHA256SUMS`, GPG `.asc`, `kuro-update` minisign manifest | Ready (requires `SIGNING_CERT_BASE64`, `SIGNING_CERT_PASSWORD`, `KURO_UPDATE_KEY`, `KURO_UPDATE_KEY_PASSWORD`) |
| Linux x86_64 | Raw binary, `.tar.gz`, `.deb` (Debian/Ubuntu/Mint), `.rpm` (Fedora/RHEL/openSUSE), `.pkg.tar.zst` (Arch/Omarchy/Manjaro), `.apk` (Alpine), `.AppImage` (universal) + `packaging/arch/PKGBUILD` | GPG detached `.asc` on every artifact + `SHA256SUMS` + `kuro-update` minisign manifest | Ready (requires `LINUX_GPG_PRIVATE_KEY`, optional `LINUX_GPG_KEY_ID`/`LINUX_GPG_PASSPHRASE`, `KURO_UPDATE_KEY`) |
| macOS | `kiroku-search` tested in CI; `scripts/sign-macos.sh` ready for `codesign` + `notarytool` + `stapler` | Developer ID + notarization | **GUI blocked on `kuro-ui`**: `kuro-ui v0.2.0` only implements Windows and Linux backends |

Optional `packaging/codesign.cer` pins the expected Authenticode signer thumbprint in `scripts/verify-signatures.ps1`.

### Cutting a Release

```sh
# 1. Populate packaging/update.pub (and optionally packaging/codesign.cer)
# 2. Ensure GitHub Actions secrets are configured
# 3. Verify locally
cargo test --workspace
cargo build --release -p kiroku-app
# 4. Tag and push matching Cargo.toml version
git tag v0.2.0 && git push origin main v0.2.0
```

## Development & Audit

```sh
cargo test --workspace
cargo build --release -p kiroku-app
./target/release/kiroku-app --render-audit /tmp/kiroku-audit
./scripts/package-linux.sh --arch "$(uname -m)"
```

## License

MIT — see [LICENSE](LICENSE).
