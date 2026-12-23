#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "dayscape_cli_{name}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_dayscape")
}

#[test]
fn cli_help_and_version() {
    let help = Command::new(bin_path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("apply"));
    assert!(!stdout.contains("themes"));
    assert!(stdout.contains("status"));
    assert!(stdout.contains("install-desktop"));

    let ver = Command::new(bin_path()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("dayscape"));
}

#[test]
fn cli_unknown_subcommand_fails() {
    let out = Command::new(bin_path())
        .arg("not-a-real-subcommand")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn cli_status_isolated_defaults_and_custom_config() {
    let root = temp_dir("status");
    let cfg_home = root.join("config");
    let data_home = root.join("data");
    fs::create_dir_all(&cfg_home).unwrap();
    fs::create_dir_all(&data_home).unwrap();

    let out = Command::new(bin_path())
        .arg("status")
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("Active theme"));
    assert!(text.contains("Market:           en-US"));
    assert!(text.contains("Cached images:    0 (max 30)"));

    let app_cfg_dir = cfg_home.join("dayscape");
    fs::create_dir_all(&app_cfg_dir).unwrap();
    fs::write(
        app_cfg_dir.join("config.toml"),
        "market = \"ja-JP\"\ntheme = \"space\"\ndaily_refresh = false\nmax_cached_wallpapers = 12\n",
    )
    .unwrap();

    let custom = Command::new(bin_path())
        .arg("status")
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .unwrap();
    assert!(custom.status.success());
    let custom_text = String::from_utf8_lossy(&custom.stdout);
    assert!(!custom_text.contains("Active theme"));
    assert!(custom_text.contains("Market:           ja-JP"));
    assert!(custom_text.contains("Daily refresh:    false"));
    assert!(custom_text.contains("Cached images:    0 (max 12)"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_install_desktop_writes_files_to_isolated_xdg_data_home() {
    let root = temp_dir("install_desktop");
    let cfg_home = root.join("config");
    let data_home = root.join("data");
    fs::create_dir_all(&cfg_home).unwrap();
    fs::create_dir_all(data_home.join("applications")).unwrap();
    let legacy_desktop = data_home.join("applications/dayscape.desktop");
    fs::write(&legacy_desktop, "[Desktop Entry]\nName=Old\n").unwrap();

    let out = Command::new(bin_path())
        .arg("install-desktop")
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .unwrap();
    assert!(out.status.success());

    let desktop_file = data_home.join("applications/io.github.marblemanprime.Dayscape.desktop");
    let icon_file =
        data_home.join("icons/hicolor/scalable/apps/io.github.marblemanprime.Dayscape.svg");
    let legacy_icon_file = data_home.join("icons/hicolor/scalable/apps/dayscape.svg");
    assert!(!legacy_desktop.exists());
    assert!(desktop_file.is_file());
    assert!(icon_file.is_file());
    assert!(legacy_icon_file.is_file());

    let desktop_content = fs::read_to_string(&desktop_file).unwrap();
    assert!(desktop_content.contains("Name=Dayscape"));
    assert!(desktop_content.contains("Icon=io.github.marblemanprime.Dayscape"));
    assert!(desktop_content.contains("StartupWMClass=io.github.marblemanprime.Dayscape"));
    assert!(fs::read_to_string(&icon_file).unwrap().contains("<svg"));
    assert!(
        fs::read_to_string(&legacy_icon_file)
            .unwrap()
            .contains("<svg")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_quit_and_tray_binary_cli_flags_work_isolated() {
    let root = temp_dir("quit_and_tray");
    let sock = root.join("nonexistent.sock");

    let quit_out = Command::new(bin_path())
        .arg("quit")
        .env("DAYSCAPE_CONTROL_SOCK", &sock)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .output()
        .unwrap();
    assert!(quit_out.status.success());
    let quit_text = String::from_utf8_lossy(&quit_out.stdout);
    assert!(quit_text.contains("not running"));

    let tray_bin = env!("CARGO_BIN_EXE_dayscape-tray");
    let tray_help = Command::new(tray_bin).arg("--help").output().unwrap();
    assert!(tray_help.status.success());
    assert!(String::from_utf8_lossy(&tray_help.stdout).contains("--opportunistic"));

    let tray_ver = Command::new(tray_bin).arg("--version").output().unwrap();
    assert!(tray_ver.status.success());
    assert!(String::from_utf8_lossy(&tray_ver.stdout).contains("dayscape-tray"));

    let tray_bad = Command::new(tray_bin)
        .arg("--unknown-flag")
        .output()
        .unwrap();
    assert!(!tray_bad.status.success());

    let _ = fs::remove_dir_all(&root);
}
