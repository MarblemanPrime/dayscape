#![forbid(unsafe_code)]

use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand};
use dayscape::api::{BingClient, compute_next_index};
use dayscape::config::{
    Config, config_path, ensure_app_dirs, is_valid_market_code, resolve_trusted_sibling_exe,
    wallpapers_dir,
};
use dayscape::daemon;
use dayscape::storage::LibraryStore;
#[cfg(feature = "gui")]
use dayscape::ui;
use dayscape::wallpaper::{
    apply_wallpaper, detect_desktop_env, detect_distro_name, detect_session_type,
    install_desktop_integration, is_autostart_enabled,
};
use std::env;
use std::process::Command;
#[cfg(feature = "gui")]
use std::process::Stdio;

#[derive(Debug, Parser)]
#[command(
    name = "dayscape",
    version,
    about = "Dayscape — daily UHD desktop wallpapers for Linux with GTK4/libadwaita UI and system tray"
)]
struct Cli {
    /// Start the lightweight background system tray daemon (no GUI window)
    #[arg(long)]
    minimized: bool,

    /// Internal: opportunistic background tray daemon (exits if SNI unavailable)
    #[arg(long, hide = true)]
    daemon: bool,

    /// Internal: run only the GTK4/libadwaita GUI window process
    #[arg(long, hide = true)]
    window: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Fetch and apply a daily wallpaper (or dry-run download only)
    Apply(ApplyArgs),
    /// Switch to the next wallpaper
    Next(StepArgs),
    /// Switch to the previous wallpaper
    Prev(StepArgs),
    /// Show current configuration, active wallpaper, and cache status
    Status,
    /// Install .desktop entry and SVG icon into ~/.local/share
    InstallDesktop,
    /// Stop the background system tray daemon if running
    Quit,
}

#[derive(Debug, Args)]
struct ApplyArgs {
    #[arg(long)]
    market: Option<String>,
    #[arg(long, default_value_t = 0)]
    index: usize,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct StepArgs {
    #[arg(long)]
    market: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        None if cli.minimized => {
            #[cfg(unix)]
            if let Some(tray_exe) = resolve_trusted_sibling_exe("dayscape-tray")
                && env::current_exe().ok().as_deref() != Some(tray_exe.as_path())
            {
                use std::os::unix::process::CommandExt;
                let _ = Command::new(&tray_exe).exec();
            }
            daemon::run_daemon(true)
        }
        None if cli.daemon => daemon::run_daemon(false),
        None if cli.window => {
            #[cfg(feature = "gui")]
            {
                ui::run_window()
            }
            #[cfg(not(feature = "gui"))]
            {
                Err(anyhow!("Dayscape was built without the 'gui' feature"))
            }
        }
        None => {
            #[cfg(feature = "gui")]
            {
                if !daemon::is_daemon_running() {
                    if let Some(tray_exe) = resolve_trusted_sibling_exe("dayscape-tray") {
                        let _ = Command::new(tray_exe)
                            .arg("--opportunistic")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn();
                    } else if let Ok(exe) = env::current_exe() {
                        let _ = Command::new(exe)
                            .arg("--daemon")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn();
                    }
                }
                ui::run_window()
            }
            #[cfg(not(feature = "gui"))]
            {
                daemon::run_daemon(true)
            }
        }
        Some(Commands::Apply(args)) => cmd_apply(args),
        Some(Commands::Next(args)) => cmd_step(args, 1),
        Some(Commands::Prev(args)) => cmd_step(args, -1),
        Some(Commands::Status) => cmd_status(),
        Some(Commands::InstallDesktop) => cmd_install_desktop(),
        Some(Commands::Quit) => cmd_quit(),
    }
}

fn cmd_apply(args: ApplyArgs) -> Result<()> {
    ensure_app_dirs()?;
    let mut cfg = Config::load()?;
    let mut library = LibraryStore::load()?;
    let client = BingClient::new();

    let market = match args.market {
        Some(m) if is_valid_market_code(&m) => m,
        Some(m) => return Err(anyhow!("invalid market code: {m:?}")),
        None => cfg.market.clone(),
    };

    let items = client.fetch_wallpapers(&market)?;
    let mut item = items.get(args.index).cloned().ok_or_else(|| {
        anyhow!(
            "index {} out of range (got {} items)",
            args.index,
            items.len()
        )
    })?;

    let path = client.download_wallpaper(&item, &wallpapers_dir())?;
    item.local_path = Some(path.clone());
    library.upsert_item(&item);
    library.save()?;

    print_item_summary(&item, &path, args.dry_run);

    if !args.dry_run {
        apply_wallpaper(&path, cfg.fit_mode, cfg.set_lock_screen)?;
        cfg.last_applied_id = Some(item.id.clone());
        cfg.last_applied_date = Some(item.startdate.clone());
        cfg.last_applied_path = Some(path.clone());
        cfg.save()?;
        daemon::notify_daemon_reload();
        let _ = library.prune_cache(&wallpapers_dir(), cfg.max_cached_wallpapers, Some(&path));
    }

    Ok(())
}

fn cmd_step(args: StepArgs, delta: isize) -> Result<()> {
    ensure_app_dirs()?;
    let mut cfg = Config::load()?;
    let mut library = LibraryStore::load()?;
    let client = BingClient::new();

    let market = match args.market {
        Some(m) if is_valid_market_code(&m) => m,
        Some(m) => return Err(anyhow!("invalid market code: {m:?}")),
        None => cfg.market.clone(),
    };
    let items = client.fetch_wallpapers(&market)?;
    if items.is_empty() {
        return Err(anyhow!("no wallpapers returned"));
    }

    let target_idx = compute_next_index(&items, 0, cfg.last_applied_id.as_deref(), delta, true)
        .ok_or_else(|| anyhow!("no wallpapers returned"))?;
    let mut item = items[target_idx].clone();

    let path = client.download_wallpaper(&item, &wallpapers_dir())?;
    item.local_path = Some(path.clone());
    library.upsert_item(&item);
    library.save()?;

    print_item_summary(&item, &path, args.dry_run);

    if !args.dry_run {
        apply_wallpaper(&path, cfg.fit_mode, cfg.set_lock_screen)?;
        cfg.last_applied_id = Some(item.id.clone());
        cfg.last_applied_date = Some(item.startdate.clone());
        cfg.last_applied_path = Some(path.clone());
        cfg.save()?;
        daemon::notify_daemon_reload();
        let _ = library.prune_cache(&wallpapers_dir(), cfg.max_cached_wallpapers, Some(&path));
    }

    Ok(())
}

fn cmd_status() -> Result<()> {
    let cfg = match Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Warning: failed to load config, using defaults: {err:#}");
            Config::default()
        }
    };
    let library = match LibraryStore::load() {
        Ok(lib) => lib,
        Err(err) => {
            eprintln!("Warning: failed to load library index, using empty store: {err:#}");
            LibraryStore::default()
        }
    };
    let downloaded = library.list_downloaded();
    let current_meta = cfg
        .last_applied_id
        .as_deref()
        .and_then(|id| downloaded.iter().find(|i| i.id == id));

    println!("Config file:      {}", config_path().display());
    println!("Distro:           {}", detect_distro_name());
    println!("Session:          {}", detect_session_type());
    println!("Desktop env:      {}", detect_desktop_env().label());
    println!("Market:           {}", cfg.market);
    println!("Daily refresh:    {}", cfg.daily_refresh);
    println!("Fit mode:         {}", cfg.fit_mode.display_label());
    println!("Lock screen:      {}", cfg.set_lock_screen);
    println!("Autostart:        {}", is_autostart_enabled());
    println!(
        "Cached images:    {} (max {})",
        downloaded.len(),
        cfg.max_cached_wallpapers
    );
    if let Some(item) = current_meta {
        println!("Current title:    {}", item.title);
        println!("Current date:     {}", item.full_date_string);
    } else if let Some(date) = &cfg.last_applied_date {
        println!("Last date:        {date}");
    }
    if let Some(path) = &cfg.last_applied_path {
        println!("Current file:     {}", path.display());
    }
    Ok(())
}

fn cmd_install_desktop() -> Result<()> {
    let (desktop_path, icon_path) =
        install_desktop_integration().context("install desktop launcher and icon")?;
    println!("Installed desktop entry: {}", desktop_path.display());
    println!("Installed icon:          {}", icon_path.display());
    Ok(())
}

fn cmd_quit() -> Result<()> {
    if daemon::send_daemon_command("QUIT") {
        println!("Stopped Dayscape tray daemon.");
    } else {
        println!("Dayscape tray daemon is not running.");
    }
    Ok(())
}

fn print_item_summary(item: &dayscape::api::WallpaperItem, path: &std::path::Path, dry_run: bool) {
    let mode = if dry_run { " [dry-run]" } else { "" };
    println!("Title{mode}:     {}", item.title);
    if !item.headline.is_empty() {
        println!("Headline:  {}", item.headline);
    }
    println!("Date:      {}", item.full_date_string);
    println!("Copyright: {}", item.copyright_text);
    println!("Saved to:  {}", path.display());
}
