use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static CFG_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

pub const APP_ID: &str = "io.github.marblemanprime.Dayscape";
pub const APP_NAME: &str = "dayscape";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FitMode {
    #[default]
    Zoom,
    Scaled,
    Stretched,
    Centered,
    Spanned,
}

impl FitMode {
    pub const ALL: &'static [FitMode] = &[
        FitMode::Zoom,
        FitMode::Scaled,
        FitMode::Stretched,
        FitMode::Centered,
        FitMode::Spanned,
    ];

    pub fn as_gnome_str(self) -> &'static str {
        match self {
            FitMode::Zoom => "zoom",
            FitMode::Scaled => "scaled",
            FitMode::Stretched => "stretched",
            FitMode::Centered => "centered",
            FitMode::Spanned => "spanned",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            FitMode::Zoom => "Zoom (Fill)",
            FitMode::Scaled => "Scaled (Fit)",
            FitMode::Stretched => "Stretched",
            FitMode::Centered => "Centered",
            FitMode::Spanned => "Spanned",
        }
    }
}

pub const SUPPORTED_MARKETS: &[(&str, &str)] = &[
    ("en-US", "United States (en-US)"),
    ("en-GB", "United Kingdom (en-GB)"),
    ("en-CA", "Canada (en-CA)"),
    ("en-AU", "Australia (en-AU)"),
    ("de-DE", "Germany (de-DE)"),
    ("fr-FR", "France (fr-FR)"),
    ("es-ES", "Spain (es-ES)"),
    ("it-IT", "Italy (it-IT)"),
    ("ja-JP", "Japan (ja-JP)"),
    ("zh-CN", "China (zh-CN)"),
    ("pt-BR", "Brazil (pt-BR)"),
    ("ko-KR", "South Korea (ko-KR)"),
    ("nl-NL", "Netherlands (nl-NL)"),
    ("pl-PL", "Poland (pl-PL)"),
    ("sv-SE", "Sweden (sv-SE)"),
    ("he-IL", "Israel (he-IL)"),
    ("en-IN", "India (en-IN)"),
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub market: String,
    pub daily_refresh: bool,
    pub refresh_check_minutes: u64,
    pub fit_mode: FitMode,
    pub set_lock_screen: bool,
    pub max_cached_wallpapers: usize,
    pub last_applied_date: Option<String>,
    pub last_applied_id: Option<String>,
    pub last_auto_applied_id: Option<String>,
    pub last_applied_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            market: "en-US".to_string(),
            daily_refresh: true,
            refresh_check_minutes: 60,
            fit_mode: FitMode::Zoom,
            set_lock_screen: false,
            max_cached_wallpapers: 30,
            last_applied_date: None,
            last_applied_id: None,
            last_auto_applied_id: None,
            last_applied_path: None,
        }
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join(APP_NAME)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join(APP_NAME)
}

pub fn wallpapers_dir() -> PathBuf {
    data_dir().join("wallpapers")
}

pub fn thumbs_dir() -> PathBuf {
    data_dir().join("thumbs")
}

pub fn library_index_path() -> PathBuf {
    data_dir().join("library.json")
}

pub fn current_euid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata("/proc/self").ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(anyhow!("refusing symlinked directory {}", path.display()));
            }
            if !meta.is_dir() {
                return Err(anyhow!("expected directory at {}", path.display()));
            }
            if let Some(euid) = current_euid()
                && meta.uid() != euid
            {
                return Err(anyhow!(
                    "refusing directory owned by uid {} (expected {euid}): {}",
                    meta.uid(),
                    path.display()
                ));
            }
        } else {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .with_context(|| format!("create private dir {}", path.display()))?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
        let verified = fs::symlink_metadata(path)
            .with_context(|| format!("verify private dir {}", path.display()))?;
        if verified.file_type().is_symlink() || !verified.is_dir() {
            return Err(anyhow!("refusing non-directory at {}", path.display()));
        }
        if let Some(euid) = current_euid()
            && verified.uid() != euid
        {
            return Err(anyhow!(
                "refusing directory owned by uid {} (expected {euid}): {}",
                verified.uid(),
                path.display()
            ));
        }
        if verified.mode() & 0o777 != 0o700 {
            return Err(anyhow!("failed to enforce 0700 mode on {}", path.display()));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).with_context(|| format!("create dir {}", path.display()))
    }
}

pub fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Result<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(anyhow!("refusing symlinked file {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(anyhow!("refusing non-regular file {}", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(anyhow!(
            "file {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let opened_meta = file
        .metadata()
        .with_context(|| format!("fstat {}", path.display()))?;
    if !opened_meta.file_type().is_file() {
        return Err(anyhow!("refusing non-regular file {}", path.display()));
    }
    let mut out = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut out)
        .with_context(|| format!("read {}", path.display()))?;
    if out.len() as u64 > max_bytes {
        return Err(anyhow!(
            "file {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(Some(out))
}

pub fn is_valid_market_code(s: &str) -> bool {
    let len = s.len();
    if !(2..=16).contains(&len) || !s.is_ascii() {
        return false;
    }
    let mut parts = s.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

pub fn resolve_trusted_sibling_exe(name: &str) -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let candidate = cur.parent()?.join(name);
    let meta = fs::metadata(&candidate).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        if mode & 0o111 == 0 || mode & 0o002 != 0 {
            return None;
        }
        if let Some(euid) = current_euid()
            && meta.uid() != euid
            && meta.uid() != 0
        {
            return None;
        }
    }
    Some(candidate)
}

pub fn ensure_app_dirs() -> Result<()> {
    ensure_private_dir(&config_dir()).context("create config directory")?;
    ensure_private_dir(&data_dir()).context("create data directory")?;
    ensure_private_dir(&wallpapers_dir()).context("create wallpapers directory")?;
    ensure_private_dir(&thumbs_dir()).context("create thumbnails directory")?;
    Ok(())
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let Some(raw) = read_bounded_regular_file(path, MAX_CONFIG_BYTES)? else {
            return Ok(Self::default());
        };
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parse TOML config at {}", path.display()))?;
        cfg.refresh_check_minutes = cfg.refresh_check_minutes.clamp(5, 1440);
        cfg.max_cached_wallpapers = cfg.max_cached_wallpapers.clamp(1, 500);
        let trimmed_market = cfg.market.trim().to_string();
        if is_valid_market_code(&trimmed_market) {
            cfg.market = trimmed_market;
        } else {
            cfg.market = "en-US".to_string();
        }
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && parent != Path::new(".")
        {
            ensure_private_dir(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
        let encoded = toml::to_string_pretty(self).context("serialize config to TOML")?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let seq = CFG_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".config.{}.{seq}.toml.tmp", std::process::id()));

        let write_res = (|| -> Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp_path)
                .with_context(|| format!("create temp config {}", tmp_path.display()))?;
            file.write_all(encoded.as_bytes())
                .with_context(|| format!("write temp config {}", tmp_path.display()))?;
            file.sync_data()
                .with_context(|| format!("sync temp config {}", tmp_path.display()))?;
            drop(file);
            fs::rename(&tmp_path, path)
                .with_context(|| format!("rename config to {}", path.display()))?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_res
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!(
                "dayscape_cfg_test_{}_{}",
                std::process::id(),
                nanos
            ))
            .join(name)
    }

    #[test]
    fn defaults_match_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.market, "en-US");
        assert!(cfg.daily_refresh);
        assert_eq!(cfg.refresh_check_minutes, 60);
        assert_eq!(cfg.fit_mode, FitMode::Zoom);
        assert!(!cfg.set_lock_screen);
        assert_eq!(cfg.max_cached_wallpapers, 30);
        assert!(cfg.last_applied_id.is_none());
        assert!(cfg.last_auto_applied_id.is_none());
    }

    #[test]
    fn fit_mode_gnome_strings() {
        assert_eq!(FitMode::Zoom.as_gnome_str(), "zoom");
        assert_eq!(FitMode::Scaled.as_gnome_str(), "scaled");
        assert_eq!(FitMode::Stretched.as_gnome_str(), "stretched");
        assert_eq!(FitMode::Centered.as_gnome_str(), "centered");
        assert_eq!(FitMode::Spanned.as_gnome_str(), "spanned");
    }

    #[test]
    fn toml_round_trip() {
        let path = temp_test_path("config.toml");
        let cfg = Config {
            market: "ja-JP".to_string(),
            daily_refresh: false,
            refresh_check_minutes: 120,
            fit_mode: FitMode::Scaled,
            set_lock_screen: true,
            max_cached_wallpapers: 45,
            last_applied_date: Some("20261215".to_string()),
            last_applied_id: Some("bing_20261215_BlackForest".to_string()),
            last_auto_applied_id: Some("bing_20261215_BlackForest".to_string()),
            last_applied_path: Some(PathBuf::from("/tmp/test.jpg")),
        };
        cfg.save_to(&path).expect("save config");
        let loaded = Config::load_from(&path).expect("load config");
        assert_eq!(cfg, loaded);

        // Legacy config with removed fields (show_notifications, theme, last_applied_theme)
        // and without last_auto_applied_id loads cleanly.
        fs::write(
            &path,
            "market = \"en-GB\"\ntheme = \"space\"\nlast_applied_theme = \"space\"\nshow_notifications = true\nlast_applied_id = \"legacy_id\"\n",
        )
        .unwrap();
        let legacy = Config::load_from(&path).expect("load legacy");
        assert_eq!(legacy.market, "en-GB");
        assert_eq!(legacy.last_applied_id.as_deref(), Some("legacy_id"));
        assert!(legacy.last_auto_applied_id.is_none());

        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn load_clamps_out_of_range_values() {
        let path = temp_test_path("clamp.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "refresh_check_minutes = 0\nmax_cached_wallpapers = 99999\n",
        )
        .unwrap();
        let cfg = Config::load_from(&path).expect("load clamped");
        assert_eq!(cfg.refresh_check_minutes, 5);
        assert_eq!(cfg.max_cached_wallpapers, 500);

        fs::write(
            &path,
            "refresh_check_minutes = 99999\nmax_cached_wallpapers = 0\n",
        )
        .unwrap();
        let cfg2 = Config::load_from(&path).expect("load clamped upper/lower");
        assert_eq!(cfg2.refresh_check_minutes, 1440);
        assert_eq!(cfg2.max_cached_wallpapers, 1);

        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_sets_0700_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_test_path("priv");
        let target = base.join("secure");
        ensure_private_dir(&target).expect("create private dir");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_bounded_regular_file_rejects_oversize_and_symlinks() {
        let base = temp_test_path("bounded");
        fs::create_dir_all(&base).unwrap();
        let small = base.join("small.toml");
        fs::write(&small, "market = \"en-GB\"\n").unwrap();
        assert_eq!(
            read_bounded_regular_file(&small, 64).unwrap().as_deref(),
            Some("market = \"en-GB\"\n")
        );
        assert!(
            read_bounded_regular_file(&base.join("missing.toml"), 64)
                .unwrap()
                .is_none()
        );

        let big = base.join("big.toml");
        fs::write(&big, "x".repeat(128)).unwrap();
        assert!(read_bounded_regular_file(&big, 64).is_err());

        #[cfg(unix)]
        {
            let link = base.join("link.toml");
            std::os::unix::fs::symlink(&small, &link).unwrap();
            assert!(read_bounded_regular_file(&link, 64).is_err());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn market_code_validation_and_config_fallback() {
        assert!(is_valid_market_code("en-US"));
        assert!(is_valid_market_code("ja-JP"));
        assert!(is_valid_market_code("zh-Hans-CN"));
        assert!(is_valid_market_code("en"));
        assert!(!is_valid_market_code(""));
        assert!(!is_valid_market_code("e"));
        assert!(!is_valid_market_code("en-US&idx=0"));
        assert!(!is_valid_market_code("en-US\n"));
        assert!(!is_valid_market_code("en--US"));
        assert!(!is_valid_market_code("123-US"));
        assert!(!is_valid_market_code("en-US-too-long-code"));

        let path = temp_test_path("bad_market.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "market = \"en-US&evil=1\"\n").unwrap();
        let cfg = Config::load_from(&path).expect("load with bad market");
        assert_eq!(cfg.market, "en-US");

        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
