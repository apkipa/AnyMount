#[cfg(feature = "daemon")]
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(feature = "daemon")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "daemon")]
use std::time::SystemTime;

/// How the active AnyMount home directory was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeMode {
    Explicit,
    Portable,
    User,
}

impl HomeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Portable => "portable",
            Self::User => "user",
        }
    }
}

/// Resolved AnyMount data/config root (`graphs/*.toml`, `logs/daemon.log`).
///
/// Resolution priority:
/// 1. Explicit `--home <DIR>` CLI flag
/// 2. `ANYMOUNT_HOME` environment variable
/// 3. Portable auto-detection: `<exe_dir>/anymount-data` when that directory exists
/// 4. OS user config directory (`%APPDATA%\anymount` on Windows, `$XDG_CONFIG_HOME/anymount`
///    or `$HOME/.config/anymount` on Unix)
#[derive(Debug, Clone)]
pub struct HomeDir {
    pub root: PathBuf,
    pub mode: HomeMode,
}

/// Lightweight file modification fingerprint used to detect external TOML edits.
#[cfg(feature = "daemon")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

#[cfg(feature = "daemon")]
impl FileStamp {
    pub fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

impl HomeDir {
    pub fn resolve(explicit: Option<&Path>) -> Self {
        if let Some(dir) = explicit {
            return Self {
                root: dir.to_path_buf(),
                mode: HomeMode::Explicit,
            };
        }
        if let Ok(env_dir) = std::env::var("ANYMOUNT_HOME")
            && !env_dir.trim().is_empty()
        {
            return Self {
                root: PathBuf::from(env_dir),
                mode: HomeMode::Explicit,
            };
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            let portable = exe_dir.join("anymount-data");
            if portable.is_dir() {
                return Self {
                    root: portable,
                    mode: HomeMode::Portable,
                };
            }
        }
        Self {
            root: default_user_config_dir(),
            mode: HomeMode::User,
        }
    }

    pub fn graphs_dir(&self) -> PathBuf {
        self.root.join("graphs")
    }

    #[cfg(all(feature = "daemon", feature = "script"))]
    pub fn scripts_dir(&self) -> PathBuf {
        self.root.join("scripts")
    }

    #[cfg(all(feature = "daemon", feature = "script"))]
    pub fn script_path(&self, id: &str) -> Result<PathBuf, String> {
        let clean = anymount_op_script::validate_preset_id(id)?;
        Ok(self.scripts_dir().join(format!("{clean}.rhai")))
    }

    #[cfg(feature = "daemon")]
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    #[cfg(feature = "daemon")]
    pub fn daemon_log_path(&self) -> PathBuf {
        self.logs_dir().join("daemon.log")
    }

    pub fn graph_path(&self, name: &str) -> Result<PathBuf, String> {
        validate_graph_name(name)?;
        Ok(self.graphs_dir().join(format!("{name}.toml")))
    }

    /// Discovers all valid `*.toml` files inside `<home>/graphs/`.
    #[cfg(feature = "daemon")]
    pub fn list_graph_files(&self) -> Vec<(String, PathBuf)> {
        let dir = self.graphs_dir();
        let Ok(rd) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && validate_graph_name(stem).is_ok()
            {
                out.push((stem.to_string(), path));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Atomically writes `<home>/graphs/<name>.toml` (temp file + rename).
    #[cfg(feature = "daemon")]
    pub fn write_graph_atomic(&self, name: &str, content: &str) -> Result<PathBuf, String> {
        let target = self.graph_path(name)?;
        write_file_atomic(&target, content)?;
        Ok(target)
    }

    #[cfg(feature = "daemon")]
    pub fn delete_graph_file(&self, name: &str) -> Result<bool, String> {
        let target = self.graph_path(name)?;
        if !target.exists() {
            return Ok(false);
        }
        fs::remove_file(&target)
            .map_err(|e| format!("failed to delete {}: {e}", target.display()))?;
        Ok(true)
    }
}

/// Atomically writes a UTF-8 file to `target` using a sibling temp file + rename.
#[cfg(feature = "daemon")]
pub fn write_file_atomic(target: &Path, content: &str) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    let stem = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("graph");
    let tmp = dir.join(format!(
        ".{stem}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, content)
        .map_err(|e| format!("failed to write temp file {}: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(target);
        if let Err(e2) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "failed to atomically save {}: {e} / {e2}",
                target.display()
            ));
        }
    }
    Ok(())
}

/// Validates a graph name so it is safe as both a URL segment and a `<name>.toml` filename.
pub fn validate_graph_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("graph name must be 1..=64 characters".to_string());
    }
    if name.starts_with('.') {
        return Err("graph name must not start with '.'".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(
            "graph name may only contain ASCII letters, digits, '-', '_', and '.'".to_string(),
        );
    }
    Ok(())
}

/// Derives a clean graph name from a `.toml` file path stem.
#[cfg(feature = "daemon")]
pub fn derive_graph_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("graph");
    let cleaned: String = raw
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                b as char
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    if trimmed.is_empty() {
        "graph".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn default_user_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("anymount");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile).join(".anymount");
        }
        PathBuf::from(".anymount")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("anymount");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home).join(".config").join("anymount");
        }
        PathBuf::from(".anymount")
    }
}
