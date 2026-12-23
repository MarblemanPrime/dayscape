use crate::api::{BingClient, WallpaperItem, compute_next_index, safe_file_stem};
use crate::config::{
    APP_ID, Config, FitMode, SUPPORTED_MARKETS, ensure_app_dirs, thumbs_dir, wallpapers_dir,
};
use crate::storage::{
    LibraryStore, is_confined_regular_file, prune_orphaned_thumbnails, prune_wallpaper_files,
};
use crate::tray::{TrayCommand, TrayController, TrayState, spawn_tray};
use crate::wallpaper::{
    apply_wallpaper, is_autostart_enabled, open_folder, open_url, set_autostart,
};
use anyhow::Result;
use async_channel::Sender;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

const THUMB_WORKERS: usize = 4;
const PREFETCH_WORKERS: usize = 2;

struct ThumbJob {
    seq: u64,
    item: WallpaperItem,
    client: BingClient,
}

struct PrefetchJob {
    item: WallpaperItem,
    client: BingClient,
}

struct HeroDecodeJob {
    seq: u64,
    id: String,
    path: PathBuf,
}

enum PersistJob {
    Config(Config),
    Library(LibraryStore),
}

#[derive(Debug)]
enum UiEvent {
    WallpapersLoaded {
        seq: u64,
        market: String,
        items: Vec<WallpaperItem>,
        auto_apply_latest: bool,
    },
    WallpapersError {
        seq: u64,
        message: String,
    },
    PreviewDownloaded {
        id: String,
        path: PathBuf,
    },
    PreviewError {
        id: String,
        message: String,
    },
    PrefetchFinished {
        id: String,
        path: Option<PathBuf>,
    },
    ThumbnailDownloaded {
        seq: u64,
        id: String,
        path: PathBuf,
    },
    HeroDecoded {
        seq: u64,
        id: String,
        width: i32,
        height: i32,
        stride: usize,
        has_alpha: bool,
        bytes: glib::Bytes,
    },
    WallpaperApplied {
        seq: u64,
        item: Box<WallpaperItem>,
        path: PathBuf,
        from_auto_refresh: bool,
    },
    ApplyError {
        seq: u64,
        message: String,
    },
    CopySaved(std::result::Result<PathBuf, String>),
    CachePruned(Vec<PathBuf>),
    CacheCleared(usize),
}

struct AppState {
    config: Config,
    client: BingClient,
    library: LibraryStore,
    wallpapers: Vec<WallpaperItem>,
    current_index: usize,
    showing_downloaded: bool,
    syncing_controls: Rc<Cell<bool>>,
    request_seq: u64,
    apply_seq: Arc<AtomicU64>,
    pending_apply_id: Option<String>,
    gallery_seq: Arc<AtomicU64>,
    hero_decode_seq: Arc<AtomicU64>,
    thumb_tx: Sender<ThumbJob>,
    prefetch_tx: Sender<PrefetchJob>,
    hero_tx: Sender<HeroDecodeJob>,
    persist_tx: Option<Sender<PersistJob>>,
    persist_join: Option<thread::JoinHandle<()>>,
    preview_inflight: HashSet<String>,
    prefetch_inflight: HashSet<String>,
    home_dirty: bool,
    library_dirty: bool,
    thumb_widgets: HashMap<String, gtk4::Picture>,
    tray: Option<TrayController>,
    hold_guard: Option<gio::ApplicationHoldGuard>,
}

struct GuiSession {
    refs: UiRefs,
    state: Rc<RefCell<AppState>>,
    ui_tx: Sender<UiEvent>,
}

#[derive(Clone)]
struct UiRefs {
    app: adw::Application,
    window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    view_stack: adw::ViewStack,

    // Home widgets
    hero_picture: gtk4::Picture,
    hero_spinner: gtk4::Spinner,
    prev_btn: gtk4::Button,
    next_btn: gtk4::Button,
    index_label: gtk4::Label,
    pips_box: gtk4::Box,
    apply_btn: gtk4::Button,
    save_btn: gtk4::Button,
    refresh_btn: gtk4::Button,
    headline_label: gtk4::Label,
    title_label: gtk4::Label,
    date_badge: gtk4::Label,
    description_label: gtk4::Label,
    copyright_label: gtk4::Label,
    learn_more_btn: gtk4::Button,
    quiz_btn: gtk4::Button,

    // Library widgets
    lib_downloaded_toggle: gtk4::ToggleButton,
    lib_flowbox: gtk4::FlowBox,
    lib_status_label: gtk4::Label,

    // Settings widgets
    set_daily_switch: adw::SwitchRow,
    set_market_combo: adw::ComboRow,
    set_fit_combo: adw::ComboRow,
    set_lockscreen_switch: adw::SwitchRow,
    set_autostart_switch: adw::SwitchRow,
    set_cache_spin: adw::SpinRow,
}

pub fn run_gui(start_minimized: bool) -> Result<()> {
    ensure_app_dirs()?;
    let config = Config::load().unwrap_or_default();
    let library = LibraryStore::load().unwrap_or_default();
    let client = BingClient::new();

    let app = adw::Application::builder().application_id(APP_ID).build();

    let session_slot: Rc<RefCell<Option<GuiSession>>> = Rc::new(RefCell::new(None));
    app.connect_activate(move |app| {
        if let Some(session) = session_slot.borrow().as_ref() {
            session.refs.window.present();
            ensure_visible_views_rendered(&session.refs, &session.state, &session.ui_tx);
            return;
        }
        let session = build_and_start(
            app,
            config.clone(),
            library.clone(),
            client.clone(),
            start_minimized,
        );
        *session_slot.borrow_mut() = Some(session);
    });

    app.run_with_args::<&str>(&[]);
    Ok(())
}

fn build_and_start(
    app: &adw::Application,
    config: Config,
    library: LibraryStore,
    client: BingClient,
    start_minimized: bool,
) -> GuiSession {
    install_css();

    let (ui_tx, ui_rx) = async_channel::unbounded::<UiEvent>();
    let (tray_tx, tray_rx) = async_channel::unbounded::<TrayCommand>();
    let (thumb_tx, thumb_rx) = async_channel::unbounded::<ThumbJob>();
    let (prefetch_tx, prefetch_rx) = async_channel::unbounded::<PrefetchJob>();
    let (hero_tx, hero_rx) = async_channel::unbounded::<HeroDecodeJob>();
    let (persist_tx, persist_rx) = async_channel::unbounded::<PersistJob>();
    let gallery_seq = Arc::new(AtomicU64::new(0));
    let hero_decode_seq = Arc::new(AtomicU64::new(0));

    for _ in 0..THUMB_WORKERS {
        let rx = thumb_rx.clone();
        let tx = ui_tx.clone();
        let seq_ref = gallery_seq.clone();
        thread::spawn(move || {
            while let Ok(job) = rx.recv_blocking() {
                if job.seq != seq_ref.load(Ordering::Relaxed) {
                    continue;
                }
                if let Ok(path) = job.client.download_thumbnail(&job.item, &thumbs_dir())
                    && job.seq == seq_ref.load(Ordering::Relaxed)
                {
                    let _ = tx.try_send(UiEvent::ThumbnailDownloaded {
                        seq: job.seq,
                        id: job.item.id,
                        path,
                    });
                }
            }
        });
    }

    for _ in 0..PREFETCH_WORKERS {
        let rx = prefetch_rx.clone();
        let tx = ui_tx.clone();
        thread::spawn(move || {
            while let Ok(job) = rx.recv_blocking() {
                let path = job
                    .client
                    .download_wallpaper(&job.item, &wallpapers_dir())
                    .ok();
                let _ = tx.try_send(UiEvent::PrefetchFinished {
                    id: job.item.id,
                    path,
                });
            }
        });
    }

    {
        let tx = ui_tx.clone();
        let seq_ref = hero_decode_seq.clone();
        let _ = thread::Builder::new()
            .name("hero-decoder".to_string())
            .spawn(move || {
                while let Ok(job) = hero_rx.recv_blocking() {
                    if job.seq != seq_ref.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Ok(pixbuf) =
                        gtk4::gdk_pixbuf::Pixbuf::from_file_at_scale(&job.path, 1600, 900, true)
                        && job.seq == seq_ref.load(Ordering::Relaxed)
                    {
                        let width = pixbuf.width();
                        let height = pixbuf.height();
                        let stride = pixbuf.rowstride() as usize;
                        let has_alpha = pixbuf.has_alpha();
                        let bytes = pixbuf.read_pixel_bytes();
                        let _ = tx.try_send(UiEvent::HeroDecoded {
                            seq: job.seq,
                            id: job.id,
                            width,
                            height,
                            stride,
                            has_alpha,
                            bytes,
                        });
                    }
                }
            });
    }

    let persist_join = thread::Builder::new()
        .name("state-persist".to_string())
        .spawn(move || {
            while let Ok(job) = persist_rx.recv_blocking() {
                match job {
                    PersistJob::Config(cfg) => {
                        let _ = cfg.save();
                    }
                    PersistJob::Library(lib) => {
                        let _ = lib.save();
                    }
                }
            }
        })
        .ok();

    let downloaded_initial = library.list_downloaded();
    let initial_tray_state = TrayState {
        current_title: config
            .last_applied_id
            .as_deref()
            .and_then(|id| {
                downloaded_initial
                    .iter()
                    .find(|i| i.id == id)
                    .map(|i| i.title.clone())
            })
            .unwrap_or_else(|| "Dayscape".to_string()),
        current_date: config.last_applied_date.clone().unwrap_or_default(),
        learn_more_url: String::new(),
        daily_refresh: config.daily_refresh,
    };

    let tray_handle = spawn_tray(initial_tray_state, tray_tx, start_minimized);
    let minimized_at_start = start_minimized && tray_handle.is_some();
    let hold_guard = if tray_handle.is_some() {
        Some(app.hold())
    } else {
        None
    };

    let state = Rc::new(RefCell::new(AppState {
        config,
        client,
        library,
        wallpapers: downloaded_initial,
        current_index: 0,
        showing_downloaded: false,
        syncing_controls: Rc::new(Cell::new(false)),
        request_seq: 0,
        apply_seq: Arc::new(AtomicU64::new(0)),
        pending_apply_id: None,
        gallery_seq,
        hero_decode_seq,
        thumb_tx,
        prefetch_tx,
        hero_tx,
        persist_tx: Some(persist_tx),
        persist_join,
        preview_inflight: HashSet::new(),
        prefetch_inflight: HashSet::new(),
        home_dirty: minimized_at_start,
        library_dirty: true,
        thumb_widgets: HashMap::new(),
        tray: tray_handle,
        hold_guard,
    }));

    let refs = build_ui_window(app, &state, &ui_tx);
    wire_events(&refs, &state, &ui_tx);
    sync_settings_widgets(&refs, &state);
    if !minimized_at_start {
        refs.window.present();
        render_home(&refs, &state, &ui_tx);
    }

    // Close-to-tray when tray is available; release decoded textures while hidden.
    {
        let refs_c = refs.clone();
        let state_ref = state.clone();
        refs.window.connect_close_request(move |win| {
            let has_tray = state_ref.borrow().tray.is_some();
            if has_tray {
                win.set_visible(false);
                clear_hidden_textures(&refs_c, &state_ref);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }

    // Event loop for background thread results
    {
        let refs = refs.clone();
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Ok(ev) = ui_rx.recv().await {
                handle_ui_event(&refs, &state, &ui_tx, ev);
            }
        });
    }

    // Event loop for tray menu commands
    {
        let refs = refs.clone();
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Ok(cmd) = tray_rx.recv().await {
                handle_tray_command(&refs, &state, &ui_tx, cmd);
            }
        });
    }

    // Periodic daily-refresh check
    {
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        let interval_secs = (state.borrow().config.refresh_check_minutes.max(5) * 60) as u32;
        glib::timeout_add_seconds_local(interval_secs, move || {
            let daily = state.borrow().config.daily_refresh;
            if daily {
                trigger_fetch_wallpapers(&state, &ui_tx, true);
            }
            glib::ControlFlow::Continue
        });
    }

    // Initial background fetch
    let auto_apply_on_start = state.borrow().config.daily_refresh;
    trigger_fetch_wallpapers(&state, &ui_tx, auto_apply_on_start);

    GuiSession { refs, state, ui_tx }
}

fn build_ui_window(
    app: &adw::Application,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
) -> UiRefs {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Dayscape")
        .default_width(980)
        .default_height(700)
        .build();

    let toast_overlay = adw::ToastOverlay::new();
    let root_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let view_stack = adw::ViewStack::new();
    view_stack.set_vexpand(true);

    let header = adw::HeaderBar::new();
    let switcher = adw::ViewSwitcher::builder()
        .stack(&view_stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    header.set_title_widget(Some(&switcher));

    let refresh_header_btn = gtk4::Button::from_icon_name("view-refresh-symbolic");
    refresh_header_btn.set_tooltip_text(Some("Refresh wallpapers (Ctrl+R)"));
    header.pack_end(&refresh_header_btn);

    // --- HOME PAGE ---
    let home_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();
    let home_clamp = adw::Clamp::builder()
        .maximum_size(920)
        .margin_top(16)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();
    let home_box = gtk4::Box::new(gtk4::Orientation::Vertical, 16);

    let hero_frame = gtk4::Frame::new(None);
    hero_frame.add_css_class("hero-card");
    hero_frame.set_overflow(gtk4::Overflow::Hidden);
    let hero_overlay = gtk4::Overlay::new();
    let hero_picture = gtk4::Picture::new();
    hero_picture.set_content_fit(gtk4::ContentFit::Cover);
    hero_picture.set_can_shrink(true);
    hero_picture.set_size_request(-1, 380);
    hero_picture.add_css_class("hero-picture");

    let hero_spinner = gtk4::Spinner::new();
    hero_spinner.set_halign(gtk4::Align::Center);
    hero_spinner.set_valign(gtk4::Align::Center);
    hero_spinner.set_size_request(36, 36);
    hero_spinner.set_visible(false);

    hero_overlay.set_child(Some(&hero_picture));
    hero_overlay.add_overlay(&hero_spinner);
    hero_frame.set_child(Some(&hero_overlay));
    home_box.append(&hero_frame);

    // Home action / navigation bar
    let nav_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    nav_bar.set_valign(gtk4::Align::Center);

    let prev_btn = gtk4::Button::builder()
        .icon_name("go-previous-symbolic")
        .tooltip_text("Previous wallpaper (Left arrow)")
        .build();
    let next_btn = gtk4::Button::builder()
        .icon_name("go-next-symbolic")
        .tooltip_text("Next wallpaper (Right arrow)")
        .build();
    let index_label = gtk4::Label::new(Some("0 / 0"));
    index_label.add_css_class("dim-label");
    index_label.set_margin_start(4);
    index_label.set_margin_end(4);

    let pips_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    pips_box.set_valign(gtk4::Align::Center);

    let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);

    let save_btn = gtk4::Button::builder()
        .label("Save Copy…")
        .tooltip_text("Export high-resolution JPEG copy")
        .build();
    let apply_btn = gtk4::Button::builder().label("Set as Wallpaper").build();
    apply_btn.add_css_class("suggested-action");
    apply_btn.add_css_class("pill");

    nav_bar.append(&prev_btn);
    nav_bar.append(&index_label);
    nav_bar.append(&next_btn);
    nav_bar.append(&pips_box);
    nav_bar.append(&spacer);
    nav_bar.append(&save_btn);
    nav_bar.append(&apply_btn);
    home_box.append(&nav_bar);

    // Home metadata card
    let meta_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    meta_card.add_css_class("card");
    meta_card.add_css_class("meta-card");

    let meta_top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let headline_label = gtk4::Label::new(None);
    headline_label.set_xalign(0.0);
    headline_label.set_hexpand(true);
    headline_label.set_wrap(true);
    headline_label.add_css_class("title-4");

    let date_badge = gtk4::Label::new(None);
    date_badge.add_css_class("date-badge");
    date_badge.set_valign(gtk4::Align::Start);

    meta_top.append(&headline_label);
    meta_top.append(&date_badge);

    let title_label = gtk4::Label::new(None);
    title_label.set_xalign(0.0);
    title_label.set_wrap(true);
    title_label.set_selectable(true);
    title_label.add_css_class("title-2");

    let description_label = gtk4::Label::new(None);
    description_label.set_xalign(0.0);
    description_label.set_wrap(true);
    description_label.set_selectable(true);

    let copyright_label = gtk4::Label::new(None);
    copyright_label.set_xalign(0.0);
    copyright_label.set_wrap(true);
    copyright_label.add_css_class("dim-label");
    copyright_label.add_css_class("caption");

    let links_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    links_box.set_margin_top(4);
    let learn_more_btn = gtk4::Button::builder().label("Learn More on Bing").build();
    let quiz_btn = gtk4::Button::builder().label("Bing Homepage Quiz").build();
    links_box.append(&learn_more_btn);
    links_box.append(&quiz_btn);

    meta_card.append(&meta_top);
    meta_card.append(&title_label);
    meta_card.append(&description_label);
    meta_card.append(&copyright_label);
    meta_card.append(&links_box);
    home_box.append(&meta_card);

    home_clamp.set_child(Some(&home_box));
    home_scroll.set_child(Some(&home_clamp));

    let home_page = view_stack.add_titled(&home_scroll, Some("home"), "Home");
    home_page.set_icon_name(Some("go-home-symbolic"));

    // --- LIBRARY PAGE ---
    let lib_outer = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    lib_outer.set_margin_top(14);
    lib_outer.set_margin_bottom(14);
    lib_outer.set_margin_start(18);
    lib_outer.set_margin_end(18);

    let lib_toolbar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let lib_downloaded_toggle = gtk4::ToggleButton::builder()
        .label("Downloaded")
        .tooltip_text("Browse offline downloaded wallpapers")
        .build();
    let lib_refresh_btn = gtk4::Button::from_icon_name("view-refresh-symbolic");
    lib_refresh_btn.set_tooltip_text(Some("Reload gallery"));

    let lib_status_label = gtk4::Label::new(None);
    lib_status_label.add_css_class("dim-label");
    lib_status_label.set_hexpand(true);
    lib_status_label.set_xalign(1.0);

    lib_toolbar.append(&lib_downloaded_toggle);
    lib_toolbar.append(&lib_refresh_btn);
    lib_toolbar.append(&lib_status_label);

    let lib_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();
    let lib_flowbox = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .homogeneous(true)
        .column_spacing(12)
        .row_spacing(12)
        .min_children_per_line(2)
        .max_children_per_line(4)
        .valign(gtk4::Align::Start)
        .build();
    lib_scroll.set_child(Some(&lib_flowbox));

    lib_outer.append(&lib_toolbar);
    lib_outer.append(&lib_scroll);

    let lib_page = view_stack.add_titled(&lib_outer, Some("library"), "Library");
    lib_page.set_icon_name(Some("view-grid-symbolic"));

    // --- SETTINGS PAGE ---
    let prefs_page = adw::PreferencesPage::new();

    let daily_group = adw::PreferencesGroup::builder()
        .title("Daily Wallpaper")
        .description("Choose your region and automatic daily update schedule.")
        .build();

    let set_daily_switch = adw::SwitchRow::builder()
        .title("Daily Auto-Refresh")
        .subtitle("Automatically download and apply today's wallpaper")
        .build();
    let market_labels: Vec<&str> = SUPPORTED_MARKETS.iter().map(|(_, label)| *label).collect();
    let set_market_combo = adw::ComboRow::builder()
        .title("Region / Market")
        .subtitle("Regional feed used for daily Bing Image of the Day")
        .model(&gtk4::StringList::new(&market_labels))
        .build();

    daily_group.add(&set_daily_switch);
    daily_group.add(&set_market_combo);

    let appearance_group = adw::PreferencesGroup::builder()
        .title("Desktop &amp; Appearance")
        .build();

    let fit_labels: Vec<&str> = FitMode::ALL.iter().map(|f| f.display_label()).collect();
    let set_fit_combo = adw::ComboRow::builder()
        .title("Wallpaper Fit")
        .subtitle("How the wallpaper fills your screen")
        .model(&gtk4::StringList::new(&fit_labels))
        .build();
    let set_lockscreen_switch = adw::SwitchRow::builder()
        .title("Update Lock Screen")
        .subtitle("Also set the screensaver/lock screen wallpaper when supported")
        .build();

    appearance_group.add(&set_fit_combo);
    appearance_group.add(&set_lockscreen_switch);

    let system_group = adw::PreferencesGroup::builder()
        .title("System &amp; Storage")
        .build();

    let set_autostart_switch = adw::SwitchRow::builder()
        .title("Start on Login")
        .subtitle("Launch minimized to the system tray when logging in")
        .build();
    let set_cache_spin = adw::SpinRow::with_range(5.0, 200.0, 5.0);
    set_cache_spin.set_title("Max Cached Wallpapers");
    set_cache_spin.set_subtitle("Older downloaded wallpapers above this limit are pruned");

    let storage_row = adw::ActionRow::builder()
        .title("Wallpaper Cache")
        .subtitle(wallpapers_dir().display().to_string())
        .build();
    let open_folder_btn = gtk4::Button::builder()
        .label("Open Folder")
        .valign(gtk4::Align::Center)
        .build();
    let clear_cache_btn = gtk4::Button::builder()
        .label("Clear Cache")
        .valign(gtk4::Align::Center)
        .build();
    clear_cache_btn.add_css_class("destructive-action");
    storage_row.add_suffix(&open_folder_btn);
    storage_row.add_suffix(&clear_cache_btn);

    system_group.add(&set_autostart_switch);
    system_group.add(&set_cache_spin);
    system_group.add(&storage_row);

    prefs_page.add(&daily_group);
    prefs_page.add(&appearance_group);
    prefs_page.add(&system_group);

    let settings_page = view_stack.add_titled(&prefs_page, Some("settings"), "Settings");
    settings_page.set_icon_name(Some("emblem-system-symbolic"));

    root_box.append(&header);
    root_box.append(&view_stack);
    toast_overlay.set_child(Some(&root_box));
    window.set_content(Some(&toast_overlay));

    let refs = UiRefs {
        app: app.clone(),
        window,
        toast_overlay,
        view_stack,
        hero_picture,
        hero_spinner,
        prev_btn,
        next_btn,
        index_label,
        pips_box,
        apply_btn,
        save_btn,
        refresh_btn: refresh_header_btn,
        headline_label,
        title_label,
        date_badge,
        description_label,
        copyright_label,
        learn_more_btn,
        quiz_btn,
        lib_downloaded_toggle,
        lib_flowbox,
        lib_status_label,
        set_daily_switch,
        set_market_combo,
        set_fit_combo,
        set_lockscreen_switch,
        set_autostart_switch,
        set_cache_spin,
    };

    // Wire auxiliary buttons directly
    {
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        lib_refresh_btn.connect_clicked(move |_| {
            trigger_fetch_wallpapers(&state, &ui_tx, false);
        });
    }
    open_folder_btn.connect_clicked(|_| {
        open_folder(&wallpapers_dir());
    });
    {
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        clear_cache_btn.connect_clicked(move |_| {
            let keep = state.borrow().config.last_applied_path.clone();
            let mut lib = state.borrow().library.clone();
            let tx = ui_tx.clone();
            thread::spawn(move || {
                if let Ok(removed) =
                    lib.clear_cache(&wallpapers_dir(), &thumbs_dir(), keep.as_deref())
                {
                    let _ = tx.try_send(UiEvent::CacheCleared(removed));
                }
            });
        });
    }

    refs
}

fn wire_events(refs: &UiRefs, state: &Rc<RefCell<AppState>>, ui_tx: &Sender<UiEvent>) {
    // Lazy-render Home or Library when switching tabs
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        refs.view_stack.connect_visible_child_name_notify(move |_| {
            ensure_visible_views_rendered(&refs_c, &state_c, &tx_c);
        });
    }

    // Refresh button
    {
        let state = state.clone();
        let ui_tx = ui_tx.clone();
        refs.refresh_btn.connect_clicked(move |_| {
            trigger_fetch_wallpapers(&state, &ui_tx, false);
        });
    }

    // Prev / Next buttons
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        refs.prev_btn.connect_clicked(move |_| {
            step_wallpaper(&refs_c, &state_c, &tx_c, -1, false);
        });
    }
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        refs.next_btn.connect_clicked(move |_| {
            step_wallpaper(&refs_c, &state_c, &tx_c, 1, false);
        });
    }

    // Apply button
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        refs.apply_btn.connect_clicked(move |_| {
            apply_current_wallpaper(&refs_c, &state_c, &tx_c, false);
        });
    }

    // Save Copy button
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        refs.save_btn.connect_clicked(move |_| {
            save_current_copy(&refs_c, &state_c, &tx_c);
        });
    }

    // Learn More & Quiz links
    {
        let state_c = state.clone();
        refs.learn_more_btn.connect_clicked(move |_| {
            if let Some(item) = current_wallpaper(&state_c.borrow()) {
                open_url(&item.copyright_link);
            }
        });
    }
    {
        let state_c = state.clone();
        refs.quiz_btn.connect_clicked(move |_| {
            if let Some(item) = current_wallpaper(&state_c.borrow()) {
                open_url(&item.quiz_link);
            }
        });
    }

    // Library Downloaded toggle
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.lib_downloaded_toggle.connect_toggled(move |btn| {
            if syncing.get() {
                return;
            }
            let active = btn.is_active();
            {
                let mut st = state_c.borrow_mut();
                st.showing_downloaded = active;
                if active {
                    st.wallpapers = st.library.list_downloaded();
                    st.current_index = 0;
                }
            }
            if active {
                render_home_or_mark(&refs_c, &state_c, &tx_c, false);
                render_library_or_mark(&refs_c, &state_c, &tx_c);
            } else {
                trigger_fetch_wallpapers(&state_c, &tx_c, false);
            }
        });
    }

    // Settings controls
    {
        let state_c = state.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_daily_switch.connect_active_notify(move |row| {
            if syncing.get() {
                return;
            }
            let mut st = state_c.borrow_mut();
            st.config.daily_refresh = row.is_active();
            persist_config(&st);
            sync_tray_state(&st);
        });
    }
    {
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_market_combo.connect_selected_notify(move |row| {
            if syncing.get() {
                return;
            }
            let idx = row.selected() as usize;
            let changed = {
                let mut st = state_c.borrow_mut();
                if let Some((code, _)) = SUPPORTED_MARKETS.get(idx) {
                    st.config.market = (*code).to_string();
                    persist_config(&st);
                    true
                } else {
                    false
                }
            };
            if changed {
                trigger_fetch_wallpapers(&state_c, &tx_c, false);
            }
        });
    }
    {
        let state_c = state.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_fit_combo.connect_selected_notify(move |row| {
            if syncing.get() {
                return;
            }
            let idx = row.selected() as usize;
            let mut st = state_c.borrow_mut();
            if let Some(fit) = FitMode::ALL.get(idx).copied() {
                st.config.fit_mode = fit;
                persist_config(&st);
            }
        });
    }
    {
        let state_c = state.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_lockscreen_switch
            .connect_active_notify(move |row| {
                if syncing.get() {
                    return;
                }
                let mut st = state_c.borrow_mut();
                st.config.set_lock_screen = row.is_active();
                persist_config(&st);
            });
    }
    {
        let refs_c = refs.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_autostart_switch.connect_active_notify(move |row| {
            if syncing.get() {
                return;
            }
            if let Err(err) = set_autostart(row.is_active()) {
                show_toast(&refs_c, &format!("Autostart update failed: {err}"));
            }
        });
    }
    {
        let state_c = state.clone();
        let syncing = state.borrow().syncing_controls.clone();
        refs.set_cache_spin.connect_value_notify(move |spin| {
            if syncing.get() {
                return;
            }
            let mut st = state_c.borrow_mut();
            st.config.max_cached_wallpapers = spin.value().round().max(5.0) as usize;
            persist_config(&st);
        });
    }

    // Keyboard shortcuts: Ctrl+Q quit, Ctrl+R refresh, Left/Right on Home tab
    let key_ctrl = gtk4::EventControllerKey::new();
    {
        let refs_c = refs.clone();
        let state_c = state.clone();
        let tx_c = ui_tx.clone();
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            if mods.contains(gdk::ModifierType::CONTROL_MASK) {
                match key {
                    gdk::Key::q | gdk::Key::Q => {
                        quit_app(&refs_c, &state_c);
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::r | gdk::Key::R => {
                        trigger_fetch_wallpapers(&state_c, &tx_c, false);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            } else if refs_c.view_stack.visible_child_name().as_deref() == Some("home") {
                match key {
                    gdk::Key::Left => {
                        step_wallpaper(&refs_c, &state_c, &tx_c, -1, false);
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::Right => {
                        step_wallpaper(&refs_c, &state_c, &tx_c, 1, false);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
    }
    refs.window.add_controller(key_ctrl);
}

fn handle_ui_event(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    ev: UiEvent,
) {
    match ev {
        UiEvent::WallpapersLoaded {
            seq,
            market,
            items,
            auto_apply_latest,
        } => {
            let should_auto_apply = {
                let mut st = state.borrow_mut();
                if seq != st.request_seq
                    || !st.config.market.eq_ignore_ascii_case(&market)
                    || st.showing_downloaded
                {
                    return;
                }
                let prev_viewed_id = st.wallpapers.get(st.current_index).map(|w| w.id.clone());
                st.wallpapers = items.clone();

                let should_auto = if auto_apply_latest && !items.is_empty() {
                    let latest = &items[0];
                    st.config.last_auto_applied_id.as_deref() != Some(latest.id.as_str())
                } else {
                    false
                };

                if should_auto {
                    st.current_index = 0;
                } else {
                    let matched_idx = st
                        .config
                        .last_applied_id
                        .as_deref()
                        .and_then(|id| items.iter().position(|w| w.id == id))
                        .or_else(|| {
                            prev_viewed_id
                                .as_deref()
                                .and_then(|id| items.iter().position(|w| w.id == id))
                        })
                        .unwrap_or(0);
                    st.current_index = matched_idx;
                }
                should_auto
            };

            sync_settings_widgets(refs, state);
            render_home_or_mark(refs, state, ui_tx, should_auto_apply);
            render_library_or_mark(refs, state, ui_tx);
            sync_tray_state(&state.borrow());

            if should_auto_apply {
                apply_current_wallpaper(refs, state, ui_tx, true);
            } else {
                maybe_prefetch_adjacent(state);
            }
        }
        UiEvent::WallpapersError { seq, message } => {
            if seq != state.borrow().request_seq {
                return;
            }
            refs.hero_spinner.set_visible(false);
            refs.hero_spinner.stop();
            show_toast(refs, &format!("Offline or fetch failed: {message}"));
            let mut st = state.borrow_mut();
            if st.wallpapers.is_empty() {
                st.wallpapers = st.library.list_downloaded();
                drop(st);
                render_home_or_mark(refs, state, ui_tx, false);
                render_library_or_mark(refs, state, ui_tx);
            }
        }
        UiEvent::PreviewDownloaded { id, path } => {
            let is_current = {
                let mut st = state.borrow_mut();
                st.preview_inflight.remove(&id);
                let updated_item = if let Some(item) = st.wallpapers.iter_mut().find(|w| w.id == id)
                {
                    item.local_path = Some(path.clone());
                    Some(item.clone())
                } else {
                    None
                };
                if let Some(ref item) = updated_item {
                    st.library.upsert_item(item);
                    persist_library(&st);
                }
                current_wallpaper(&st).map(|c| c.id == id).unwrap_or(false)
            };
            if is_current && refs.window.is_visible() {
                request_hero_decode(refs, state, &id, &path);
                refs.hero_spinner.set_visible(false);
                refs.hero_spinner.stop();
            }
        }
        UiEvent::PreviewError { id, message } => {
            let is_current = {
                let mut st = state.borrow_mut();
                st.preview_inflight.remove(&id);
                current_wallpaper(&st).map(|c| c.id == id).unwrap_or(false)
            };
            if is_current {
                refs.hero_spinner.set_visible(false);
                refs.hero_spinner.stop();
                show_toast(refs, &format!("Preview download failed: {message}"));
            }
        }
        UiEvent::PrefetchFinished { id, path } => {
            let mut st = state.borrow_mut();
            st.prefetch_inflight.remove(&id);
            if let Some(path) = path {
                let updated = if let Some(item) = st.wallpapers.iter_mut().find(|w| w.id == id) {
                    item.local_path = Some(path);
                    Some(item.clone())
                } else {
                    None
                };
                if let Some(ref item) = updated {
                    st.library.upsert_item(item);
                    persist_library(&st);
                }
            }
        }
        UiEvent::ThumbnailDownloaded { seq, id, path } => {
            if seq != state.borrow().gallery_seq.load(Ordering::Relaxed) {
                return;
            }
            if let Some(pic) = state.borrow().thumb_widgets.get(&id).cloned() {
                set_thumbnail_from_path(&pic, &path);
            }
        }
        UiEvent::HeroDecoded {
            seq,
            id,
            width,
            height,
            stride,
            has_alpha,
            bytes,
        } => {
            let valid = {
                let st = state.borrow();
                seq == st.hero_decode_seq.load(Ordering::Relaxed)
                    && refs.window.is_visible()
                    && current_wallpaper(&st).map(|c| c.id == id).unwrap_or(false)
            };
            if valid {
                let format = if has_alpha {
                    gdk::MemoryFormat::R8g8b8a8
                } else {
                    gdk::MemoryFormat::R8g8b8
                };
                let tex = gdk::MemoryTexture::new(width, height, format, &bytes, stride);
                refs.hero_picture.set_paintable(Some(&tex));
            }
        }
        UiEvent::WallpaperApplied {
            seq,
            item,
            path,
            from_auto_refresh,
        } => {
            if seq != state.borrow().apply_seq.load(Ordering::SeqCst) {
                return;
            }
            refs.hero_spinner.set_visible(false);
            refs.hero_spinner.stop();

            let (max_cached, matches_current, keep_ids) = {
                let mut st = state.borrow_mut();
                st.pending_apply_id = None;
                let mut saved_item = (*item).clone();
                saved_item.local_path = Some(path.clone());
                st.library.upsert_item(&saved_item);
                persist_library(&st);

                if let Some(w) = st.wallpapers.iter_mut().find(|w| w.id == saved_item.id) {
                    w.local_path = Some(path.clone());
                }

                st.config.last_applied_id = Some(saved_item.id.clone());
                if from_auto_refresh {
                    st.config.last_auto_applied_id = Some(saved_item.id.clone());
                }
                st.config.last_applied_date = Some(saved_item.startdate.clone());
                st.config.last_applied_path = Some(path.clone());
                persist_config(&st);

                sync_tray_state(&st);
                let matches_current = current_wallpaper(&st)
                    .map(|c| c.id == saved_item.id)
                    .unwrap_or(false);
                let mut keep_ids = st.library.entry_ids();
                for w in &st.wallpapers {
                    keep_ids.insert(w.id.clone());
                }
                (st.config.max_cached_wallpapers, matches_current, keep_ids)
            };

            if matches_current && refs.window.is_visible() {
                request_hero_decode(refs, state, &item.id, &path);
            }

            // Prune wallpaper and orphaned thumbnail files in background and sync library on main thread.
            {
                let keep = path.clone();
                let tx = ui_tx.clone();
                thread::spawn(move || {
                    if let Ok(removed_paths) =
                        prune_wallpaper_files(&wallpapers_dir(), max_cached, Some(&keep))
                        && !removed_paths.is_empty()
                    {
                        let _ = tx.try_send(UiEvent::CachePruned(removed_paths));
                    }
                    let _ = prune_orphaned_thumbnails(&thumbs_dir(), &keep_ids);
                });
            }

            render_home_or_mark(refs, state, ui_tx, false);
            maybe_prefetch_adjacent(state);
            if !from_auto_refresh && refs.window.is_visible() {
                show_toast(refs, &format!("Applied: {}", item.title));
            }
        }
        UiEvent::ApplyError { seq, message } => {
            {
                let mut st = state.borrow_mut();
                if seq != st.apply_seq.load(Ordering::SeqCst) {
                    return;
                }
                st.pending_apply_id = None;
            }
            refs.hero_spinner.set_visible(false);
            refs.hero_spinner.stop();
            show_toast(refs, &format!("Failed to set wallpaper: {message}"));
        }
        UiEvent::CopySaved(result) => match result {
            Ok(dest) => show_toast(refs, &format!("Saved to {}", dest.display())),
            Err(err) => show_toast(refs, &format!("Save failed: {err}")),
        },
        UiEvent::CachePruned(removed_paths) => {
            let mut st = state.borrow_mut();
            st.library.remove_paths(&removed_paths);
            persist_library(&st);
        }
        UiEvent::CacheCleared(removed) => {
            {
                let mut st = state.borrow_mut();
                st.library = LibraryStore::load().unwrap_or_default();
                if st.showing_downloaded {
                    st.wallpapers = st.library.list_downloaded();
                    st.current_index = 0;
                }
            }
            render_home_or_mark(refs, state, ui_tx, false);
            render_library_or_mark(refs, state, ui_tx);
            show_toast(refs, &format!("Cleared {removed} cached file(s)"));
        }
    }
}

fn handle_tray_command(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    cmd: TrayCommand,
) {
    match cmd {
        TrayCommand::ShowWindow(token) => {
            if let Some(tok) = token {
                refs.window.set_startup_id(&tok);
            }
            refs.window.present();
            ensure_visible_views_rendered(refs, state, ui_tx);
        }
        TrayCommand::NextWallpaper => {
            step_wallpaper(refs, state, ui_tx, 1, true);
        }
        TrayCommand::PrevWallpaper => {
            step_wallpaper(refs, state, ui_tx, -1, true);
        }
        TrayCommand::RefreshNow => {
            trigger_fetch_wallpapers(state, ui_tx, true);
        }
        TrayCommand::ToggleDailyRefresh(enabled) => {
            {
                let mut st = state.borrow_mut();
                st.config.daily_refresh = enabled;
                persist_config(&st);
                sync_tray_state(&st);
            }
            sync_settings_widgets(refs, state);
        }
        TrayCommand::OpenLearnMore => {
            if let Some(item) = current_wallpaper(&state.borrow()) {
                open_url(&item.copyright_link);
            }
        }
        TrayCommand::Quit => {
            quit_app(refs, state);
        }
    }
}

fn quit_app(refs: &UiRefs, state: &Rc<RefCell<AppState>>) {
    let persist_join = {
        let mut st = state.borrow_mut();
        st.hold_guard.take();
        st.tray.take();
        st.persist_tx.take();
        st.persist_join.take()
    };
    if let Some(handle) = persist_join {
        let _ = handle.join();
    }
    refs.app.quit();
}

fn trigger_fetch_wallpapers(
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    auto_apply_latest: bool,
) {
    let (seq, client, market) = {
        let mut st = state.borrow_mut();
        st.request_seq += 1;
        (st.request_seq, st.client.clone(), st.config.market.clone())
    };
    let tx = ui_tx.clone();
    thread::spawn(move || match client.fetch_wallpapers(&market) {
        Ok(items) => {
            let _ = tx.try_send(UiEvent::WallpapersLoaded {
                seq,
                market,
                items,
                auto_apply_latest,
            });
        }
        Err(err) => {
            let _ = tx.try_send(UiEvent::WallpapersError {
                seq,
                message: format!("{err:#}"),
            });
        }
    });
}

fn step_wallpaper(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    delta: isize,
    and_apply: bool,
) {
    let should_fetch = {
        let mut st = state.borrow_mut();
        if st.wallpapers.len() <= 1 {
            let offline = st.library.list_downloaded();
            if offline.len() > st.wallpapers.len() {
                st.wallpapers = offline;
            }
        }
        let anchor = st
            .pending_apply_id
            .as_deref()
            .or(st.config.last_applied_id.as_deref());
        let next = compute_next_index(&st.wallpapers, st.current_index, anchor, delta, and_apply);
        match next {
            Some(idx) => {
                st.current_index = idx;
                false
            }
            None => true,
        }
    };
    if should_fetch {
        trigger_fetch_wallpapers(state, ui_tx, false);
        return;
    }
    render_home_or_mark(refs, state, ui_tx, and_apply);
    sync_tray_state(&state.borrow());
    if and_apply {
        apply_current_wallpaper(refs, state, ui_tx, false);
        maybe_prefetch_adjacent(state);
    }
}

fn apply_current_wallpaper(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    from_auto_refresh: bool,
) {
    let Some(item) = current_wallpaper(&state.borrow()) else {
        return;
    };
    apply_specific_wallpaper(refs, state, ui_tx, item, from_auto_refresh);
}

fn apply_specific_wallpaper(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    item: WallpaperItem,
    from_auto_refresh: bool,
) {
    refs.hero_spinner.set_visible(true);
    refs.hero_spinner.start();

    let (client, fit, lock_screen, cached_path, seq_ref, my_seq) = {
        let mut st = state.borrow_mut();
        let my_seq = st.apply_seq.fetch_add(1, Ordering::SeqCst) + 1;
        st.pending_apply_id = Some(item.id.clone());
        (
            st.client.clone(),
            st.config.fit_mode,
            st.config.set_lock_screen,
            confined_cached_path(&st, &item),
            st.apply_seq.clone(),
            my_seq,
        )
    };
    let tx = ui_tx.clone();
    thread::spawn(move || {
        let path_res = match cached_path {
            Some(p) if p.is_file() => Ok(p),
            _ => client.download_wallpaper(&item, &wallpapers_dir()),
        };
        let res = match path_res {
            Ok(path) => {
                // Skip applying if the user already triggered a newer Next/Prev/Apply action.
                if my_seq != seq_ref.load(Ordering::SeqCst) {
                    return;
                }
                apply_wallpaper(&path, fit, lock_screen).map(|()| path)
            }
            Err(err) => Err(err),
        };
        match res {
            Ok(path) => {
                let _ = tx.try_send(UiEvent::WallpaperApplied {
                    seq: my_seq,
                    item: Box::new(item),
                    path,
                    from_auto_refresh,
                });
            }
            Err(err) => {
                let _ = tx.try_send(UiEvent::ApplyError {
                    seq: my_seq,
                    message: format!("{err:#}"),
                });
            }
        }
    });
}

fn save_current_copy(refs: &UiRefs, state: &Rc<RefCell<AppState>>, ui_tx: &Sender<UiEvent>) {
    let Some(item) = current_wallpaper(&state.borrow()) else {
        return;
    };
    let suggested = format!("{}.jpg", item.id);
    let dialog = gtk4::FileDialog::builder()
        .title("Save Wallpaper Copy")
        .initial_name(&suggested)
        .build();

    let state_c = state.clone();
    let tx_c = ui_tx.clone();
    dialog.save(Some(&refs.window), gio::Cancellable::NONE, move |res| {
        let Ok(file) = res else {
            return;
        };
        let Some(dest) = file.path() else {
            return;
        };
        let (client, cached) = {
            let st = state_c.borrow();
            (st.client.clone(), confined_cached_path(&st, &item))
        };

        let item_c = item.clone();
        let tx = tx_c.clone();
        thread::spawn(move || {
            let copy_res = (|| -> Result<PathBuf> {
                let src = match cached {
                    Some(p) => p,
                    None => client.download_wallpaper(&item_c, &wallpapers_dir())?,
                };
                fs::copy(&src, &dest)?;
                Ok(dest)
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.try_send(UiEvent::CopySaved(copy_res));
        });
    });
}

fn render_home(refs: &UiRefs, state: &Rc<RefCell<AppState>>, ui_tx: &Sender<UiEvent>) {
    render_home_inner(refs, state, ui_tx, false);
}

fn render_home_inner(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    skip_preview_download: bool,
) {
    let (item_opt, idx, total, active_id) = {
        let st = state.borrow();
        let total = st.wallpapers.len();
        let idx = if total == 0 {
            0
        } else {
            st.current_index.min(total - 1)
        };
        (
            st.wallpapers.get(idx).cloned(),
            idx,
            total,
            st.config.last_applied_id.clone(),
        )
    };

    // Rebuild pips
    while let Some(child) = refs.pips_box.first_child() {
        refs.pips_box.remove(&child);
    }
    for i in 0..total.min(12) {
        let dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        dot.set_size_request(8, 8);
        dot.add_css_class(if i == idx { "pip-active" } else { "pip-dot" });
        refs.pips_box.append(&dot);
    }

    let Some(item) = item_opt else {
        refs.index_label.set_text("0 / 0");
        refs.prev_btn.set_sensitive(false);
        refs.next_btn.set_sensitive(false);
        refs.apply_btn.set_sensitive(false);
        refs.save_btn.set_sensitive(false);
        refs.headline_label.set_text("No wallpapers loaded");
        refs.title_label
            .set_text("Check your connection or refresh");
        refs.date_badge.set_visible(false);
        refs.description_label.set_text("");
        refs.copyright_label.set_text("");
        refs.learn_more_btn.set_visible(false);
        refs.quiz_btn.set_visible(false);
        refs.hero_picture
            .set_paintable(Option::<&gdk::Paintable>::None);
        return;
    };

    refs.index_label
        .set_text(&format!("{} / {}", idx + 1, total));
    refs.prev_btn.set_sensitive(total > 1);
    refs.next_btn.set_sensitive(total > 1);
    refs.apply_btn.set_sensitive(true);
    refs.save_btn.set_sensitive(true);

    let is_applied = active_id.as_deref() == Some(item.id.as_str());
    refs.apply_btn.set_label(if is_applied {
        "Current Wallpaper ✓"
    } else {
        "Set as Wallpaper"
    });

    if item.headline.trim().is_empty() {
        refs.headline_label.set_visible(false);
    } else {
        refs.headline_label.set_visible(true);
        refs.headline_label.set_text(&item.headline);
    }

    refs.title_label.set_text(if item.title.trim().is_empty() {
        "Dayscape"
    } else {
        &item.title
    });

    if item.full_date_string.trim().is_empty() {
        refs.date_badge.set_visible(false);
    } else {
        refs.date_badge.set_visible(true);
        refs.date_badge.set_text(&item.full_date_string);
    }

    if item.description.trim().is_empty() {
        refs.description_label.set_visible(false);
    } else {
        refs.description_label.set_visible(true);
        refs.description_label.set_text(&item.description);
    }

    if item.copyright_text.trim().is_empty() {
        refs.copyright_label.set_visible(false);
    } else {
        refs.copyright_label.set_visible(true);
        refs.copyright_label.set_text(&item.copyright_text);
    }

    refs.learn_more_btn
        .set_visible(!item.copyright_link.trim().is_empty());
    refs.quiz_btn.set_visible(!item.quiz_link.trim().is_empty());

    // Load preview from local cache or download in background
    let local_opt = confined_cached_path(&state.borrow(), &item);

    if let Some(local) = local_opt {
        request_hero_decode(refs, state, &item.id, &local);
        refs.hero_spinner.set_visible(false);
        refs.hero_spinner.stop();
    } else {
        // Check if thumbnail exists for instant placeholder while UHD downloads
        let thumb_candidate = thumbs_dir().join(format!("{}_thumb.jpg", item.id));
        if thumb_candidate.is_file() {
            set_thumbnail_from_path(&refs.hero_picture, &thumb_candidate);
        } else {
            refs.hero_picture
                .set_paintable(Option::<&gdk::Paintable>::None);
        }
        if skip_preview_download {
            refs.hero_spinner.set_visible(true);
            refs.hero_spinner.start();
            return;
        }
        refs.hero_spinner.set_visible(true);
        refs.hero_spinner.start();

        let should_spawn = state.borrow_mut().preview_inflight.insert(item.id.clone());
        if should_spawn {
            let client = state.borrow().client.clone();
            let tx = ui_tx.clone();
            thread::spawn(
                move || match client.download_wallpaper(&item, &wallpapers_dir()) {
                    Ok(path) => {
                        let _ = tx.try_send(UiEvent::PreviewDownloaded { id: item.id, path });
                    }
                    Err(err) => {
                        let _ = tx.try_send(UiEvent::PreviewError {
                            id: item.id,
                            message: format!("{err:#}"),
                        });
                    }
                },
            );
        }
    }
}

fn render_library(refs: &UiRefs, state: &Rc<RefCell<AppState>>, ui_tx: &Sender<UiEvent>) {
    while let Some(child) = refs.lib_flowbox.first_child() {
        refs.lib_flowbox.remove(&child);
    }

    let (items, showing_downloaded, client, seq, thumb_tx) = {
        let mut st = state.borrow_mut();
        st.thumb_widgets.clear();
        let seq = st.gallery_seq.fetch_add(1, Ordering::Relaxed) + 1;
        (
            st.wallpapers.clone(),
            st.showing_downloaded,
            st.client.clone(),
            seq,
            st.thumb_tx.clone(),
        )
    };

    refs.lib_status_label.set_text(&format!(
        "{} wallpaper(s){}",
        items.len(),
        if showing_downloaded { " (offline)" } else { "" }
    ));

    for (idx, item) in items.into_iter().enumerate() {
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        card.add_css_class("card");
        card.add_css_class("lib-card");
        card.set_size_request(240, -1);

        let pic = gtk4::Picture::new();
        pic.set_content_fit(gtk4::ContentFit::Cover);
        pic.set_size_request(240, 135);
        pic.set_can_shrink(true);
        pic.add_css_class("lib-thumb");

        let title = gtk4::Label::new(Some(if item.title.trim().is_empty() {
            "Dayscape"
        } else {
            &item.title
        }));
        title.set_xalign(0.0);
        title.set_lines(2);
        title.set_wrap(true);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        title.add_css_class("heading");

        let subtitle = gtk4::Label::new(Some(&item.full_date_string));
        subtitle.set_xalign(0.0);
        subtitle.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        subtitle.add_css_class("dim-label");
        subtitle.add_css_class("caption");

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let preview_btn = gtk4::Button::builder()
            .label("Preview")
            .hexpand(true)
            .build();
        let apply_btn = gtk4::Button::builder().label("Apply").hexpand(true).build();
        apply_btn.add_css_class("suggested-action");

        btn_row.append(&preview_btn);
        btn_row.append(&apply_btn);

        card.append(&pic);
        card.append(&title);
        card.append(&subtitle);
        card.append(&btn_row);
        refs.lib_flowbox.insert(&card, -1);

        {
            let refs_c = refs.clone();
            let state_c = state.clone();
            let tx_c = ui_tx.clone();
            preview_btn.connect_clicked(move |_| {
                {
                    let mut st = state_c.borrow_mut();
                    if idx < st.wallpapers.len() {
                        st.current_index = idx;
                    }
                }
                render_home(&refs_c, &state_c, &tx_c);
                refs_c.view_stack.set_visible_child_name("home");
            });
        }
        {
            let refs_c = refs.clone();
            let state_c = state.clone();
            let tx_c = ui_tx.clone();
            let item_c = item.clone();
            apply_btn.connect_clicked(move |_| {
                {
                    let mut st = state_c.borrow_mut();
                    if idx < st.wallpapers.len() {
                        st.current_index = idx;
                    }
                }
                apply_specific_wallpaper(&refs_c, &state_c, &tx_c, item_c.clone(), false);
            });
        }

        // Load scaled thumbnail from disk or dispatch to bounded worker pool
        let thumb_opt = safe_file_stem(&item.id)
            .ok()
            .map(|stem| thumbs_dir().join(format!("{stem}_thumb.jpg")))
            .filter(|p| is_confined_regular_file(p, &thumbs_dir()));
        if let Some(thumb_path) = thumb_opt {
            set_thumbnail_from_path(&pic, &thumb_path);
        } else if let Some(local) = item
            .local_path
            .as_ref()
            .filter(|p| is_confined_regular_file(p, &wallpapers_dir()))
        {
            set_thumbnail_from_path(&pic, local);
        } else {
            state
                .borrow_mut()
                .thumb_widgets
                .insert(item.id.clone(), pic.clone());
            let _ = thumb_tx.try_send(ThumbJob {
                seq,
                item,
                client: client.clone(),
            });
        }
    }
}

fn ensure_visible_views_rendered(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
) {
    if !refs.window.is_visible() {
        return;
    }
    let is_lib_tab = refs.view_stack.visible_child_name().as_deref() == Some("library");
    let (need_home, need_lib) = {
        let mut st = state.borrow_mut();
        let h = st.home_dirty;
        let l = is_lib_tab && st.library_dirty;
        if h {
            st.home_dirty = false;
        }
        if l {
            st.library_dirty = false;
        }
        (h, l)
    };
    if need_home {
        render_home(refs, state, ui_tx);
    }
    if need_lib {
        render_library(refs, state, ui_tx);
    }
}

fn clear_hidden_textures(refs: &UiRefs, state: &Rc<RefCell<AppState>>) {
    refs.hero_picture
        .set_paintable(Option::<&gdk::Paintable>::None);
    while let Some(child) = refs.lib_flowbox.first_child() {
        refs.lib_flowbox.remove(&child);
    }
    let mut st = state.borrow_mut();
    st.thumb_widgets.clear();
    st.gallery_seq.fetch_add(1, Ordering::Relaxed);
    st.hero_decode_seq.fetch_add(1, Ordering::Relaxed);
    st.home_dirty = true;
    st.library_dirty = true;
}

fn render_home_or_mark(
    refs: &UiRefs,
    state: &Rc<RefCell<AppState>>,
    ui_tx: &Sender<UiEvent>,
    skip_preview_download: bool,
) {
    if refs.window.is_visible() {
        state.borrow_mut().home_dirty = false;
        render_home_inner(refs, state, ui_tx, skip_preview_download);
    } else {
        state.borrow_mut().home_dirty = true;
    }
}

fn render_library_or_mark(refs: &UiRefs, state: &Rc<RefCell<AppState>>, ui_tx: &Sender<UiEvent>) {
    let is_lib_tab = refs.view_stack.visible_child_name().as_deref() == Some("library");
    if refs.window.is_visible() && is_lib_tab {
        state.borrow_mut().library_dirty = false;
        render_library(refs, state, ui_tx);
    } else {
        state.borrow_mut().library_dirty = true;
    }
}

fn confined_cached_path(st: &AppState, item: &WallpaperItem) -> Option<PathBuf> {
    let wp_dir = wallpapers_dir();
    item.local_path
        .clone()
        .filter(|p| is_confined_regular_file(p, &wp_dir))
        .or_else(|| st.library.get_local_path(&item.id))
        .or_else(|| {
            safe_file_stem(&item.id)
                .ok()
                .map(|stem| wp_dir.join(format!("{stem}.jpg")))
                .filter(|p| is_confined_regular_file(p, &wp_dir))
        })
}

fn persist_config(st: &AppState) {
    if let Some(tx) = &st.persist_tx {
        let _ = tx.try_send(PersistJob::Config(st.config.clone()));
    } else {
        let _ = st.config.save();
    }
}

fn persist_library(st: &AppState) {
    if let Some(tx) = &st.persist_tx {
        let _ = tx.try_send(PersistJob::Library(st.library.clone()));
    } else {
        let _ = st.library.save();
    }
}

fn request_hero_decode(refs: &UiRefs, state: &Rc<RefCell<AppState>>, item_id: &str, path: &Path) {
    if refs.hero_picture.paintable().is_none()
        && let Ok(stem) = safe_file_stem(item_id)
    {
        let thumb_path = thumbs_dir().join(format!("{stem}_thumb.jpg"));
        if is_confined_regular_file(&thumb_path, &thumbs_dir()) {
            set_thumbnail_from_path(&refs.hero_picture, &thumb_path);
        }
    }
    let st = state.borrow();
    let seq = st.hero_decode_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let _ = st.hero_tx.try_send(HeroDecodeJob {
        seq,
        id: item_id.to_string(),
        path: path.to_path_buf(),
    });
}

fn maybe_prefetch_adjacent(state: &Rc<RefCell<AppState>>) {
    let mut st = state.borrow_mut();
    let anchor = st
        .pending_apply_id
        .as_deref()
        .or(st.config.last_applied_id.as_deref());
    let next_idx = compute_next_index(&st.wallpapers, st.current_index, anchor, 1, true);
    let prev_idx = compute_next_index(&st.wallpapers, st.current_index, anchor, -1, true);

    let mut candidates = Vec::with_capacity(2);
    if let Some(idx) = next_idx {
        candidates.push(idx);
    }
    if let Some(idx) = prev_idx
        && !candidates.contains(&idx)
    {
        candidates.push(idx);
    }

    for idx in candidates {
        let item = st.wallpapers[idx].clone();
        if confined_cached_path(&st, &item).is_some() {
            continue;
        }
        if !st.prefetch_inflight.insert(item.id.clone()) {
            continue;
        }
        let client = st.client.clone();
        let _ = st.prefetch_tx.try_send(PrefetchJob { item, client });
    }
}

fn sync_settings_widgets(refs: &UiRefs, state: &Rc<RefCell<AppState>>) {
    let (
        syncing,
        showing_downloaded,
        market_idx,
        fit_idx,
        daily_refresh,
        set_lock_screen,
        max_cached_wallpapers,
    ) = {
        let st = state.borrow();
        let market_idx = SUPPORTED_MARKETS
            .iter()
            .position(|(code, _)| code.eq_ignore_ascii_case(&st.config.market))
            .unwrap_or(0) as u32;
        let fit_idx = FitMode::ALL
            .iter()
            .position(|f| *f == st.config.fit_mode)
            .unwrap_or(0) as u32;
        (
            st.syncing_controls.clone(),
            st.showing_downloaded,
            market_idx,
            fit_idx,
            st.config.daily_refresh,
            st.config.set_lock_screen,
            st.config.max_cached_wallpapers,
        )
    };

    syncing.set(true);

    refs.lib_downloaded_toggle.set_active(showing_downloaded);

    refs.set_market_combo.set_selected(market_idx);
    refs.set_fit_combo.set_selected(fit_idx);

    refs.set_daily_switch.set_active(daily_refresh);
    refs.set_lockscreen_switch.set_active(set_lock_screen);
    refs.set_autostart_switch.set_active(is_autostart_enabled());
    refs.set_cache_spin.set_value(max_cached_wallpapers as f64);

    syncing.set(false);
}

fn sync_tray_state(st: &AppState) {
    let Some(tray) = &st.tray else {
        return;
    };
    let current = current_wallpaper(st);
    let current_title = current
        .as_ref()
        .map(|i| i.title.clone())
        .unwrap_or_else(|| "Dayscape".to_string());
    let current_date = current
        .as_ref()
        .map(|i| i.full_date_string.clone())
        .unwrap_or_else(|| st.config.last_applied_date.clone().unwrap_or_default());
    let learn_more_url = current
        .as_ref()
        .map(|i| i.copyright_link.clone())
        .unwrap_or_default();
    let daily_refresh = st.config.daily_refresh;

    tray.update_state(TrayState {
        current_title,
        current_date,
        learn_more_url,
        daily_refresh,
    });
}

fn current_wallpaper(st: &AppState) -> Option<WallpaperItem> {
    st.wallpapers.get(st.current_index).cloned()
}

fn set_picture_from_path(picture: &gtk4::Picture, path: &Path) {
    let file = gio::File::for_path(path);
    picture.set_file(Some(&file));
}

fn set_thumbnail_from_path(picture: &gtk4::Picture, path: &Path) {
    if let Ok(pixbuf) = gtk4::gdk_pixbuf::Pixbuf::from_file_at_scale(path, 480, 270, true) {
        let texture = gdk::Texture::for_pixbuf(&pixbuf);
        picture.set_paintable(Some(&texture));
    } else {
        set_picture_from_path(picture, path);
    }
}

fn show_toast(refs: &UiRefs, message: &str) {
    let toast = adw::Toast::new(message);
    toast.set_timeout(4);
    refs.toast_overlay.add_toast(toast);
}

fn install_css() {
    let provider = gtk4::CssProvider::new();
    #[allow(deprecated)]
    provider.load_from_data(
        "
        .hero-card {
            border-radius: 14px;
            background-color: rgba(0, 0, 0, 0.12);
        }
        .hero-picture {
            border-radius: 14px;
        }
        .meta-card {
            padding: 18px;
            border-radius: 14px;
        }
        .lib-card {
            padding: 10px;
            border-radius: 12px;
        }
        .lib-thumb {
            border-radius: 8px;
        }
        .date-badge {
            padding: 3px 10px;
            border-radius: 999px;
            font-size: 0.85em;
            background-color: alpha(@accent_bg_color, 0.16);
            color: @accent_color;
        }
        .pip-active {
            border-radius: 999px;
            background-color: @accent_bg_color;
        }
        .pip-dot {
            border-radius: 999px;
            background-color: alpha(@window_fg_color, 0.28);
        }
        ",
    );
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
