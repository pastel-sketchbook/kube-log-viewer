//! Lightweight user preferences persisted to `prefs.toml`.
//!
//! The file lives under the platform config directory:
//!   - macOS: `~/Library/Application Support/kube-log-viewer/prefs.toml`
//!   - Linux: `~/.config/kube-log-viewer/prefs.toml`
//!
//! External schema keys (`theme`, `context`, `namespace`) stay strictly
//! backward-compatible. Persistence is abstracted behind [`PrefsStore`] so
//! tests remain hermetic and never touch the host filesystem.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

/// On-disk representation of user preferences (stable `prefs.toml` contract).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    /// The `name` field of the last selected theme.
    #[serde(default)]
    pub theme: Option<String>,

    /// Last selected Kubernetes context name.
    #[serde(default)]
    pub context: Option<String>,

    /// Last selected namespace within the context.
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Boundary port for loading and saving [`Prefs`].
pub trait PrefsStore: Send + Sync {
    fn load(&self) -> Prefs;
    fn save(&self, prefs: &Prefs);
}

/// Platform config-directory file implementation of [`PrefsStore`].
#[derive(Debug, Default)]
pub struct FilePrefsStore {
    explicit_path: Option<PathBuf>,
}

impl FilePrefsStore {
    /// Store using the standard platform config directory (`prefs.toml`).
    pub fn platform_default() -> Self {
        Self {
            explicit_path: None,
        }
    }

    /// Store pinned to an explicit file path (useful for integration tests).
    pub fn at_path(path: PathBuf) -> Self {
        Self {
            explicit_path: Some(path),
        }
    }

    fn resolve_path(&self) -> Option<PathBuf> {
        if let Some(ref path) = self.explicit_path {
            return Some(path.clone());
        }
        Some(
            dirs::config_dir()?
                .join("kube-log-viewer")
                .join("prefs.toml"),
        )
    }
}

impl PrefsStore for FilePrefsStore {
    fn load(&self) -> Prefs {
        let Some(path) = self.resolve_path() else {
            debug!("config dir not available; using default prefs");
            return Prefs::default();
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("prefs file not found at {}, using defaults", path.display());
                return Prefs::default();
            }
            Err(e) => {
                warn!("failed to read prefs file {}: {e}", path.display());
                return Prefs::default();
            }
        };

        match toml::from_str::<Prefs>(&content) {
            Ok(prefs) => {
                debug!("loaded prefs from {}", path.display());
                prefs
            }
            Err(e) => {
                warn!("failed to parse prefs file {}: {e}", path.display());
                Prefs::default()
            }
        }
    }

    fn save(&self, prefs: &Prefs) {
        let Some(path) = self.resolve_path() else {
            warn!("config dir not available; cannot save prefs");
            return;
        };

        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            warn!("failed to create config dir {}: {e}", parent.display());
            return;
        }

        let content = match toml::to_string_pretty(prefs) {
            Ok(c) => c,
            Err(e) => {
                warn!("failed to serialize prefs: {e}");
                return;
            }
        };

        if let Err(e) = std::fs::write(&path, content) {
            warn!("failed to write prefs file {}: {e}", path.display());
        } else {
            debug!("saved prefs to {}", path.display());
        }
    }
}

/// In-memory [`PrefsStore`] for hermetic tests.
#[derive(Debug, Default)]
pub struct MemoryPrefsStore {
    state: Mutex<Prefs>,
}

impl MemoryPrefsStore {
    pub fn new(initial: Prefs) -> Self {
        Self {
            state: Mutex::new(initial),
        }
    }

    pub fn snapshot(&self) -> Prefs {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl PrefsStore for MemoryPrefsStore {
    fn load(&self) -> Prefs {
        self.snapshot()
    }

    fn save(&self, prefs: &Prefs) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = prefs.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_toml_serialization() {
        let prefs = Prefs {
            theme: Some("Gruvbox Dark".into()),
            context: Some("my-cluster".into()),
            namespace: Some("production".into()),
        };
        let toml_str = toml::to_string_pretty(&prefs).expect("serialize");
        let parsed: Prefs = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed, prefs);
    }

    #[test]
    fn empty_toml_yields_defaults() {
        let parsed: Prefs = toml::from_str("").expect("deserialize");
        assert_eq!(parsed, Prefs::default());
    }

    #[test]
    fn backwards_compatible_toml_without_new_fields() {
        let parsed: Prefs = toml::from_str("theme = \"Dark\"").expect("deserialize");
        assert_eq!(parsed.theme.as_deref(), Some("Dark"));
        assert!(parsed.context.is_none());
        assert!(parsed.namespace.is_none());
    }

    #[test]
    fn file_prefs_store_round_trips_hermetically_in_temp_dir() {
        let dir = std::env::temp_dir().join("klv-test-prefs-store");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("prefs.toml");

        let store = FilePrefsStore::at_path(path.clone());
        assert_eq!(store.load(), Prefs::default());

        let updated = Prefs {
            theme: Some("Gruvbox Dark".into()),
            context: Some("aks-prod".into()),
            namespace: Some("payments".into()),
        };
        store.save(&updated);
        assert_eq!(store.load(), updated);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_prefs_store_persists_in_memory_only() {
        let store = MemoryPrefsStore::new(Prefs {
            theme: Some("Dark".into()),
            ..Default::default()
        });
        assert_eq!(store.load().theme.as_deref(), Some("Dark"));

        store.save(&Prefs {
            theme: Some("Gruvbox Dark".into()),
            context: Some("ctx-1".into()),
            namespace: Some("ns-1".into()),
        });
        assert_eq!(store.snapshot().theme.as_deref(), Some("Gruvbox Dark"));
        assert_eq!(store.snapshot().context.as_deref(), Some("ctx-1"));
    }
}
