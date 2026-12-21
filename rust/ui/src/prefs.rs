//! UI preferences and path resolution. Everything honours `SINGCTL_CONFIG_DIR`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

const PREFS_FILE: &str = "ui-prefs.json";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub const ALL: [ThemePref; 3] = [ThemePref::System, ThemePref::Light, ThemePref::Dark];

    pub fn label_ru(self) -> &'static str {
        match self {
            ThemePref::System => "Системная",
            ThemePref::Light => "Светлая",
            ThemePref::Dark => "Тёмная",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevelFilter {
    #[default]
    All,
    Info,
    Warn,
    Error,
}

impl LogLevelFilter {
    pub const ALL: [LogLevelFilter; 4] = [
        LogLevelFilter::All,
        LogLevelFilter::Info,
        LogLevelFilter::Warn,
        LogLevelFilter::Error,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            LogLevelFilter::All => "Все",
            LogLevelFilter::Info => "Информация",
            LogLevelFilter::Warn => "Предупреждения",
            LogLevelFilter::Error => "Ошибки",
        }
    }

    pub fn matches(self, level: &str) -> bool {
        match self {
            LogLevelFilter::All => true,
            LogLevelFilter::Info => {
                level.eq_ignore_ascii_case("info") || level.eq_ignore_ascii_case("debug")
            }
            LogLevelFilter::Warn => {
                level.eq_ignore_ascii_case("warn") || level.eq_ignore_ascii_case("warning")
            }
            LogLevelFilter::Error => level.eq_ignore_ascii_case("error"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    pub theme: ThemePref,
    /// Chrome (sidebar and header) opacity in percent, clamped to 80..=100.
    pub opacity: u8,
    pub show_menu_bar: bool,
    pub confirm_before_vpn: bool,
    pub log_level: LogLevelFilter,
    pub log_follow: bool,
    pub log_retention: u32,
    pub last_update_check_unix: Option<i64>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: ThemePref::System,
            opacity: 92,
            show_menu_bar: true,
            confirm_before_vpn: true,
            log_level: LogLevelFilter::All,
            log_follow: true,
            log_retention: 2000,
            last_update_check_unix: None,
        }
    }
}

impl UiPrefs {
    pub fn clamp(&mut self) {
        self.opacity = self.opacity.clamp(80, 100);
        self.log_retention = self.log_retention.clamp(200, 10_000);
    }
}

/// Resolves the config directory from an environment lookup and home folder.
/// Kept pure so tests never mutate process environment variables.
pub fn config_dir_from(config_env: Option<&str>, home: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(dir) = config_env.map(str::trim).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = home.ok_or_else(|| {
        "Не удалось определить каталог конфигурации: задайте SINGCTL_CONFIG_DIR или HOME"
            .to_string()
    })?;
    Ok(home.join(".config").join("singctl"))
}

pub fn config_dir() -> Result<PathBuf, String> {
    let env = std::env::var("SINGCTL_CONFIG_DIR").ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    config_dir_from(env.as_deref(), home.as_deref())
}

pub fn prefs_path(dir: &Path) -> PathBuf {
    dir.join(PREFS_FILE)
}

pub fn load_prefs(dir: &Path) -> UiPrefs {
    let path = prefs_path(dir);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return UiPrefs::default();
    };
    if !meta.file_type().is_file() || meta.len() > 64 * 1024 {
        return UiPrefs::default();
    }
    let Ok(data) = fs::read(&path) else {
        return UiPrefs::default();
    };
    let mut prefs: UiPrefs = serde_json::from_slice(&data).unwrap_or_default();
    prefs.clamp();
    prefs
}

pub fn save_prefs(dir: &Path, prefs: &UiPrefs) -> Result<(), String> {
    let mut prefs = prefs.clone();
    prefs.clamp();
    fs::create_dir_all(dir)
        .map_err(|e| format!("Не удалось создать каталог настроек {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let path = prefs_path(dir);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "Отказ записи настроек: {} является символической ссылкой",
            path.display()
        ));
    }
    let data = serde_json::to_vec_pretty(&prefs)
        .map_err(|e| format!("Не удалось сериализовать настройки интерфейса: {e}"))?;
    atomic_write_private(&path, &data)
        .map_err(|e| format!("Не удалось сохранить настройки {}: {e}", path.display()))
}

fn atomic_write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent directory"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|v| v.to_str()).unwrap_or("prefs"),
        std::process::id(),
        seq
    ));
    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_prefers_env_and_accepts_home_fallback() {
        let from_env = config_dir_from(Some("/tmp/synth-cfg"), Some(Path::new("/home/u"))).unwrap();
        assert_eq!(from_env, PathBuf::from("/tmp/synth-cfg"));
        let from_home = config_dir_from(None, Some(Path::new("/home/u"))).unwrap();
        assert_eq!(from_home, PathBuf::from("/home/u/.config/singctl"));
        assert!(config_dir_from(Some("  "), None).is_err());
    }

    #[test]
    fn prefs_roundtrip_clamps_opacity_and_log_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let p = UiPrefs {
            theme: ThemePref::Dark,
            opacity: 150,
            log_retention: 1,
            ..Default::default()
        };
        save_prefs(tmp.path(), &p).unwrap();
        let loaded = load_prefs(tmp.path());
        assert_eq!(loaded.theme, ThemePref::Dark);
        assert_eq!(loaded.opacity, 100);
        assert_eq!(loaded.log_retention, 200);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(prefs_path(tmp.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn corrupt_or_symlink_prefs_fall_back_and_refuse_write() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(prefs_path(tmp.path()), b"{broken").unwrap();
        assert_eq!(load_prefs(tmp.path()), UiPrefs::default());

        #[cfg(unix)]
        {
            let target = tmp.path().join("target.json");
            fs::write(&target, b"{}").unwrap();
            fs::remove_file(prefs_path(tmp.path())).unwrap();
            std::os::unix::fs::symlink(&target, prefs_path(tmp.path())).unwrap();
            assert!(save_prefs(tmp.path(), &UiPrefs::default()).is_err());
        }
    }
}
