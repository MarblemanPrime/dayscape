use ksni::blocking::TrayMethods;
use ksni::{Icon, MenuItem, ToolTip, Tray};
use std::env;
use std::path::Path;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread;

static TRAY_ICON: LazyLock<Icon> = LazyLock::new(build_tray_icon_32);

pub type TraySink = Arc<dyn Fn(TrayCommand) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum TrayCommand {
    ShowWindow(Option<String>),
    NextWallpaper,
    PrevWallpaper,
    RefreshNow,
    ToggleDailyRefresh(bool),
    OpenLearnMore,
    Quit,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayState {
    pub current_title: String,
    pub current_date: String,
    pub learn_more_url: String,
    pub daily_refresh: bool,
}

pub struct DayscapeTray {
    pub state: TrayState,
    sink: TraySink,
}

impl DayscapeTray {
    fn send(&self, cmd: TrayCommand) {
        (self.sink)(cmd);
    }
}

impl Tray for DayscapeTray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "dayscape".to_string()
    }

    fn title(&self) -> String {
        "Dayscape".to_string()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![TRAY_ICON.clone()]
    }

    fn tool_tip(&self) -> ToolTip {
        let description = if self.state.current_title.is_empty() {
            "Daily desktop wallpaper".to_string()
        } else if self.state.current_date.is_empty() {
            self.state.current_title.clone()
        } else {
            format!("{} ({})", self.state.current_title, self.state.current_date)
        };
        ToolTip {
            title: "Dayscape".to_string(),
            description,
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32, xdg_token: Option<String>) {
        self.send(TrayCommand::ShowWindow(xdg_token));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        use ksni::menu::{CheckmarkItem, StandardItem};

        let header_label = if self.state.current_title.is_empty() {
            "Dayscape".to_string()
        } else {
            truncate_label(&self.state.current_title, 44)
        };

        let has_learn_more = !self.state.learn_more_url.trim().is_empty();

        vec![
            MenuItem::Standard(StandardItem {
                label: header_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Open Dayscape".to_string(),
                activate: Box::new(|tray: &mut Self, xdg_token| {
                    tray.send(TrayCommand::ShowWindow(xdg_token));
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Next Wallpaper".to_string(),
                activate: Box::new(|tray: &mut Self, _| tray.send(TrayCommand::NextWallpaper)),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Previous Wallpaper".to_string(),
                activate: Box::new(|tray: &mut Self, _| tray.send(TrayCommand::PrevWallpaper)),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Refresh Now".to_string(),
                activate: Box::new(|tray: &mut Self, _| tray.send(TrayCommand::RefreshNow)),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Learn More About This Photo".to_string(),
                enabled: has_learn_more,
                activate: Box::new(|tray: &mut Self, _| tray.send(TrayCommand::OpenLearnMore)),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Checkmark(CheckmarkItem {
                label: "Daily Auto-Refresh".to_string(),
                checked: self.state.daily_refresh,
                activate: Box::new(|tray: &mut Self, _| {
                    let next = !tray.state.daily_refresh;
                    tray.state.daily_refresh = next;
                    tray.send(TrayCommand::ToggleDailyRefresh(next));
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Quit".to_string(),
                activate: Box::new(|tray: &mut Self, _| tray.send(TrayCommand::Quit)),
                ..Default::default()
            }),
        ]
    }
}

pub fn is_sandboxed_env(
    has_flatpak_info: bool,
    exe_path: Option<&Path>,
    snap_name: Option<&str>,
) -> bool {
    has_flatpak_info
        || exe_path.map(|p| p.starts_with("/snap/")).unwrap_or(false)
        || snap_name == Some("dayscape")
}

fn is_running_in_sandbox() -> bool {
    let exe = env::current_exe().ok();
    let snap_name = env::var("SNAP_NAME").ok();
    is_sandboxed_env(
        Path::new("/.flatpak-info").exists(),
        exe.as_deref(),
        snap_name.as_deref(),
    )
}

struct TrayUpdateSlot {
    last_sent: Option<TrayState>,
    pending: Option<TrayState>,
    worker_active: bool,
    shutdown: bool,
}

impl TrayUpdateSlot {
    fn new(initial: TrayState) -> Self {
        Self {
            last_sent: Some(initial),
            pending: None,
            worker_active: false,
            shutdown: false,
        }
    }

    /// Returns `(should_notify, should_spawn)`.
    fn enqueue(&mut self, next: TrayState) -> (bool, bool) {
        if self.shutdown || (self.pending.is_none() && self.last_sent.as_ref() == Some(&next)) {
            return (false, false);
        }
        self.pending = Some(next);
        if self.worker_active {
            (true, false)
        } else {
            self.worker_active = true;
            (false, true)
        }
    }

    fn take_next(&mut self) -> Option<TrayState> {
        let next = self.pending.take()?;
        if self.last_sent.as_ref() == Some(&next) {
            return None;
        }
        self.last_sent = Some(next.clone());
        Some(next)
    }
}

pub struct TrayController {
    slot: Arc<(Mutex<TrayUpdateSlot>, Condvar)>,
    handle: ksni::blocking::Handle<DayscapeTray>,
}

impl TrayController {
    pub fn update_state(&self, next: TrayState) {
        let (lock, cvar) = &*self.slot;
        let (should_notify, should_spawn) = match lock.lock() {
            Ok(mut slot) => slot.enqueue(next),
            Err(poisoned) => poisoned.into_inner().enqueue(next),
        };
        if should_notify {
            cvar.notify_one();
            return;
        }
        if !should_spawn {
            return;
        }

        let slot_bg = Arc::clone(&self.slot);
        let handle = self.handle.clone();
        let spawned = thread::Builder::new()
            .name("tray-updater".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let (lock, cvar) = &*slot_bg;
                loop {
                    let next_opt = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if guard.shutdown {
                            guard.worker_active = false;
                            None
                        } else if let Some(next) = guard.take_next() {
                            Some(next)
                        } else {
                            // Brief idle linger to coalesce rapid bursts before exiting the thread.
                            let (mut guard, _) = match cvar
                                .wait_timeout(guard, std::time::Duration::from_millis(30))
                            {
                                Ok(pair) => pair,
                                Err(p) => p.into_inner(),
                            };
                            if guard.shutdown {
                                guard.worker_active = false;
                                None
                            } else if let Some(next) = guard.take_next() {
                                Some(next)
                            } else {
                                guard.worker_active = false;
                                None
                            }
                        }
                    };
                    let Some(next) = next_opt else {
                        break;
                    };
                    if handle
                        .update(move |tray| {
                            tray.state = next;
                        })
                        .is_none()
                    {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        guard.worker_active = false;
                        break;
                    }
                }
            });

        if spawned.is_err() {
            let fallback = {
                let mut guard = match lock.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                guard.worker_active = false;
                guard.take_next()
            };
            if let Some(next) = fallback {
                let _ = self.handle.update(move |tray| {
                    tray.state = next;
                });
            }
        }
    }

    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.slot;
        match lock.lock() {
            Ok(mut slot) => slot.shutdown = true,
            Err(poisoned) => poisoned.into_inner().shutdown = true,
        }
        cvar.notify_all();
        let _ = self.handle.shutdown();
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn spawn_tray(
    initial: TrayState,
    sink: TraySink,
    assume_sni_available: bool,
) -> Option<TrayController> {
    let in_sandbox = is_running_in_sandbox();
    let tray = DayscapeTray {
        state: initial.clone(),
        sink,
    };
    match tray
        .disable_dbus_name(in_sandbox)
        .assume_sni_available(assume_sni_available)
        .spawn()
    {
        Ok(handle) => {
            let slot = Arc::new((Mutex::new(TrayUpdateSlot::new(initial)), Condvar::new()));
            Some(TrayController { slot, handle })
        }
        Err(err) => {
            eprintln!("Warning: StatusNotifierItem tray unavailable: {err}");
            None
        }
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

fn build_tray_icon_32() -> Icon {
    const W: usize = 32;
    const H: usize = 32;
    let mut data = vec![0u8; W * H * 4];

    for y in 0..H {
        for x in 0..W {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = (y * W + x) * 4;

            // Rounded square bounds: [2, 30] x [2, 30], radius 6
            let rx = (fx - 16.0).abs() - 8.0;
            let ry = (fy - 16.0).abs() - 8.0;
            let dx = rx.max(0.0);
            let dy = ry.max(0.0);
            let dist = (dx * dx + dy * dy).sqrt() + rx.max(ry).min(0.0) - 6.0;

            if dist > 0.7 {
                continue;
            }
            let edge_alpha = if dist < -0.5 {
                255.0
            } else {
                ((0.7 - dist) / 1.2 * 255.0).clamp(0.0, 255.0)
            };

            let t = (fy / H as f32).clamp(0.0, 1.0);
            // Sky gradient: deep sky blue (#0284C7) -> warm teal/cyan (#14B8A6)
            let mut r = (2.0 * (1.0 - t) + 20.0 * t) as u8;
            let mut g = (132.0 * (1.0 - t) + 184.0 * t) as u8;
            let mut b = (199.0 * (1.0 - t) + 166.0 * t) as u8;

            // Glowing golden sun disc around (21.5, 11.0), radius 3.4
            let sx = fx - 21.5;
            let sy = fy - 11.0;
            let sun_dist = (sx * sx + sy * sy).sqrt();
            if sun_dist <= 3.4 {
                let glow = (1.0 - sun_dist / 3.4).clamp(0.0, 1.0);
                r = (253.0 + 1.0 * glow) as u8;
                g = (224.0 + 16.0 * glow) as u8;
                b = (71.0 + 67.0 * glow) as u8;
            }

            // Layered mountain silhouettes along the bottom half
            let distant_ridge = 17.5 + (fx - 13.0).abs() * 0.62;
            let front_ridge = 22.0 + (fx - 22.5).abs() * 0.55 - (fx - 8.5).abs().min(5.0) * 0.35;
            let front_left = 20.5 + (fx - 10.5).abs() * 0.58;
            if fy >= front_ridge.min(front_left) {
                r = 15;
                g = 23;
                b = 42;
            } else if fy >= distant_ridge {
                r = 15;
                g = 118;
                b = 110;
            }

            data[idx] = edge_alpha as u8;
            data[idx + 1] = r;
            data[idx + 2] = g;
            data[idx + 3] = b;
        }
    }

    Icon {
        width: W as i32,
        height: H as i32,
        data,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_dimensions_and_alpha_mask() {
        let icon = build_tray_icon_32();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        // Outer corner (0, 0) must be fully transparent.
        assert_eq!(icon.data[0], 0);
        // Center pixel (16, 16) must be opaque.
        let center_alpha = icon.data[(16 * 32 + 16) * 4];
        assert_eq!(center_alpha, 255);
    }

    #[test]
    fn truncate_label_handles_unicode_safely() {
        assert_eq!(truncate_label("Short", 10), "Short");
        assert_eq!(truncate_label("Exact", 5), "Exact");
        let multi = truncate_label("Café🌄Wallpaper", 6);
        assert_eq!(multi, "Café🌄…");
        assert_eq!(multi.chars().count(), 6);
    }

    #[test]
    fn sandbox_detection_ignores_unrelated_snap_shells() {
        assert!(is_sandboxed_env(true, None, None));
        assert!(is_sandboxed_env(
            false,
            Some(Path::new("/snap/dayscape/1/bin/app")),
            None
        ));
        assert!(is_sandboxed_env(false, None, Some("dayscape")));
        assert!(!is_sandboxed_env(
            false,
            Some(Path::new("/home/master/.local/bin/dayscape")),
            Some("antigravity")
        ));
    }

    #[test]
    fn menu_on_activate_enabled_for_instant_click() {
        const { assert!(DayscapeTray::MENU_ON_ACTIVATE) };
    }

    #[test]
    fn tray_update_slot_coalesces_and_deduplicates() {
        let state = |title: &str| TrayState {
            current_title: title.to_string(),
            current_date: "Dec 19, 2026".to_string(),
            learn_more_url: String::new(),
            daily_refresh: true,
        };
        let mut slot = TrayUpdateSlot::new(state("A"));

        // Identical to last_sent is skipped.
        assert_eq!(slot.enqueue(state("A")), (false, false));
        assert_eq!(slot.take_next(), None);

        // Rapid updates coalesce so only the newest state is applied and only one worker spawns.
        assert_eq!(slot.enqueue(state("B")), (false, true));
        assert_eq!(slot.enqueue(state("C")), (true, false));
        assert_eq!(slot.take_next(), Some(state("C")));
        assert_eq!(slot.take_next(), None);

        // Re-sending the just-applied state is skipped.
        assert_eq!(slot.enqueue(state("C")), (false, false));
        assert_eq!(slot.take_next(), None);
    }
}
