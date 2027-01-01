//! Signed auto-update integration powered by `kuro-update` (minisign-verified GitHub Releases).
//!
//! Reads the base64 minisign public key from `packaging/update.pub` at compile time
//! (ignoring blank lines and `#` comments). Until a real key is committed there, update
//! checks fail cleanly with a configuration hint instead of panicking or skipping verification.

use kuro_update::{App, InstallKind, Update};
use std::sync::mpsc::{self, Receiver, Sender};

const RAW_UPDATE_PUBKEY: &str = include_str!("../../../packaging/update.pub");

#[cfg(windows)]
const APP_FILES: &[&str] = &["kiroku-app.exe"];
#[cfg(not(windows))]
const APP_FILES: &[&str] = &["kiroku-app"];

#[cfg(windows)]
const APP_GUI: &str = "kiroku-app.exe";
#[cfg(not(windows))]
const APP_GUI: &str = "kiroku-app";

/// Extracts the first non-empty, non-comment line from `raw` as a static slice.
fn parse_pubkey(raw: &str) -> &str {
    raw.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
}

pub fn public_key() -> &'static str {
    parse_pubkey(RAW_UPDATE_PUBKEY)
}

pub fn is_configured() -> bool {
    !public_key().is_empty()
}

pub fn app() -> App {
    App {
        name: "kiroku-app",
        repo: "sh1neiNouzen86/kiroku-app",
        version: env!("CARGO_PKG_VERSION"),
        public_key: public_key(),
        msi_dir: "Kiroku",
        files: APP_FILES,
        gui: APP_GUI,
    }
}

pub fn install_kind_label(kind: InstallKind) -> &'static str {
    match kind {
        InstallKind::Msi => "MSI",
        InstallKind::Portable => "Portable",
        InstallKind::Store => "Store",
        InstallKind::Dev => "Dev build",
    }
}

pub enum UpdateMsg {
    UpToDate(String),
    Available(Update),
    Installed(String),
    Error(String),
}

pub struct UpdaterState {
    pub checking: bool,
    pub installing: bool,
    pub available: Option<Update>,
    pub staged_version: Option<String>,
    pub auto_enabled: bool,
    pub status: String,
    pub is_error: bool,
    tx: Sender<UpdateMsg>,
    rx: Receiver<UpdateMsg>,
}

impl UpdaterState {
    pub fn new(auto_start: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let app = app();
        let configured = is_configured();
        let auto_enabled = app.auto_enabled();
        let kind = app.install_kind();

        let status = if !configured {
            "Release key pending (set packaging/update.pub)".into()
        } else if matches!(kind, InstallKind::Dev) {
            format!("v{} · Dev build (auto-replace disabled)", env!("CARGO_PKG_VERSION"))
        } else if matches!(kind, InstallKind::Store) {
            format!("v{} · Managed by Microsoft Store", env!("CARGO_PKG_VERSION"))
        } else if !auto_enabled {
            format!("v{} · Auto-update paused", env!("CARGO_PKG_VERSION"))
        } else {
            format!("v{} · Signed updates enabled", env!("CARGO_PKG_VERSION"))
        };

        if auto_start && configured && matches!(kind, InstallKind::Msi | InstallKind::Portable) {
            let tx_auto = tx.clone();
            app.spawn_auto(None, move |version| {
                let _ = tx_auto.send(UpdateMsg::Installed(version.to_string()));
            });
        }

        Self {
            checking: false,
            installing: false,
            available: None,
            staged_version: None,
            auto_enabled,
            status,
            is_error: false,
            tx,
            rx,
        }
    }

    pub fn install_kind(&self) -> InstallKind {
        app().install_kind()
    }

    /// Drains background update events; returns an optional `(toast, is_error)`.
    pub fn drain(&mut self) -> Option<(String, bool)> {
        let mut toast = None;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UpdateMsg::UpToDate(ver) => {
                    self.checking = false;
                    self.available = None;
                    self.status = format!("Up to date (v{ver})");
                    self.is_error = false;
                    toast = Some((self.status.clone(), false));
                }
                UpdateMsg::Available(update) => {
                    self.checking = false;
                    let ver = update.version.to_string();
                    self.status = format!(
                        "Update v{ver} ready ({}) — click Install Update",
                        install_kind_label(update.kind)
                    );
                    self.is_error = false;
                    self.available = Some(update);
                    toast = Some((self.status.clone(), false));
                }
                UpdateMsg::Installed(ver) => {
                    self.installing = false;
                    self.available = None;
                    self.staged_version = Some(ver.clone());
                    self.status = format!("Update v{ver} staged — restart Kiroku to apply");
                    self.is_error = false;
                    toast = Some((self.status.clone(), false));
                }
                UpdateMsg::Error(err) => {
                    self.checking = false;
                    self.installing = false;
                    self.status = err;
                    self.is_error = true;
                    toast = Some((self.status.clone(), true));
                }
            }
        }
        toast
    }

    pub fn check_async(&mut self) {
        if self.checking || self.installing {
            return;
        }
        if !is_configured() {
            self.status = "Updates not configured: add minisign key to packaging/update.pub".into();
            self.is_error = true;
            return;
        }
        self.checking = true;
        self.is_error = false;
        self.status = "Checking signed GitHub release…".into();
        let tx = self.tx.clone();
        let app = app();
        std::thread::spawn(move || match app.check() {
            Ok(Some(update)) => {
                let _ = tx.send(UpdateMsg::Available(update));
            }
            Ok(None) => {
                let _ = tx.send(UpdateMsg::UpToDate(app.version.to_string()));
            }
            Err(e) => {
                let _ = tx.send(UpdateMsg::Error(format!("Update check failed: {e}")));
            }
        });
    }

    pub fn install_async(&mut self) {
        if self.installing {
            return;
        }
        let Some(update) = self.available.clone() else {
            return;
        };
        if !matches!(update.kind, InstallKind::Msi | InstallKind::Portable) {
            self.status = format!(
                "Cannot self-update {} installs",
                install_kind_label(update.kind)
            );
            self.is_error = true;
            return;
        }
        self.installing = true;
        self.is_error = false;
        self.status = format!("Downloading & verifying v{}…", update.version);
        let tx = self.tx.clone();
        let app = app();
        std::thread::spawn(move || match app.install(&update, None) {
            Ok(()) => {
                let _ = tx.send(UpdateMsg::Installed(update.version.to_string()));
            }
            Err(e) => {
                let _ = tx.send(UpdateMsg::Error(format!("Update install failed: {e}")));
            }
        });
    }

    pub fn toggle_auto(&mut self) {
        let next = !self.auto_enabled;
        match app().set_auto_enabled(next) {
            Ok(()) => {
                self.auto_enabled = next;
                self.is_error = false;
                self.status = if next {
                    "Auto-update enabled (every 6h)".into()
                } else {
                    "Auto-update disabled".into()
                };
            }
            Err(e) => {
                self.is_error = true;
                self.status = format!("Could not save auto-update preference: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn parse_pubkey_skips_comments_and_blanks() {
        assert_eq!(parse_pubkey(""), "");
        assert_eq!(parse_pubkey("# comment\n  # another\n\n"), "");
        assert_eq!(
            parse_pubkey("# header\n  RWTestKey123  \n"),
            "RWTestKey123"
        );
    }

    #[test]
    fn install_kind_labels_cover_all_variants() {
        assert_eq!(install_kind_label(InstallKind::Msi), "MSI");
        assert_eq!(install_kind_label(InstallKind::Portable), "Portable");
        assert_eq!(install_kind_label(InstallKind::Store), "Store");
        assert_eq!(install_kind_label(InstallKind::Dev), "Dev build");
        assert_eq!(
            kuro_update::install_kind_of(
                Path::new("/tmp/kiroku-app/target/release/kiroku-app"),
                None,
                "Kiroku"
            ),
            InstallKind::Dev
        );
    }

    #[test]
    fn unconfigured_check_reports_clean_error_without_panic() {
        let mut state = UpdaterState::new(false);
        if !is_configured() {
            state.check_async();
            assert!(state.is_error);
            assert!(state.status.contains("packaging/update.pub"));
        }
    }
}
