use crate::config::{APP_ID, APP_NAME, FitMode};
use anyhow::{Context, Result, anyhow};
#[cfg(feature = "gui")]
use gtk4::gio;
#[cfg(feature = "gui")]
use gtk4::gio::prelude::SettingsExt;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static WP_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static WAYLAND_BG_CHILD: Mutex<Option<Child>> = Mutex::new(None);
const CMD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopEnv {
    Gnome,
    Kde,
    Xfce,
    Cinnamon,
    Mate,
    Cosmic,
    Lxqt,
    Lxde,
    Deepin,
    Hyprland,
    Sway,
    GenericWayland,
    GenericX11,
}

impl DesktopEnv {
    pub fn label(self) -> &'static str {
        match self {
            DesktopEnv::Gnome => "GNOME",
            DesktopEnv::Kde => "KDE Plasma",
            DesktopEnv::Xfce => "XFCE",
            DesktopEnv::Cinnamon => "Cinnamon",
            DesktopEnv::Mate => "MATE",
            DesktopEnv::Cosmic => "COSMIC",
            DesktopEnv::Lxqt => "LXQt",
            DesktopEnv::Lxde => "LXDE",
            DesktopEnv::Deepin => "Deepin",
            DesktopEnv::Hyprland => "Hyprland",
            DesktopEnv::Sway => "Sway",
            DesktopEnv::GenericWayland => "Wayland",
            DesktopEnv::GenericX11 => "Generic X11",
        }
    }
}

pub fn detect_desktop_env() -> DesktopEnv {
    let xdg = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let session = env::var("DESKTOP_SESSION").unwrap_or_default();
    let has_hyprland = env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
    let has_sway = env::var_os("SWAYSOCK").is_some();
    let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some()
        || env::var("XDG_SESSION_TYPE")
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false);
    detect_desktop_env_from(&xdg, &session, has_hyprland, has_sway, has_wayland)
}

pub fn detect_desktop_env_from(
    xdg: &str,
    session: &str,
    has_hyprland: bool,
    has_sway: bool,
    has_wayland: bool,
) -> DesktopEnv {
    let combined = format!("{} {}", xdg.to_lowercase(), session.to_lowercase());

    if combined.contains("gnome")
        || combined.contains("unity")
        || combined.contains("pantheon")
        || combined.contains("budgie")
    {
        DesktopEnv::Gnome
    } else if combined.contains("kde") || combined.contains("plasma") {
        DesktopEnv::Kde
    } else if combined.contains("xfce") {
        DesktopEnv::Xfce
    } else if combined.contains("cinnamon") || combined.contains("x-cinnamon") {
        DesktopEnv::Cinnamon
    } else if combined.contains("mate") {
        DesktopEnv::Mate
    } else if combined.contains("cosmic") {
        DesktopEnv::Cosmic
    } else if combined.contains("lxqt") {
        DesktopEnv::Lxqt
    } else if combined.contains("lxde") {
        DesktopEnv::Lxde
    } else if combined.contains("deepin") || combined.contains("dde") {
        DesktopEnv::Deepin
    } else if combined.contains("hyprland") || has_hyprland {
        DesktopEnv::Hyprland
    } else if combined.contains("sway") || has_sway {
        DesktopEnv::Sway
    } else if combined.contains("niri")
        || combined.contains("river")
        || combined.contains("wayfire")
        || combined.contains("labwc")
        || combined.contains("weston")
        || has_wayland
    {
        DesktopEnv::GenericWayland
    } else {
        DesktopEnv::GenericX11
    }
}

pub fn parse_os_release_pretty_name(content: &str) -> Option<String> {
    let mut name_fallback = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("PRETTY_NAME=") {
            let unquoted = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("NAME=") {
            let unquoted = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !unquoted.is_empty() {
                name_fallback = Some(unquoted.to_string());
            }
        }
    }
    name_fallback
}

pub fn detect_distro_name() -> String {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(content) = fs::read_to_string(path)
            && let Some(name) = parse_os_release_pretty_name(&content)
        {
            return name;
        }
    }
    "Linux".to_string()
}

pub fn detect_session_type() -> &'static str {
    let st = env::var("XDG_SESSION_TYPE").unwrap_or_default();
    if st.eq_ignore_ascii_case("wayland") || env::var_os("WAYLAND_DISPLAY").is_some() {
        "Wayland"
    } else if st.eq_ignore_ascii_case("x11") || env::var_os("DISPLAY").is_some() {
        "X11"
    } else {
        "Headless/Unknown"
    }
}

pub fn path_to_file_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let mut uri = String::from("file://");
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                uri.push(*byte as char)
            }
            _ => uri.push_str(&format!("%{:02X}", byte)),
        }
    }
    uri
}

/// Applies the wallpaper without touching GLib/GIO (suitable for the pure-Rust tray daemon).
pub fn apply_wallpaper_headless(path: &Path, fit: FitMode, set_lock_screen: bool) -> Result<()> {
    if !path.is_file() {
        return Err(anyhow!("wallpaper file does not exist: {}", path.display()));
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = path_to_file_uri(&abs);
    let de = detect_desktop_env();
    apply_wallpaper_for_de(de, &abs, &uri, fit, set_lock_screen, false)
}

pub fn apply_wallpaper(path: &Path, fit: FitMode, set_lock_screen: bool) -> Result<()> {
    if !path.is_file() {
        return Err(anyhow!("wallpaper file does not exist: {}", path.display()));
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = path_to_file_uri(&abs);
    let de = detect_desktop_env();
    apply_wallpaper_for_de(de, &abs, &uri, fit, set_lock_screen, cfg!(feature = "gui"))
}

fn apply_wallpaper_for_de(
    de: DesktopEnv,
    abs: &Path,
    uri: &str,
    fit: FitMode,
    set_lock_screen: bool,
    prefer_gio: bool,
) -> Result<()> {
    match de {
        DesktopEnv::Gnome => {
            #[cfg(feature = "gui")]
            if prefer_gio && let Some(Ok(())) = apply_gnome_gio(uri, fit, set_lock_screen) {
                return Ok(());
            }
            #[cfg(not(feature = "gui"))]
            let _ = prefer_gio;
            apply_gnome_cli(uri, fit, set_lock_screen)
        }
        DesktopEnv::Kde => apply_kde(abs),
        DesktopEnv::Xfce => apply_xfce(abs, fit),
        DesktopEnv::Cinnamon => apply_cinnamon(uri, fit),
        DesktopEnv::Mate => apply_mate(abs, fit),
        DesktopEnv::Cosmic => apply_cosmic(abs, fit),
        DesktopEnv::Lxqt => apply_lxqt(abs, fit),
        DesktopEnv::Lxde => apply_lxde(abs, fit),
        DesktopEnv::Deepin => apply_deepin(abs, uri, fit),
        DesktopEnv::Hyprland | DesktopEnv::Sway | DesktopEnv::GenericWayland => {
            apply_wayland_compositor(abs, fit, de)
        }
        DesktopEnv::GenericX11 => apply_generic_x11(abs, fit),
    }
}

fn run_cmd_with_timeout(
    program: &str,
    args: &[&str],
    capture_stdout: bool,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("execute `{program}`"))?;

    let mut stdout_buf = Vec::new();
    let stdout_handle = if capture_stdout {
        child.stdout.take().and_then(|stdout| {
            thread::Builder::new()
                .name("cmd-stdout".to_string())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let mut buf = Vec::new();
                    let _ = stdout.take(512 * 1024).read_to_end(&mut buf);
                    buf
                })
                .ok()
        })
    } else {
        None
    };

    let stderr_handle = child.stderr.take().and_then(|stderr| {
        thread::Builder::new()
            .name("cmd-stderr".to_string())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.take(4096).read_to_end(&mut buf);
                buf
            })
            .ok()
    });

    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 5u64;
    let status = loop {
        match child
            .try_wait()
            .with_context(|| format!("wait for `{program}`"))?
        {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(anyhow!(
                        "`{program}` timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(sleep_ms));
                sleep_ms = (sleep_ms * 2).min(50);
            }
        }
    };

    if let Some(h) = stdout_handle
        && let Ok(buf) = h.join()
    {
        stdout_buf = buf;
    }

    let stderr_buf = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        return Err(anyhow!(
            "`{program} {}` exited with {status}: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(stdout_buf)
}

fn run_cmd(program: &str, args: &[&str]) -> Result<()> {
    let _ = run_cmd_with_timeout(program, args, false, CMD_TIMEOUT)?;
    Ok(())
}

#[cfg(feature = "gui")]
fn apply_gnome_gio(uri: &str, fit: FitMode, set_lock_screen: bool) -> Option<Result<()>> {
    let source = gio::SettingsSchemaSource::default()?;
    let bg_schema = source.lookup("org.gnome.desktop.background", true)?;
    let res = (|| -> Result<()> {
        let bg = gio::Settings::new("org.gnome.desktop.background");
        bg.delay();
        bg.set_string("picture-uri", uri)
            .context("set GNOME picture-uri")?;
        if bg_schema.has_key("picture-uri-dark") {
            let _ = bg.set_string("picture-uri-dark", uri);
        }
        let fit_str = fit.as_gnome_str();
        if bg.string("picture-options").as_str() != fit_str {
            bg.set_string("picture-options", fit_str)
                .context("set GNOME picture-options")?;
        }
        bg.apply();
        if set_lock_screen
            && let Some(ss_schema) = source.lookup("org.gnome.desktop.screensaver", true)
            && ss_schema.has_key("picture-uri")
        {
            let ss = gio::Settings::new("org.gnome.desktop.screensaver");
            let _ = ss.set_string("picture-uri", uri);
        }
        gio::Settings::sync();
        Ok(())
    })();
    Some(res)
}

fn apply_gnome_cli(uri: &str, fit: FitMode, set_lock_screen: bool) -> Result<()> {
    run_cmd(
        "gsettings",
        &["set", "org.gnome.desktop.background", "picture-uri", uri],
    )?;
    // Best-effort: older GNOME / Budgie / Pantheon / RHEL releases may lack picture-uri-dark.
    let _ = run_cmd(
        "gsettings",
        &[
            "set",
            "org.gnome.desktop.background",
            "picture-uri-dark",
            uri,
        ],
    );
    run_cmd(
        "gsettings",
        &[
            "set",
            "org.gnome.desktop.background",
            "picture-options",
            fit.as_gnome_str(),
        ],
    )?;
    if set_lock_screen {
        let _ = run_cmd(
            "gsettings",
            &["set", "org.gnome.desktop.screensaver", "picture-uri", uri],
        );
    }
    Ok(())
}

fn apply_cinnamon(uri: &str, fit: FitMode) -> Result<()> {
    run_cmd(
        "gsettings",
        &["set", "org.cinnamon.desktop.background", "picture-uri", uri],
    )?;
    run_cmd(
        "gsettings",
        &[
            "set",
            "org.cinnamon.desktop.background",
            "picture-options",
            fit.as_gnome_str(),
        ],
    )
}

fn apply_mate(path: &Path, fit: FitMode) -> Result<()> {
    let p = path.to_string_lossy();
    run_cmd(
        "gsettings",
        &["set", "org.mate.background", "picture-filename", p.as_ref()],
    )?;
    run_cmd(
        "gsettings",
        &[
            "set",
            "org.mate.background",
            "picture-options",
            fit.as_gnome_str(),
        ],
    )
}

pub fn format_kde_wallpaper_script(path: &Path) -> String {
    let uri = path_to_file_uri(path);
    format!(
        "var allDesktops = desktops(); for (var i = 0; i < allDesktops.length; i++) {{ var d = allDesktops[i]; d.wallpaperPlugin = 'org.kde.image'; d.currentConfigGroup = Array('Wallpaper', 'org.kde.image', 'General'); d.writeConfig('Image', '{uri}'); }}"
    )
}

fn apply_kde(path: &Path) -> Result<()> {
    let p = path.to_string_lossy();
    if run_cmd("plasma-apply-wallpaperimage", &[p.as_ref()]).is_ok() {
        return Ok(());
    }
    let script = format_kde_wallpaper_script(path);
    for bin in ["qdbus6", "qdbus-qt6", "qdbus-qt5", "qdbus"] {
        if run_cmd(
            bin,
            &[
                "org.kde.plasmashell",
                "/PlasmaShell",
                "org.kde.PlasmaShell.evaluateScript",
                &script,
            ],
        )
        .is_ok()
        {
            return Ok(());
        }
    }
    Err(anyhow!(
        "failed to set KDE wallpaper via plasma-apply-wallpaperimage or qdbus"
    ))
}

pub fn xfce_image_style(fit: FitMode) -> &'static str {
    match fit {
        FitMode::Zoom => "5",
        FitMode::Scaled => "4",
        FitMode::Stretched => "3",
        FitMode::Centered => "1",
        FitMode::Spanned => "6",
    }
}

fn apply_xfce(path: &Path, fit: FitMode) -> Result<()> {
    let p = path.to_string_lossy();
    let stdout = run_cmd_with_timeout(
        "xfconf-query",
        &["-c", "xfce4-desktop", "-l"],
        true,
        CMD_TIMEOUT,
    )
    .context("list xfce4-desktop properties")?;
    let props = String::from_utf8_lossy(&stdout);
    let style = xfce_image_style(fit);
    let mut set_any = false;
    for prop in props.lines() {
        let prop = prop.trim();
        if let Some(prefix) = prop.strip_suffix("/last-image") {
            run_cmd(
                "xfconf-query",
                &["-c", "xfce4-desktop", "-p", prop, "-s", p.as_ref()],
            )?;
            let style_prop = format!("{prefix}/image-style");
            let _ = run_cmd(
                "xfconf-query",
                &["-c", "xfce4-desktop", "-p", &style_prop, "-s", style],
            );
            set_any = true;
        }
    }
    if !set_any {
        return Err(anyhow!("no xfce4-desktop /last-image properties found"));
    }
    Ok(())
}

pub fn format_cosmic_bg_config(path: &Path, fit: FitMode) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let scaling = match fit {
        FitMode::Zoom | FitMode::Spanned | FitMode::Centered => "Zoom",
        FitMode::Scaled => "Fit((0.0, 0.0, 0.0))",
        FitMode::Stretched => "Stretch",
    };
    format!(
        "(\n    output: \"all\",\n    source: Path(\"{escaped}\"),\n    filter_by_theme: false,\n    rotation_frequency: 300,\n    filter_method: Lanczos,\n    scaling_mode: {scaling},\n    sampling_method: Alphanumeric,\n)\n"
    )
}

fn write_atomic_file_with_mode(path: &Path, contents: &str, mode: u32) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && parent != Path::new(".")
    {
        if mode == 0o600 {
            crate::config::ensure_private_dir(parent)
                .with_context(|| format!("create private parent dir {}", parent.display()))?;
        } else {
            fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = WP_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("create temp file {}", tmp.display()))?;
        file.write_all(contents.as_bytes())
            .with_context(|| format!("write temp file {}", tmp.display()))?;
        file.sync_data()
            .with_context(|| format!("sync temp file {}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn apply_cosmic(path: &Path, fit: FitMode) -> Result<()> {
    let cfg_path = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("cosmic/com.system76.CosmicBackground/v1/all");
    let ron = format_cosmic_bg_config(path, fit);
    if write_atomic_file_with_mode(&cfg_path, &ron, 0o600).is_ok() {
        return Ok(());
    }
    apply_wayland_compositor(path, fit, DesktopEnv::Cosmic)
}

fn apply_lxqt(path: &Path, fit: FitMode) -> Result<()> {
    let p = path.to_string_lossy();
    let mode = match fit {
        FitMode::Zoom | FitMode::Spanned => "zoom",
        FitMode::Scaled => "fit",
        FitMode::Stretched => "stretch",
        FitMode::Centered => "center",
    };
    if run_cmd(
        "pcmanfm-qt",
        &["--set-wallpaper", p.as_ref(), "--wallpaper-mode", mode],
    )
    .is_ok()
    {
        return Ok(());
    }
    apply_generic_x11(path, fit)
}

fn apply_lxde(path: &Path, fit: FitMode) -> Result<()> {
    let p = path.to_string_lossy();
    let mode = match fit {
        FitMode::Zoom => "crop",
        FitMode::Scaled => "fit",
        FitMode::Stretched => "stretch",
        FitMode::Centered => "center",
        FitMode::Spanned => "screen",
    };
    if run_cmd(
        "pcmanfm",
        &["--set-wallpaper", p.as_ref(), "--wallpaper-mode", mode],
    )
    .is_ok()
    {
        return Ok(());
    }
    apply_generic_x11(path, fit)
}

fn apply_deepin(path: &Path, uri: &str, fit: FitMode) -> Result<()> {
    if run_cmd(
        "gsettings",
        &[
            "set",
            "com.deepin.wrap.gnome.desktop.background",
            "picture-uri",
            uri,
        ],
    )
    .is_ok()
    {
        return Ok(());
    }
    let p = path.to_string_lossy();
    for bin in ["qdbus6", "qdbus"] {
        if run_cmd(
            bin,
            &[
                "com.deepin.daemon.Appearance",
                "/com/deepin/daemon/Appearance",
                "com.deepin.daemon.Appearance.SetMonitorBackground",
                "",
                p.as_ref(),
            ],
        )
        .is_ok()
        {
            return Ok(());
        }
    }
    apply_generic_x11(path, fit)
}

fn apply_wayland_compositor(path: &Path, fit: FitMode, de: DesktopEnv) -> Result<()> {
    let p = path.to_string_lossy();
    let swww_resize = match fit {
        FitMode::Zoom | FitMode::Spanned => "crop",
        FitMode::Scaled => "fit",
        FitMode::Stretched | FitMode::Centered => "no",
    };
    for daemon in ["swww", "awww"] {
        if run_cmd(daemon, &["img", p.as_ref(), "--resize", swww_resize]).is_ok() {
            return Ok(());
        }
    }
    if de == DesktopEnv::Hyprland && !p.contains(',') {
        let preload = format!(",{p}");
        if run_cmd("hyprctl", &["hyprpaper", "preload", p.as_ref()]).is_ok()
            && run_cmd("hyprctl", &["hyprpaper", "wallpaper", &preload]).is_ok()
        {
            let _ = run_cmd("hyprctl", &["hyprpaper", "unload", "unused"]);
            return Ok(());
        }
    } else if de == DesktopEnv::Sway {
        let sway_mode = match fit {
            FitMode::Zoom | FitMode::Spanned => "fill",
            FitMode::Scaled => "fit",
            FitMode::Stretched => "stretch",
            FitMode::Centered => "center",
        };
        if run_cmd("swaymsg", &["output", "*", "bg", p.as_ref(), sway_mode]).is_ok() {
            return Ok(());
        }
    }
    let mut wbg_cmd = Command::new("wbg");
    wbg_cmd.arg(p.as_ref());
    if spawn_wayland_bg_daemon(wbg_cmd) {
        return Ok(());
    }
    let swaybg_mode = match fit {
        FitMode::Zoom | FitMode::Spanned => "fill",
        FitMode::Scaled => "fit",
        FitMode::Stretched => "stretch",
        FitMode::Centered => "center",
    };
    let mut swaybg_cmd = Command::new("swaybg");
    swaybg_cmd.args(["-i", p.as_ref(), "-m", swaybg_mode]);
    if spawn_wayland_bg_daemon(swaybg_cmd) {
        return Ok(());
    }
    Err(anyhow!(
        "no Wayland wallpaper backend succeeded; install one of: swww, awww, swaybg, hyprpaper, or wbg"
    ))
}

fn spawn_wayland_bg_daemon(mut cmd: Command) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    thread::sleep(Duration::from_millis(80));
    match child.try_wait() {
        Ok(None) => {
            let mut slot = match WAYLAND_BG_CHILD.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(mut prev) = slot.replace(child) {
                let _ = prev.kill();
                let _ = prev.wait();
            }
            true
        }
        _ => false,
    }
}

fn apply_generic_x11(path: &Path, fit: FitMode) -> Result<()> {
    let p = path.to_string_lossy();
    let feh_flag = match fit {
        FitMode::Zoom | FitMode::Spanned => "--bg-fill",
        FitMode::Scaled => "--bg-max",
        FitMode::Stretched => "--bg-scale",
        FitMode::Centered => "--bg-center",
    };
    if run_cmd("feh", &[feh_flag, p.as_ref()]).is_ok() {
        return Ok(());
    }
    let nitrogen_flag = match fit {
        FitMode::Scaled => "--set-scaled",
        FitMode::Centered => "--set-centered",
        _ => "--set-zoom-fill",
    };
    if run_cmd("nitrogen", &[nitrogen_flag, p.as_ref()]).is_ok() {
        return Ok(());
    }
    let xwp_flag = match fit {
        FitMode::Zoom | FitMode::Spanned => "--zoom",
        FitMode::Scaled => "--maximize",
        FitMode::Stretched => "--stretch",
        FitMode::Centered => "--center",
    };
    if run_cmd("xwallpaper", &[xwp_flag, p.as_ref()]).is_ok() {
        return Ok(());
    }
    let hset_flag = match fit {
        FitMode::Zoom | FitMode::Spanned => "-cover",
        FitMode::Scaled => "-full",
        FitMode::Stretched => "-fill",
        FitMode::Centered => "-center",
    };
    if run_cmd("hsetroot", &[hset_flag, p.as_ref()]).is_ok() {
        return Ok(());
    }
    Err(anyhow!(
        "no X11 wallpaper tool succeeded; install one of: feh, nitrogen, xwallpaper, or hsetroot"
    ))
}

fn spawn_and_reap(mut cmd: Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        let _ = thread::Builder::new()
            .name("xdg-reaper".to_string())
            .stack_size(128 * 1024)
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

pub fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed != url
        || url.contains('\\')
        || url
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let Ok((host, port)) = crate::api::parse_authority_host_port(authority) else {
        return false;
    };
    if let Some(p) = port
        && p != 443
    {
        return false;
    }
    host == "bing.com" || host.ends_with(".bing.com")
}

pub fn open_url(url: &str) {
    if !is_safe_http_url(url) {
        return;
    }
    let mut cmd = Command::new("xdg-open");
    cmd.arg(url);
    spawn_and_reap(cmd);
}

pub fn open_folder(path: &Path) {
    let Ok(canon) = fs::canonicalize(path) else {
        return;
    };
    if !canon.is_dir() {
        return;
    }
    let mut cmd = Command::new("xdg-open");
    cmd.arg(canon);
    spawn_and_reap(cmd);
}

pub fn autostart_desktop_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("autostart")
        .join(format!("{APP_NAME}.desktop"))
}

pub fn is_autostart_enabled() -> bool {
    autostart_desktop_path().is_file()
}

pub fn format_desktop_entry(exec_cmd: &str, autostart: bool) -> String {
    let startup_notify = if autostart { "false" } else { "true" };
    let mut entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Dayscape\n\
         Comment=Daily desktop wallpapers for Linux\n\
         Exec={exec_cmd}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Utility;DesktopSettings;GTK;\n\
         StartupNotify={startup_notify}\n\
         StartupWMClass={APP_ID}\n"
    );
    if autostart {
        entry.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    entry
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_desktop_path();
    if !enabled {
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("remove autostart file {}", path.display()))?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create autostart dir {}", parent.display()))?;
    }
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(APP_NAME));
    let exec_cmd = format!("{} --minimized", shell_quote_exec(&exe));
    let content = format_desktop_entry(&exec_cmd, true);
    write_atomic_file_with_mode(&path, &content, 0o644)
        .with_context(|| format!("write autostart file {}", path.display()))?;
    Ok(())
}

pub fn install_desktop_integration() -> Result<(PathBuf, PathBuf)> {
    let data = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".local/share"));
    let apps_dir = data.join("applications");
    let hicolor_dir = data.join("icons/hicolor");
    let icons_dir = hicolor_dir.join("scalable/apps");
    fs::create_dir_all(&apps_dir).context("create applications dir")?;
    fs::create_dir_all(&icons_dir).context("create icons dir")?;

    let icon_path = icons_dir.join(format!("{APP_ID}.svg"));
    write_atomic_file_with_mode(&icon_path, DAYSCAPE_SVG, 0o644)
        .with_context(|| format!("write icon {}", icon_path.display()))?;
    let legacy_icon_path = icons_dir.join(format!("{APP_NAME}.svg"));
    write_atomic_file_with_mode(&legacy_icon_path, DAYSCAPE_SVG, 0o644)
        .with_context(|| format!("write legacy icon {}", legacy_icon_path.display()))?;

    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(APP_NAME));
    let exec_cmd = shell_quote_exec(&exe);
    let desktop_path = apps_dir.join(format!("{APP_ID}.desktop"));
    write_atomic_file_with_mode(
        &desktop_path,
        &format_desktop_entry(&exec_cmd, false),
        0o644,
    )
    .with_context(|| format!("write desktop file {}", desktop_path.display()))?;

    let legacy_desktop_path = apps_dir.join(format!("{APP_NAME}.desktop"));
    if legacy_desktop_path.exists() {
        let _ = fs::remove_file(&legacy_desktop_path);
    }

    if hicolor_dir.join("icon-theme.cache").exists() {
        let hicolor_str = hicolor_dir.to_string_lossy();
        let _ = run_cmd("gtk-update-icon-cache", &["-f", "-q", "-t", &hicolor_str]);
    }
    let apps_str = apps_dir.to_string_lossy();
    let _ = run_cmd("update-desktop-database", &[&apps_str]);

    Ok((desktop_path, icon_path))
}

pub fn shell_quote_exec(path: &Path) -> String {
    let cleaned: String = path
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let s = cleaned.replace('%', "%%");
    let needs_quoting = s.is_empty()
        || s.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '\\'
                        | '`'
                        | '$'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                )
        });
    if !needs_quoting {
        return s;
    }
    let mut out = String::with_capacity(s.len() + 4);
    out.push('"');
    for ch in s.chars() {
        if matches!(ch, '\\' | '"' | '`' | '$') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

const DAYSCAPE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
  <defs>
    <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#0284c7"/>
      <stop offset="65%" stop-color="#0ea5e9"/>
      <stop offset="100%" stop-color="#14b8a6"/>
    </linearGradient>
    <radialGradient id="sun" cx="50%" cy="50%" r="50%">
      <stop offset="0%" stop-color="#fef08a"/>
      <stop offset="100%" stop-color="#fde047"/>
    </radialGradient>
    <clipPath id="tile">
      <rect x="4" y="4" width="56" height="56" rx="14"/>
    </clipPath>
  </defs>
  <g clip-path="url(#tile)">
    <rect x="4" y="4" width="56" height="56" fill="url(#sky)"/>
    <circle cx="43" cy="21" r="7.5" fill="url(#sun)"/>
    <path d="M4 44 L24 27 L41 42 L51 34 L60 42 V60 H4 Z" fill="#0f766e"/>
    <path d="M4 49 L18 37 L35 50 L48 39 L60 50 V60 H4 Z" fill="#0f172a"/>
  </g>
</svg>
"##;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_encodes_spaces_and_unicode() {
        let p = Path::new("/tmp/My Wallpapers/café photo.jpg");
        assert_eq!(
            path_to_file_uri(p),
            "file:///tmp/My%20Wallpapers/caf%C3%A9%20photo.jpg"
        );
    }

    #[test]
    fn desktop_entry_contains_expected_fields() {
        let autostart_entry = format_desktop_entry("/usr/local/bin/dayscape --minimized", true);
        assert!(autostart_entry.contains("Name=Dayscape"));
        assert!(autostart_entry.contains("Exec=/usr/local/bin/dayscape --minimized"));
        assert!(autostart_entry.contains(&format!("Icon={APP_ID}")));
        assert!(autostart_entry.contains(&format!("StartupWMClass={APP_ID}")));
        assert!(autostart_entry.contains("StartupNotify=false"));
        assert!(autostart_entry.contains("X-GNOME-Autostart-enabled=true"));

        let launcher_entry = format_desktop_entry("/usr/local/bin/dayscape", false);
        assert!(launcher_entry.contains("StartupNotify=true"));
        assert!(launcher_entry.contains(&format!("StartupWMClass={APP_ID}")));
        assert!(!launcher_entry.contains("X-GNOME-Autostart-enabled=true"));
    }

    #[test]
    fn fit_mode_maps_cleanly() {
        assert_eq!(FitMode::Zoom.as_gnome_str(), "zoom");
        assert_eq!(FitMode::Scaled.as_gnome_str(), "scaled");
        assert_eq!(FitMode::Spanned.as_gnome_str(), "spanned");
    }

    #[test]
    fn detects_all_desktop_environments() {
        assert_eq!(
            detect_desktop_env_from("ubuntu:GNOME", "ubuntu", false, false, true),
            DesktopEnv::Gnome
        );
        assert_eq!(
            detect_desktop_env_from("Budgie:GNOME", "budgie-desktop", false, false, false),
            DesktopEnv::Gnome
        );
        assert_eq!(
            detect_desktop_env_from("KDE", "plasma", false, false, true),
            DesktopEnv::Kde
        );
        assert_eq!(
            detect_desktop_env_from("XFCE", "xfce", false, false, false),
            DesktopEnv::Xfce
        );
        assert_eq!(
            detect_desktop_env_from("X-Cinnamon", "cinnamon", false, false, false),
            DesktopEnv::Cinnamon
        );
        assert_eq!(
            detect_desktop_env_from("MATE", "mate", false, false, false),
            DesktopEnv::Mate
        );
        assert_eq!(
            detect_desktop_env_from("COSMIC", "cosmic", false, false, true),
            DesktopEnv::Cosmic
        );
        assert_eq!(
            detect_desktop_env_from("LXQt", "lxqt", false, false, false),
            DesktopEnv::Lxqt
        );
        assert_eq!(
            detect_desktop_env_from("LXDE", "lxde", false, false, false),
            DesktopEnv::Lxde
        );
        assert_eq!(
            detect_desktop_env_from("Deepin", "deepin", false, false, false),
            DesktopEnv::Deepin
        );
        assert_eq!(
            detect_desktop_env_from("Hyprland", "", false, false, true),
            DesktopEnv::Hyprland
        );
        assert_eq!(
            detect_desktop_env_from("", "", true, false, true),
            DesktopEnv::Hyprland
        );
        assert_eq!(
            detect_desktop_env_from("sway", "", false, false, true),
            DesktopEnv::Sway
        );
        assert_eq!(
            detect_desktop_env_from("", "", false, true, true),
            DesktopEnv::Sway
        );
        assert_eq!(
            detect_desktop_env_from("niri", "", false, false, true),
            DesktopEnv::GenericWayland
        );
        assert_eq!(
            detect_desktop_env_from("", "", false, false, true),
            DesktopEnv::GenericWayland
        );
        assert_eq!(
            detect_desktop_env_from("i3", "i3", false, false, false),
            DesktopEnv::GenericX11
        );
    }

    #[test]
    fn formats_cosmic_config_and_xfce_style() {
        let ron = format_cosmic_bg_config(Path::new("/tmp/my \"bg\".jpg"), FitMode::Scaled);
        assert!(ron.contains("Path(\"/tmp/my \\\"bg\\\".jpg\")"));
        assert!(ron.contains("scaling_mode: Fit((0.0, 0.0, 0.0))"));
        assert_eq!(xfce_image_style(FitMode::Zoom), "5");
        assert_eq!(xfce_image_style(FitMode::Centered), "1");
    }

    #[test]
    fn parses_os_release_pretty_name() {
        let fedora =
            "NAME=\"Fedora Linux\"\nPRETTY_NAME=\"Fedora Linux 42 (Workstation Edition)\"\n";
        assert_eq!(
            parse_os_release_pretty_name(fedora).as_deref(),
            Some("Fedora Linux 42 (Workstation Edition)")
        );
        let fallback = "NAME='Arch Linux'\n";
        assert_eq!(
            parse_os_release_pretty_name(fallback).as_deref(),
            Some("Arch Linux")
        );
        assert_eq!(parse_os_release_pretty_name(""), None);
    }

    #[test]
    fn url_allowlist_blocks_non_http_and_control_chars() {
        assert!(is_safe_http_url("https://www.bing.com/search?q=test"));
        assert!(is_safe_http_url("https://bing.com/quiz"));
        assert!(is_safe_http_url("https://www.bing.com:443/search?q=test"));
        assert!(!is_safe_http_url("http://www.bing.com/"));
        assert!(!is_safe_http_url("https://evil.example.com/"));
        assert!(!is_safe_http_url("https://www.bing.com:8443/"));
        assert!(!is_safe_http_url(""));
        assert!(!is_safe_http_url("file:///etc/passwd"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(!is_safe_http_url("steam://run/123"));
        assert!(!is_safe_http_url("https://www.bing.com/\nrm -rf"));
        assert!(!is_safe_http_url("https://user@www.bing.com/"));
        assert!(!is_safe_http_url(r"https://evil.com\.bing.com/phish"));
    }

    #[test]
    fn kde_script_percent_encodes_injection_characters() {
        let evil = Path::new("/tmp/wall'paper\\test\n.jpg");
        let script = format_kde_wallpaper_script(evil);
        assert!(script.contains("'file:///tmp/wall%27paper%5Ctest%0A.jpg'"));
        assert!(!script.contains('\n'));
    }

    #[test]
    fn shell_quote_exec_escapes_spaces_and_specials() {
        assert_eq!(
            shell_quote_exec(Path::new("/usr/bin/dayscape")),
            "/usr/bin/dayscape"
        );
        assert_eq!(
            shell_quote_exec(Path::new("/tmp/my $app\"dir/bin")),
            "\"/tmp/my \\$app\\\"dir/bin\""
        );
        assert_eq!(
            shell_quote_exec(Path::new("/tmp/100%/bin\nExec=evil\r")),
            "/tmp/100%%/binExec=evil"
        );
    }
}
