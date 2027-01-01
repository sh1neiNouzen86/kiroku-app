# 記 Kiroku App (記録)

Native local and clustered desktop client for **[Kiroku (`sh1neiNouzen86/kiroku`)](https://github.com/sh1neiNouzen86/kiroku)**, built on [`kuro-ui`](https://github.com/sh1neiNouzen86/kuro-ui) (`v0.2.0`) with direct SQLite WAL ABI access, shared query parsing (`kiroku-search`), and signed auto-updates via [`kuro-update`](https://github.com/sh1neiNouzen86/kuro-update) (`v0.1.0`).

Reads the same local SQLite WAL database populated by `kiroku-ship` (zero loopback HTTP for local reads) and connects to remote `kirokud` cluster hubs over HTTP.

## Ecosystem Fit (`kiroku` + `kiroku-app`)

| Repo / Crate | Role |
| --- | --- |
| **`kiroku`** (`kirokud`, `kiroku-ship`, `kiroku`, `kiroku-core`, `kiroku-store`, `kiroku-adapters`, `web/`, `k8s/`) | Self-hosted hub (`axum` + SQLite WAL + FTS5 + `/v1/stream` + `/mcp`), incremental edge collector (**Codex**, **OpenCode**, **Claude Code**, **Antigravity**, **Pi**, and agent memories with mandatory secret redaction), CLI, React SPA, and Kubernetes manifests |
| **`kiroku-app/crates/kiroku-search`** | Pure Rust query/regex/tag/FTS5 library crate (zero UI, SQLite, or HTTP deps) shared cleanly as a git dependency |
| **`kiroku-app/crates/kiroku-app`** | Native desktop app (`kuro-ui` + `kuro-update` + direct `rusqlite` WAL ABI + remote hub client) |

### Sharing `kiroku-search` with `kiroku`

`kiroku-app` is kept separate from `kiroku` so the public desktop client can version and release independently while `kiroku` consumes the shared query engine directly:

```toml
[dependencies]
kiroku-search = { git = "https://github.com/sh1neiNouzen86/kiroku-app.git", tag = "v0.2.0" }
```

If both repos are later colocated in a single Cargo workspace monorepo, `crates/kiroku-search` and `crates/kiroku-app` move in verbatim as workspace members.

## Workspace Layout

```text
kiroku-app/
├── Cargo.toml                 # Workspace root (default-members = ["crates/kiroku-app"])
├── crates/
│   ├── kiroku-search/         # Pure Rust query parser, regex engine, tag matcher & FTS5 compiler
│   └── kiroku-app/            # Native desktop client (main, client, blocks, searchbox, timeline, updater)
├── packaging/
│   ├── arch/PKGBUILD          # Arch Linux / Omarchy package recipe
│   ├── assets/kiroku-app.ico  # Multi-size Windows icon generated from share/kiroku-app.svg
│   ├── msi/kiroku-app.wxs     # WiX v5 per-user MSI installer (%LOCALAPPDATA%\Kiroku)
│   ├── nfpm/nfpm.yaml         # Linux .deb, .rpm, .pkg.tar.zst, .apk config
│   └── update.pub             # Minisign public key used by kuro-update
├── scripts/
│   ├── build-windows.ps1      # Test, release EXE, WiX v5 MSI, portable ZIP, optional signing
│   ├── sign.ps1               # Authenticode SHA-256 + RFC 3161 timestamp
│   ├── verify-signatures.ps1  # Verifies signed & timestamped EXE/MSI outputs
│   ├── release-assets.ps1     # Stages Windows release outputs
│   ├── package-linux.sh       # Raw binary, .tar.gz, .deb, .rpm, .pkg.tar.zst, .apk, .AppImage, checksums & GPG
│   └── sign-macos.sh          # Codesign, notarize, and staple helper (for future macOS backend)
├── share/
│   ├── kiroku-app.desktop
│   └── kiroku-app.svg
└── .github/workflows/release.yml
```

## Desktop Features

- **Direct SQLite WAL ABI + Multi-Cluster Hubs:** Sub-millisecond local reads against `~/.local/share/kiroku/kiroku.db` (`kiroku-ship` output) alongside live switching to configured `kirokud` peer hubs (`Cluster & Themes`).
- **Session & Memory Curation:** Inspect formatted **Blocks** or raw **JSONL**, pin, fork, combine, generate deterministic handoff briefs, and nuke with tombstones (`session_tombstones` / `memory_tombstones` so `kiroku-ship` won't re-ingest).
- **Active-Session Nuke Guard:** Sessions with `status == "running"` (or listed in comma-separated `KIROKU_ACTIVE_SESSION_ID`) are protected at both the SQLite transaction layer and UI (`In Use` replaces `Nuke` on live sessions; bulk nuke skips them and reports exact deleted/skipped counts).
- **Transcript Direction Toggle (`Oldest` / `Newest`):** Flip chronological order right from the transcript header (`D` shortcut) with true latest-event paging, synced across `Blocks`, `JSONL`, search, and match jumps.
- **Grok-Style Timeline Marker Rail:** Slim right-edge tick rail for `user` turns, `error` events, and in-session search matches, with viewport highlight, hover preview tooltip (`#seq · ROLE · HH:MM:SS` + excerpt), and click-to-jump.
- **Unified Search (`kiroku-search`):** Shared across Sessions, Memories, In-Session Find, and highlight spans.
- **Soft Model Pricing (`pricing.toml`):** Matches `kiroku` — rates are never hardcoded or version-controlled. Displays costs from your untracked `~/.config/kiroku/pricing.toml` (scaffolded via `kiroku pricing download`).
- **Themes:** `Omatsuri Sumi`, `Omatsuri Washi`, `Zed Dark`, `Win10 Fluent Dark`, `Win10 Fluent Light`, and `System Fluent Auto` (`Ctrl+T` cycles live).

## Search Syntax (`kiroku-search`)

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
  - `ArrowUp` / `ArrowDown`: Navigate tag suggestions when open, list rows in global search, or matching events in In-Session Find (both **Matches** and **All** modes)
  - `Tab` / `Enter`: Accept active tag suggestion (or jump next match in In-Session Find)
  - `D`: Toggle transcript direction (`Oldest` / `Newest`) when a session is open
  - `V`: Toggle formatted `Blocks` vs raw `JSONL`
  - `Esc`: Close dropdowns / unfocus / clear in-session query / close transcript
  - `Ctrl+T`: Cycle themes live
  - `R` / `Ctrl+R`: Refresh
  - `Ctrl+1..4`: Switch views (`Sessions`, `Memories`, `Burn & Pricing`, `Cluster & Themes`)
  - *Note:* `Home` and `End` are not yet mapped in `kuro-ui v0.2.0`'s Linux key handler (`app_linux.rs`).

## Install & Releases

Download from **[GitHub Releases](https://github.com/sh1neiNouzen86/kiroku-app/releases)**:

| Platform | Outputs | Verification & Signing | Status |
| --- | --- | --- | --- |
| Windows x64 | `kiroku-app-<ver>-x64.msi` (WiX v5, `%LOCALAPPDATA%\Kiroku`), `kiroku-app-<ver>-x64-portable.zip`, `kiroku-app.exe` | `SHA256SUMS`, Authenticode SHA-256 + RFC 3161 timestamp (`signtool.exe`), `kuro-update` minisign manifest | CI ready; signed releases require `SIGNING_CERT_BASE64`, `SIGNING_CERT_PASSWORD`, `KURO_UPDATE_KEY`, `KURO_UPDATE_KEY_PASSWORD` |
| Linux x86_64 | Raw binary, `.tar.gz`, `.deb` (Debian/Ubuntu/Mint), `.rpm` (Fedora/RHEL/openSUSE), `.pkg.tar.zst` (Arch/Omarchy/Manjaro), `.apk` (Alpine), `.AppImage` (universal) + `packaging/arch/PKGBUILD` | `SHA256SUMS`, GPG detached `.asc` on every artifact, `kuro-update` minisign manifest | CI ready; signed releases require `LINUX_GPG_PRIVATE_KEY` (optional `LINUX_GPG_KEY_ID`, `LINUX_GPG_PASSPHRASE`), `KURO_UPDATE_KEY` |
| macOS | `kiroku-search` tested in CI; `scripts/sign-macos.sh` ready for `codesign` + `notarytool` + `stapler` | Developer ID + notarization | **GUI blocked on `kuro-ui`**: `kuro-ui v0.2.0` only implements Windows and Linux backends |

Verify downloads:
```sh
sha256sum -c SHA256SUMS
gpg --verify SHA256SUMS.asc SHA256SUMS        # on signed tag releases
```

## Auto-Updates (`kuro-update`)

Configured in `crates/kiroku-app/src/updater.rs` against `sh1neiNouzen86/kiroku-app` releases using minisign-verified `update.json` + `update.json.minisig`.

- Generate a signing key once with `kuro-release keygen <dir>` (from `kuro-update --features release-tool`).
- Place the single-line base64 public key in `packaging/update.pub` and store the secret key in GitHub Actions secret `KURO_UPDATE_KEY` (with `KURO_UPDATE_KEY_PASSWORD`).
- Controls live under **Cluster & Themes → APP UPDATES** (`Check for Updates`, `Install Update`, `Auto-Update: On/Off`).
- Development builds (`target/debug`, `target/release`) are never self-replaced. Set `KURO_UPDATE_DISABLE=1` to disable background checks.

### Cutting a Signed Release

```sh
# 1. Populate packaging/update.pub (and optionally packaging/codesign.cer)
# 2. Configure GitHub Actions signing secrets listed above
# 3. Verify locally
cargo test --workspace
cargo build --release -p kiroku-app
# 4. Tag and push matching Cargo.toml version
git tag v0.2.1 && git push origin main v0.2.1
```

## Local Development & Audit

Pair with `kiroku` (`./install.sh` or `.\install.ps1` in `sh1neiNouzen86/kiroku` so `kiroku-ship` populates `~/.local/share/kiroku/kiroku.db` and `kiroku pricing download` scaffolds `~/.config/kiroku/pricing.toml`):

```sh
cargo test --workspace
cargo build --release -p kiroku-app
./target/release/kiroku-app --render-audit /tmp/kiroku-audit
./scripts/package-linux.sh --arch "$(uname -m)"
```

On Windows:
```powershell
.\scripts\build-windows.ps1 -All
```

## License

MIT — see [LICENSE](LICENSE).
