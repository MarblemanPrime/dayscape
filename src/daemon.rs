use crate::api::{BingClient, WallpaperItem, compute_next_index};
use crate::config::{
    APP_NAME, Config, config_dir, current_euid, ensure_app_dirs, ensure_private_dir,
    resolve_trusted_sibling_exe, thumbs_dir, wallpapers_dir,
};
use crate::storage::{
    BoundedWorkerPool, LibraryStore, StatePersister, prune_orphaned_thumbnails,
    prune_wallpaper_files,
};
use crate::tray::{TrayCommand, TrayController, TrayState, spawn_tray};
use crate::wallpaper::{apply_wallpaper_headless, open_url};
use anyhow::{Context, Result, anyhow};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

enum DaemonEvent {
    Tray(TrayCommand),
    IpcReload,
    IpcQuit,
    Tick,
    Fetched {
        seq: u64,
        market: String,
        items: Vec<WallpaperItem>,
        auto_apply: bool,
    },
    Applied {
        seq: u64,
        item: Box<WallpaperItem>,
        path: PathBuf,
        from_auto: bool,
    },
    ApplyFailed {
        seq: u64,
    },
    Prefetched {
        id: String,
        path: Option<PathBuf>,
    },
}

enum BgJob {
    Prefetch {
        item: WallpaperItem,
        client: BingClient,
    },
}

pub fn control_socket_path() -> PathBuf {
    if let Ok(custom) = env::var("DAYSCAPE_CONTROL_SOCK")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Ok(runtime) = env::var("XDG_RUNTIME_DIR")
        && !runtime.trim().is_empty()
        && is_trusted_runtime_dir(Path::new(&runtime))
    {
        return PathBuf::from(runtime).join(APP_NAME).join("control.sock");
    }
    config_dir().join("control.sock")
}

fn is_trusted_runtime_dir(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o022 != 0 {
            return false;
        }
        if let Some(euid) = current_euid()
            && meta.uid() != euid
        {
            return false;
        }
    }
    true
}

fn read_ipc_command<'a>(stream: &mut UnixStream, buf: &'a mut [u8; 64]) -> Option<&'a str> {
    let mut len = 0usize;
    while len < buf.len() {
        match stream.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(nl) = buf[len..len + n].iter().position(|&b| b == b'\n') {
                    len += nl;
                    break;
                }
                len += n;
            }
            Err(_) => return None,
        }
    }
    std::str::from_utf8(&buf[..len]).ok().map(str::trim)
}

fn send_daemon_command_to(sock_path: &Path, cmd: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    if stream.write_all(cmd.as_bytes()).is_err() || stream.write_all(b"\n").is_err() {
        return false;
    }
    let _ = stream.flush();
    let mut reply = [0u8; 16];
    let Ok(n) = stream.read(&mut reply) else {
        return false;
    };
    reply[..n].starts_with(b"OK")
}

pub fn send_daemon_command(cmd: &str) -> bool {
    send_daemon_command_to(&control_socket_path(), cmd)
}

pub fn is_daemon_running() -> bool {
    send_daemon_command("PING")
}

pub fn notify_daemon_reload() {
    let _ = send_daemon_command("RELOAD");
}

pub fn notify_daemon_quit() {
    let _ = send_daemon_command("QUIT");
}

/// Runs the headless system tray daemon (zero GTK4/libadwaita/Vulkan/GLib initialization).
pub fn run_daemon(assume_sni_available: bool) -> Result<()> {
    ensure_app_dirs()?;
    let sock_path = control_socket_path();
    let Some(listener) = acquire_control_socket(&sock_path)? else {
        return Ok(());
    };

    let mut config = match Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Warning: failed to load config, using defaults: {err:#}");
            Config::default()
        }
    };
    let mut library = match LibraryStore::load() {
        Ok(lib) => lib,
        Err(err) => {
            eprintln!("Warning: failed to load library index, using empty store: {err:#}");
            LibraryStore::default()
        }
    };
    let client = BingClient::new_daemon();
    let persister = StatePersister::new();

    let mut wallpapers = library.list_downloaded();
    let mut current_index = config
        .last_applied_id
        .as_deref()
        .and_then(|id| wallpapers.iter().position(|w| w.id == id))
        .unwrap_or(0);

    let initial_tray_state = build_tray_state(&config, &wallpapers, current_index);

    let (ev_tx, ev_rx) = mpsc::sync_channel::<DaemonEvent>(64);
    let tray_sink = {
        let tx = ev_tx.clone();
        Arc::new(move |cmd: TrayCommand| {
            let _ = tx.try_send(DaemonEvent::Tray(cmd));
        })
    };
    let Some(tray) = spawn_tray(initial_tray_state, tray_sink, assume_sni_available) else {
        let _ = fs::remove_file(&sock_path);
        return Ok(());
    };

    let shutdown = Arc::new(AtomicBool::new(false));

    // Scale-to-zero background pool for adjacent wallpaper prefetching.
    let prefetch_pool = {
        let tx = ev_tx.clone();
        BoundedWorkerPool::new(
            "daemon-prefetch",
            2,
            16,
            Duration::from_secs(5),
            move |job: BgJob| match job {
                BgJob::Prefetch { item, client } => {
                    let path = client.download_wallpaper(&item, &wallpapers_dir()).ok();
                    let _ = tx.try_send(DaemonEvent::Prefetched { id: item.id, path });
                }
            },
        )
    };

    // Unix socket IPC listener thread (PING / RELOAD / QUIT).
    {
        let tx = ev_tx.clone();
        let stop = Arc::clone(&shutdown);
        let _ = thread::Builder::new()
            .name("daemon-ipc".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
                    let mut buf = [0u8; 64];
                    let Some(cmd) = read_ipc_command(&mut stream, &mut buf) else {
                        continue;
                    };
                    match cmd {
                        "PING" => {
                            let _ = stream.write_all(b"OK\n");
                            let _ = stream.flush();
                        }
                        "RELOAD" => {
                            let _ = stream.write_all(b"OK\n");
                            let _ = stream.flush();
                            let _ = tx.try_send(DaemonEvent::IpcReload);
                        }
                        "QUIT" => {
                            let _ = stream.write_all(b"OK\n");
                            let _ = stream.flush();
                            let _ = tx.send(DaemonEvent::IpcQuit);
                            break;
                        }
                        _ => {
                            let _ = stream.write_all(b"ERR\n");
                            let _ = stream.flush();
                        }
                    }
                }
            });
    }

    let mut request_seq = 0u64;
    let apply_seq = Arc::new(AtomicU64::new(0));
    let mut pending_apply_id: Option<String> = None;
    let mut prefetch_inflight: HashSet<String> = HashSet::new();
    let mut last_tick_check = Instant::now();
    let mut gui_child: Option<(Child, Instant)> = None;

    // Initial background feed fetch.
    spawn_fetch(
        &mut request_seq,
        &client,
        &config.market,
        config.daily_refresh,
        &ev_tx,
    );

    loop {
        let ev = if config.daily_refresh {
            let interval = Duration::from_secs(config.refresh_check_minutes.max(5) * 60);
            let elapsed = last_tick_check.elapsed();
            if elapsed >= interval {
                DaemonEvent::Tick
            } else {
                match ev_rx.recv_timeout(interval - elapsed) {
                    Ok(ev) => ev,
                    Err(RecvTimeoutError::Timeout) => DaemonEvent::Tick,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        } else {
            match ev_rx.recv() {
                Ok(ev) => ev,
                Err(_) => break,
            }
        };

        // Reap finished GUI subprocesses without spawning reaper threads.
        reap_gui_child(&mut gui_child);

        match ev {
            DaemonEvent::Tray(TrayCommand::ShowWindow(token)) => {
                spawn_gui_window(token.as_deref(), &mut gui_child);
            }
            DaemonEvent::Tray(TrayCommand::NextWallpaper) => {
                handle_step(
                    1,
                    &mut wallpapers,
                    &mut current_index,
                    &library,
                    &config,
                    &client,
                    &apply_seq,
                    &mut pending_apply_id,
                    &mut request_seq,
                    &mut prefetch_inflight,
                    &prefetch_pool,
                    &tray,
                    &ev_tx,
                );
            }
            DaemonEvent::Tray(TrayCommand::PrevWallpaper) => {
                handle_step(
                    -1,
                    &mut wallpapers,
                    &mut current_index,
                    &library,
                    &config,
                    &client,
                    &apply_seq,
                    &mut pending_apply_id,
                    &mut request_seq,
                    &mut prefetch_inflight,
                    &prefetch_pool,
                    &tray,
                    &ev_tx,
                );
            }
            DaemonEvent::Tray(TrayCommand::RefreshNow) => {
                spawn_fetch(&mut request_seq, &client, &config.market, true, &ev_tx);
            }
            DaemonEvent::Tray(TrayCommand::ToggleDailyRefresh(enabled)) => {
                config.daily_refresh = enabled;
                persister.save_config(config.clone());
                tray.update_state(build_tray_state(&config, &wallpapers, current_index));
            }
            DaemonEvent::Tray(TrayCommand::OpenLearnMore) => {
                if let Some(item) = wallpapers.get(current_index) {
                    open_url(&item.copyright_link);
                }
            }
            DaemonEvent::Tray(TrayCommand::Quit) | DaemonEvent::IpcQuit => {
                break;
            }
            DaemonEvent::IpcReload => {
                let prev_market = config.market.clone();
                if let Ok(reloaded_cfg) = Config::load() {
                    config = reloaded_cfg;
                }
                if let Ok(reloaded_lib) = LibraryStore::load() {
                    library = reloaded_lib;
                }
                if let Some(id) = config.last_applied_id.as_deref()
                    && let Some(pos) = wallpapers.iter().position(|w| w.id == id)
                {
                    current_index = pos;
                }
                tray.update_state(build_tray_state(&config, &wallpapers, current_index));
                if !prev_market.eq_ignore_ascii_case(&config.market) {
                    spawn_fetch(&mut request_seq, &client, &config.market, false, &ev_tx);
                }
            }
            DaemonEvent::Tick => {
                last_tick_check = Instant::now();
                if config.daily_refresh {
                    spawn_fetch(&mut request_seq, &client, &config.market, true, &ev_tx);
                }
            }
            DaemonEvent::Fetched {
                seq,
                market,
                items,
                auto_apply,
            } => {
                if seq != request_seq || !config.market.eq_ignore_ascii_case(&market) {
                    continue;
                }
                let prev_id = wallpapers.get(current_index).map(|w| w.id.clone());
                wallpapers = items;
                let should_auto = auto_apply
                    && !wallpapers.is_empty()
                    && config.last_auto_applied_id.as_deref() != Some(wallpapers[0].id.as_str());
                if should_auto {
                    current_index = 0;
                } else {
                    current_index = config
                        .last_applied_id
                        .as_deref()
                        .and_then(|id| wallpapers.iter().position(|w| w.id == id))
                        .or_else(|| {
                            prev_id
                                .as_deref()
                                .and_then(|id| wallpapers.iter().position(|w| w.id == id))
                        })
                        .unwrap_or(0);
                }
                tray.update_state(build_tray_state(&config, &wallpapers, current_index));
                if should_auto {
                    if let Some(item) = wallpapers.first().cloned() {
                        spawn_apply(
                            item,
                            true,
                            &library,
                            &config,
                            &client,
                            &apply_seq,
                            &mut pending_apply_id,
                            &ev_tx,
                        );
                    }
                } else {
                    prefetch_adjacent(
                        &wallpapers,
                        current_index,
                        pending_apply_id
                            .as_deref()
                            .or(config.last_applied_id.as_deref()),
                        &library,
                        &client,
                        &mut prefetch_inflight,
                        &prefetch_pool,
                    );
                }
            }
            DaemonEvent::Applied {
                seq,
                item,
                path,
                from_auto,
            } => {
                if seq != apply_seq.load(Ordering::SeqCst) {
                    continue;
                }
                pending_apply_id = None;
                let mut saved = *item;
                saved.local_path = Some(path.clone());
                library.upsert_item(&saved);
                persister.save_library(library.clone());

                if let Some(w) = wallpapers.iter_mut().find(|w| w.id == saved.id) {
                    w.local_path = Some(path.clone());
                }

                config.last_applied_id = Some(saved.id.clone());
                if from_auto {
                    config.last_auto_applied_id = Some(saved.id.clone());
                }
                config.last_applied_date = Some(saved.startdate.clone());
                config.last_applied_path = Some(path.clone());
                persister.save_config(config.clone());

                tray.update_state(build_tray_state(&config, &wallpapers, current_index));

                let max_cached = config.max_cached_wallpapers;
                let mut keep_ids = library.entry_ids();
                for w in &wallpapers {
                    keep_ids.insert(w.id.clone());
                }
                let keep = path.clone();
                let _ = thread::Builder::new()
                    .name("daemon-prune".to_string())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let _ = prune_wallpaper_files(&wallpapers_dir(), max_cached, Some(&keep));
                        let _ = prune_orphaned_thumbnails(&thumbs_dir(), &keep_ids);
                    });

                prefetch_adjacent(
                    &wallpapers,
                    current_index,
                    config.last_applied_id.as_deref(),
                    &library,
                    &client,
                    &mut prefetch_inflight,
                    &prefetch_pool,
                );
            }
            DaemonEvent::ApplyFailed { seq } => {
                if seq == apply_seq.load(Ordering::SeqCst) {
                    pending_apply_id = None;
                }
            }
            DaemonEvent::Prefetched { id, path } => {
                prefetch_inflight.remove(&id);
                if let Some(path) = path
                    && let Some(item) = wallpapers.iter_mut().find(|w| w.id == id)
                {
                    item.local_path = Some(path);
                    let cloned = item.clone();
                    library.upsert_item(&cloned);
                    persister.save_library(library.clone());
                }
            }
        }
    }

    shutdown.store(true, Ordering::Relaxed);
    let _ = fs::remove_file(&sock_path);
    persister.flush();
    tray.shutdown();
    Ok(())
}

fn set_socket_permissions(sock_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600));
    }
}

fn acquire_control_socket(sock_path: &Path) -> Result<Option<UnixListener>> {
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
        && parent != Path::new(".")
    {
        ensure_private_dir(parent)
            .with_context(|| format!("create socket dir {}", parent.display()))?;
    }
    match UnixListener::bind(sock_path) {
        Ok(listener) => {
            set_socket_permissions(sock_path);
            Ok(Some(listener))
        }
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            if send_daemon_command_to(sock_path, "PING") {
                return Ok(None);
            }
            if let Ok(meta) = fs::symlink_metadata(sock_path) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt;
                    if !meta.file_type().is_socket() {
                        return Err(anyhow!(
                            "refusing to remove non-socket file at {}",
                            sock_path.display()
                        ));
                    }
                }
                fs::remove_file(sock_path)
                    .with_context(|| format!("remove stale socket {}", sock_path.display()))?;
            }
            match UnixListener::bind(sock_path) {
                Ok(listener) => {
                    set_socket_permissions(sock_path);
                    Ok(Some(listener))
                }
                Err(retry_err) if retry_err.kind() == io::ErrorKind::AddrInUse => Ok(None),
                Err(retry_err) => Err(retry_err)
                    .with_context(|| format!("bind control socket {}", sock_path.display())),
            }
        }
        Err(err) => {
            Err(err).with_context(|| format!("bind control socket {}", sock_path.display()))
        }
    }
}

fn build_tray_state(config: &Config, wallpapers: &[WallpaperItem], idx: usize) -> TrayState {
    let current = wallpapers.get(idx);
    TrayState {
        current_title: current
            .map(|i| i.title.clone())
            .unwrap_or_else(|| "Dayscape".to_string()),
        current_date: current
            .map(|i| i.full_date_string.clone())
            .unwrap_or_else(|| config.last_applied_date.clone().unwrap_or_default()),
        learn_more_url: current
            .map(|i| i.copyright_link.clone())
            .unwrap_or_default(),
        daily_refresh: config.daily_refresh,
    }
}

fn reap_gui_child(gui_child: &mut Option<(Child, Instant)>) {
    if let Some((child, _)) = gui_child.as_mut()
        && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
    {
        *gui_child = None;
    }
}

fn spawn_gui_window(activation_token: Option<&str>, gui_child: &mut Option<(Child, Instant)>) {
    reap_gui_child(gui_child);
    if let Some((_, started)) = gui_child.as_ref()
        && started.elapsed() < Duration::from_millis(1500)
    {
        return;
    }
    let Some(exe) = resolve_trusted_sibling_exe("dayscape").or_else(|| env::current_exe().ok())
    else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--window")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(tok) = activation_token
        && !tok.is_empty()
    {
        cmd.env("XDG_ACTIVATION_TOKEN", tok);
        cmd.env("DESKTOP_STARTUP_ID", tok);
    }
    if let Ok(child) = cmd.spawn() {
        *gui_child = Some((child, Instant::now()));
    }
}

fn confined_cached(library: &LibraryStore, item: &WallpaperItem) -> Option<PathBuf> {
    library.resolve_cached_wallpaper(item, &wallpapers_dir())
}

fn spawn_fetch(
    request_seq: &mut u64,
    client: &BingClient,
    market: &str,
    auto_apply: bool,
    ev_tx: &SyncSender<DaemonEvent>,
) {
    *request_seq += 1;
    let seq = *request_seq;
    let c = client.clone();
    let mkt = market.to_string();
    let tx = ev_tx.clone();
    let _ = thread::Builder::new()
        .name("daemon-fetch".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            if let Ok(items) = c.fetch_wallpapers(&mkt) {
                let _ = tx.try_send(DaemonEvent::Fetched {
                    seq,
                    market: mkt,
                    items,
                    auto_apply,
                });
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn handle_step(
    delta: isize,
    wallpapers: &mut Vec<WallpaperItem>,
    current_index: &mut usize,
    library: &LibraryStore,
    config: &Config,
    client: &BingClient,
    apply_seq: &Arc<AtomicU64>,
    pending_apply_id: &mut Option<String>,
    request_seq: &mut u64,
    prefetch_inflight: &mut HashSet<String>,
    prefetch_pool: &BoundedWorkerPool<BgJob>,
    tray: &TrayController,
    ev_tx: &SyncSender<DaemonEvent>,
) {
    if wallpapers.len() <= 1 {
        let offline = library.list_downloaded();
        if offline.len() > wallpapers.len() {
            *wallpapers = offline;
        }
    }
    let anchor = pending_apply_id
        .as_deref()
        .or(config.last_applied_id.as_deref());
    let Some(idx) = compute_next_index(wallpapers, *current_index, anchor, delta, true) else {
        spawn_fetch(request_seq, client, &config.market, false, ev_tx);
        return;
    };
    *current_index = idx;
    let item = wallpapers[idx].clone();
    tray.update_state(build_tray_state(config, wallpapers, *current_index));
    spawn_apply(
        item,
        false,
        library,
        config,
        client,
        apply_seq,
        pending_apply_id,
        ev_tx,
    );
    let new_anchor = pending_apply_id
        .as_deref()
        .or(config.last_applied_id.as_deref());
    prefetch_adjacent(
        wallpapers,
        *current_index,
        new_anchor,
        library,
        client,
        prefetch_inflight,
        prefetch_pool,
    );
}

#[allow(clippy::too_many_arguments)]
fn spawn_apply(
    item: WallpaperItem,
    from_auto: bool,
    library: &LibraryStore,
    config: &Config,
    client: &BingClient,
    apply_seq: &Arc<AtomicU64>,
    pending_apply_id: &mut Option<String>,
    ev_tx: &SyncSender<DaemonEvent>,
) {
    let my_seq = apply_seq.fetch_add(1, Ordering::SeqCst) + 1;
    *pending_apply_id = Some(item.id.clone());
    let cached = confined_cached(library, &item);
    let fit = config.fit_mode;
    let lock_screen = config.set_lock_screen;
    let c = client.clone();
    let seq_ref = Arc::clone(apply_seq);
    let tx = ev_tx.clone();
    let _ = thread::Builder::new()
        .name("daemon-apply".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let path_res = match cached {
                Some(p) if p.is_file() => Ok(p),
                _ => c.download_wallpaper(&item, &wallpapers_dir()),
            };
            match path_res {
                Ok(path) => {
                    if my_seq != seq_ref.load(Ordering::SeqCst) {
                        return;
                    }
                    match apply_wallpaper_headless(&path, fit, lock_screen) {
                        Ok(()) => {
                            let _ = tx.try_send(DaemonEvent::Applied {
                                seq: my_seq,
                                item: Box::new(item),
                                path,
                                from_auto,
                            });
                        }
                        Err(_) => {
                            let _ = tx.try_send(DaemonEvent::ApplyFailed { seq: my_seq });
                        }
                    }
                }
                Err(_) => {
                    let _ = tx.try_send(DaemonEvent::ApplyFailed { seq: my_seq });
                }
            }
        });
}

fn prefetch_adjacent(
    wallpapers: &[WallpaperItem],
    current_index: usize,
    anchor: Option<&str>,
    library: &LibraryStore,
    client: &BingClient,
    prefetch_inflight: &mut HashSet<String>,
    prefetch_pool: &BoundedWorkerPool<BgJob>,
) {
    let mut candidates = Vec::with_capacity(2);
    if let Some(idx) = compute_next_index(wallpapers, current_index, anchor, 1, true) {
        candidates.push(idx);
    }
    if let Some(idx) = compute_next_index(wallpapers, current_index, anchor, -1, true)
        && !candidates.contains(&idx)
    {
        candidates.push(idx);
    }
    for idx in candidates {
        let item = wallpapers[idx].clone();
        if confined_cached(library, &item).is_some() {
            continue;
        }
        if !prefetch_inflight.insert(item.id.clone()) {
            continue;
        }
        prefetch_pool.submit(BgJob::Prefetch {
            item,
            client: client.clone(),
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn control_socket_ping_and_quit() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dayscape_ipc_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let sock_path = dir.join("control.sock");
        let listener = acquire_control_socket(&sock_path)
            .expect("bind test socket")
            .expect("should acquire socket");

        let server = thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else { break };
                let mut buf = [0u8; 64];
                let cmd = read_ipc_command(&mut stream, &mut buf).unwrap_or("");
                let _ = stream.write_all(b"OK\n");
                let _ = stream.flush();
                if cmd == "QUIT" {
                    break;
                }
            }
        });

        let send_to = |cmd: &str| -> bool { send_daemon_command_to(&sock_path, cmd) };

        // While live server is listening, a second acquire must return Ok(None) without unlinking.
        assert!(acquire_control_socket(&sock_path).unwrap().is_none());
        assert!(send_to("PING"));
        assert!(send_to("QUIT"));
        server.join().unwrap();

        // After server exits, stale socket should be replaced cleanly.
        let reacquired = acquire_control_socket(&sock_path)
            .expect("reacquire stale socket")
            .expect("should bind after stale removal");
        drop(reacquired);

        // Regular file at socket path must be rejected without removal.
        let regular_path = dir.join("not_a_socket");
        fs::write(&regular_path, b"keep").unwrap();
        assert!(acquire_control_socket(&regular_path).is_err());
        assert!(regular_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
