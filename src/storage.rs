use crate::api::{WallpaperItem, safe_file_stem};
use crate::config::{Config, library_index_path};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static STORE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_LIBRARY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LIBRARY_ENTRIES: usize = 500;
const STALE_TEMP_MAX_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredEntry {
    pub item: WallpaperItem,
    pub saved_at_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LibraryStore {
    #[serde(skip)]
    path: PathBuf,
    #[serde(default)]
    entries: Vec<StoredEntry>,
}

impl LibraryStore {
    pub fn load() -> Result<Self> {
        Self::load_from(&library_index_path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let Some(raw) = crate::config::read_bounded_regular_file(path, MAX_LIBRARY_BYTES)? else {
            return Ok(Self {
                path: path.to_path_buf(),
                entries: Vec::new(),
            });
        };
        let mut store: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse library index {}", path.display()))?;
        store.path = path.to_path_buf();

        // Sanitize persisted entries (closing second-order stored terminal/link injection),
        // deduplicate by ID keeping newest timestamp, and enforce capacity bound.
        let mut by_id: HashMap<String, StoredEntry> = HashMap::with_capacity(store.entries.len());
        for mut entry in store.entries.drain(..) {
            entry.item.sanitize_in_place();
            let id = entry.item.id.clone();
            match by_id.get(&id) {
                Some(prev) if prev.saved_at_epoch >= entry.saved_at_epoch => {}
                _ => {
                    by_id.insert(id, entry);
                }
            }
        }
        let mut deduped: Vec<StoredEntry> = by_id.into_values().collect();
        if deduped.len() > MAX_LIBRARY_ENTRIES {
            deduped.sort_by_key(|e| e.saved_at_epoch);
            let excess = deduped.len() - MAX_LIBRARY_ENTRIES;
            deduped.drain(0..excess);
        }
        deduped.shrink_to_fit();
        store.entries = deduped;
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
            && parent != Path::new(".")
        {
            crate::config::ensure_private_dir(parent)
                .with_context(|| format!("create library dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self).context("serialize library index")?;
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let seq = STORE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".library.{}.{seq}.json.tmp", std::process::id()));

        let write_res = (|| -> Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp)
                .with_context(|| format!("create temp library {}", tmp.display()))?;
            file.write_all(json.as_bytes())
                .with_context(|| format!("write temp library {}", tmp.display()))?;
            file.sync_data()
                .with_context(|| format!("sync temp library {}", tmp.display()))?;
            drop(file);
            fs::rename(&tmp, &self.path)
                .with_context(|| format!("finalize library {}", self.path.display()))?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }

    pub fn upsert_item(&mut self, item: &WallpaperItem) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut stored_item = item.clone();
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.item.id == stored_item.id)
        {
            if stored_item.local_path.is_none() {
                stored_item.local_path = existing.item.local_path.clone();
            }
            existing.item = stored_item;
            existing.saved_at_epoch = now;
        } else {
            self.entries.push(StoredEntry {
                item: stored_item,
                saved_at_epoch: now,
            });
            if self.entries.len() > MAX_LIBRARY_ENTRIES {
                self.entries.sort_by_key(|e| e.saved_at_epoch);
                let excess = self.entries.len() - MAX_LIBRARY_ENTRIES;
                self.entries.drain(0..excess);
            }
        }
    }

    pub fn list_downloaded(&self) -> Vec<WallpaperItem> {
        let allowed_dir = self.allowed_wallpapers_dir();
        let Ok(canon_dir) = fs::canonicalize(&allowed_dir) else {
            return Vec::new();
        };
        let mut items: Vec<&StoredEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.item
                    .local_path
                    .as_ref()
                    .map(|p| is_confined_with_canon_dir(p, &allowed_dir, &canon_dir))
                    .unwrap_or(false)
            })
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.saved_at_epoch));
        items.into_iter().map(|e| e.item.clone()).collect()
    }

    pub fn get_item(&self, id: &str) -> Option<&WallpaperItem> {
        self.entries
            .iter()
            .find(|e| e.item.id == id)
            .map(|e| &e.item)
    }

    pub fn get_local_path(&self, id: &str) -> Option<PathBuf> {
        let path = self
            .entries
            .iter()
            .find(|e| e.item.id == id)
            .and_then(|e| e.item.local_path.as_ref())?;
        let allowed_dir = self.allowed_wallpapers_dir();
        is_confined_regular_file(path, &allowed_dir).then(|| path.clone())
    }

    /// Resolves a wallpaper's cached file path while canonicalizing `wp_dir` at most once.
    pub fn resolve_cached_wallpaper(&self, item: &WallpaperItem, wp_dir: &Path) -> Option<PathBuf> {
        let canon_dir = fs::canonicalize(wp_dir).ok()?;
        if let Some(p) = item.local_path.as_ref()
            && is_confined_with_canon_dir(p, wp_dir, &canon_dir)
        {
            return Some(p.clone());
        }
        if let Some(p) = self
            .entries
            .iter()
            .find(|e| e.item.id == item.id)
            .and_then(|e| e.item.local_path.as_ref())
            && is_confined_with_canon_dir(p, wp_dir, &canon_dir)
        {
            return Some(p.clone());
        }
        if let Ok(stem) = safe_file_stem(&item.id) {
            let candidate = wp_dir.join(format!("{stem}.jpg"));
            if is_confined_with_canon_dir(&candidate, wp_dir, &canon_dir) {
                return Some(candidate);
            }
        }
        None
    }

    pub fn prune_cache(
        &mut self,
        wallpapers_dir: &Path,
        max_count: usize,
        keep_path: Option<&Path>,
    ) -> Result<usize> {
        let removed_paths = prune_wallpaper_files(wallpapers_dir, max_count, keep_path)?;
        let removed = removed_paths.len();
        let before_len = self.entries.len();
        self.remove_paths(&removed_paths);
        if removed > 0 || self.entries.len() != before_len {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn remove_paths(&mut self, removed_paths: &[PathBuf]) {
        if removed_paths.is_empty() {
            self.sync_existing_entries();
            return;
        }
        let allowed_dir = self.allowed_wallpapers_dir();
        let Ok(canon_dir) = fs::canonicalize(&allowed_dir) else {
            self.entries.clear();
            return;
        };
        let removed_set: HashSet<&Path> = removed_paths.iter().map(PathBuf::as_path).collect();
        self.entries.retain(|e| {
            e.item
                .local_path
                .as_ref()
                .map(|p| {
                    !removed_set.contains(p.as_path())
                        && is_confined_with_canon_dir(p, &allowed_dir, &canon_dir)
                })
                .unwrap_or(false)
        });
    }

    pub fn clear_cache(
        &mut self,
        wallpapers_dir: &Path,
        thumbs_dir: &Path,
        keep_path: Option<&Path>,
    ) -> Result<usize> {
        let mut removed = 0usize;
        if wallpapers_dir.exists() {
            for entry in fs::read_dir(wallpapers_dir)? {
                let entry = entry?;
                let path = entry.path();
                if is_regular_non_symlink(&path) {
                    if let Some(keep) = keep_path
                        && paths_match(&path, keep)
                    {
                        continue;
                    }
                    if fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        if thumbs_dir.exists() {
            for entry in fs::read_dir(thumbs_dir)? {
                let entry = entry?;
                let path = entry.path();
                if is_regular_non_symlink(&path) && fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
        self.sync_existing_entries();
        self.save()?;
        Ok(removed)
    }

    pub fn entry_ids(&self) -> HashSet<String> {
        self.entries.iter().map(|e| e.item.id.clone()).collect()
    }

    fn allowed_wallpapers_dir(&self) -> PathBuf {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("wallpapers"))
            .unwrap_or_else(crate::config::wallpapers_dir)
    }

    fn sync_existing_entries(&mut self) {
        let allowed_dir = self.allowed_wallpapers_dir();
        let Ok(canon_dir) = fs::canonicalize(&allowed_dir) else {
            self.entries.clear();
            return;
        };
        self.entries.retain(|e| {
            e.item
                .local_path
                .as_ref()
                .map(|p| is_confined_with_canon_dir(p, &allowed_dir, &canon_dir))
                .unwrap_or(false)
        });
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

pub fn is_confined_with_canon_dir(path: &Path, raw_allowed_dir: &Path, canon_dir: &Path) -> bool {
    // Fast path for direct children: avoids repeated full `realpath()` walks.
    let parent = path.parent();
    if parent == Some(raw_allowed_dir) || parent == Some(canon_dir) {
        if let Some(name) = path.file_name()
            && !name.is_empty()
            && name != "."
            && name != ".."
        {
            return is_regular_non_symlink(&canon_dir.join(name));
        }
        return false;
    }
    if !is_regular_non_symlink(path) {
        return false;
    }
    let Ok(canon_file) = fs::canonicalize(path) else {
        return false;
    };
    canon_file.starts_with(canon_dir)
}

pub fn is_confined_regular_file(path: &Path, allowed_dir: &Path) -> bool {
    if !is_regular_non_symlink(path) {
        return false;
    }
    let Ok(canon_dir) = fs::canonicalize(allowed_dir) else {
        return false;
    };
    is_confined_with_canon_dir(path, allowed_dir, &canon_dir)
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

pub fn cleanup_stale_temp_files(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with('.') || (!name.ends_with(".part") && !name.ends_with(".tmp")) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn prune_wallpaper_files(
    wallpapers_dir: &Path,
    max_count: usize,
    keep_path: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    if !wallpapers_dir.exists() {
        return Ok(Vec::new());
    }
    let _ = cleanup_stale_temp_files(wallpapers_dir, STALE_TEMP_MAX_AGE);
    let max_count = max_count.max(1);
    let mut files: Vec<(PathBuf, u128)> = Vec::new();
    for entry in fs::read_dir(wallpapers_dir)
        .with_context(|| format!("read {}", wallpapers_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if is_regular_non_symlink(&path) && path.extension().and_then(|e| e.to_str()) == Some("jpg")
        {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            files.push((path, mtime));
        }
    }

    if files.len() <= max_count {
        return Ok(Vec::new());
    }

    // Oldest first so we delete from the front.
    files.sort_by_key(|(_, mtime)| *mtime);
    let to_remove = files.len().saturating_sub(max_count);
    let mut removed_paths = Vec::new();

    for (path, _) in files {
        if removed_paths.len() >= to_remove {
            break;
        }
        if let Some(keep) = keep_path
            && paths_match(&path, keep)
        {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed_paths.push(path);
        }
    }

    Ok(removed_paths)
}

pub fn prune_orphaned_thumbnails(thumbs_dir: &Path, keep_ids: &HashSet<String>) -> Result<usize> {
    if !thumbs_dir.exists() {
        return Ok(0);
    }
    let _ = cleanup_stale_temp_files(thumbs_dir, STALE_TEMP_MAX_AGE);
    let mut removed = 0usize;
    for entry in
        fs::read_dir(thumbs_dir).with_context(|| format!("read {}", thumbs_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !is_regular_non_symlink(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(id) = name.strip_suffix("_thumb.jpg")
            && !keep_ids.contains(id)
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

struct PersistSlot {
    pending_config: Option<(Config, Option<PathBuf>)>,
    pending_library: Option<LibraryStore>,
    worker_active: bool,
    saving: bool,
}

type PersistHook = Arc<dyn Fn() + Send + Sync>;

/// Coalescing, scale-to-zero background persister for `Config` and `LibraryStore`.
/// Collapses rapid bursts (e.g. spin-button ticks) into one atomic write and exits its
/// worker thread when idle.
#[derive(Clone)]
pub struct StatePersister {
    shared: Arc<(Mutex<PersistSlot>, Condvar)>,
    on_saved: Option<PersistHook>,
}

impl Default for StatePersister {
    fn default() -> Self {
        Self::new()
    }
}

impl StatePersister {
    pub fn new() -> Self {
        Self::with_hook(None)
    }

    pub fn with_hook(on_saved: Option<PersistHook>) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(PersistSlot {
                    pending_config: None,
                    pending_library: None,
                    worker_active: false,
                    saving: false,
                }),
                Condvar::new(),
            )),
            on_saved,
        }
    }

    pub fn save_config(&self, cfg: Config) {
        self.enqueue_config(cfg, None);
    }

    pub fn save_config_to(&self, cfg: Config, path: PathBuf) {
        self.enqueue_config(cfg, Some(path));
    }

    fn enqueue_config(&self, cfg: Config, path: Option<PathBuf>) {
        let should_spawn = {
            let (lock, cvar) = &*self.shared;
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            slot.pending_config = Some((cfg, path));
            let spawn = !slot.worker_active;
            if spawn {
                slot.worker_active = true;
            }
            cvar.notify_all();
            spawn
        };
        if should_spawn {
            self.spawn_worker();
        }
    }

    pub fn save_library(&self, lib: LibraryStore) {
        let should_spawn = {
            let (lock, cvar) = &*self.shared;
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            slot.pending_library = Some(lib);
            let spawn = !slot.worker_active;
            if spawn {
                slot.worker_active = true;
            }
            cvar.notify_all();
            spawn
        };
        if should_spawn {
            self.spawn_worker();
        }
    }

    pub fn flush(&self) {
        let (lock, cvar) = &*self.shared;
        let (cfg_opt, lib_opt) = {
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while slot.saving {
                slot = match cvar.wait(slot) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
            let c = slot.pending_config.take();
            let l = slot.pending_library.take();
            if c.is_some() || l.is_some() {
                slot.saving = true;
            }
            (c, l)
        };
        let had_work = cfg_opt.is_some() || lib_opt.is_some();
        let wrote = write_persist_batch(cfg_opt, lib_opt);
        if had_work {
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            slot.saving = false;
            cvar.notify_all();
            drop(slot);
            if wrote && let Some(hook) = &self.on_saved {
                hook();
            }
        }
    }

    fn spawn_worker(&self) {
        let shared = Arc::clone(&self.shared);
        let on_saved = self.on_saved.clone();
        let spawned = thread::Builder::new()
            .name("state-persist".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let (lock, cvar) = &*shared;
                loop {
                    // Brief debounce to coalesce rapid bursts into one atomic write.
                    thread::sleep(Duration::from_millis(40));
                    let (cfg_opt, lib_opt) = {
                        let mut slot = match lock.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        while slot.saving {
                            slot = match cvar.wait(slot) {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                        }
                        let c = slot.pending_config.take();
                        let l = slot.pending_library.take();
                        if c.is_none() && l.is_none() {
                            slot.worker_active = false;
                            cvar.notify_all();
                            break;
                        }
                        slot.saving = true;
                        (c, l)
                    };
                    let wrote = write_persist_batch(cfg_opt, lib_opt);
                    {
                        let mut slot = match lock.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        slot.saving = false;
                        cvar.notify_all();
                    }
                    if wrote && let Some(hook) = &on_saved {
                        hook();
                    }
                }
            });
        if spawned.is_err() {
            // Fall back to synchronous flush if thread creation fails.
            let (lock, cvar) = &*self.shared;
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            slot.worker_active = false;
            cvar.notify_all();
            drop(slot);
            self.flush();
        }
    }
}

fn write_persist_batch(
    cfg_opt: Option<(Config, Option<PathBuf>)>,
    lib_opt: Option<LibraryStore>,
) -> bool {
    let mut wrote = false;
    if let Some((cfg, path_opt)) = cfg_opt {
        let res = match path_opt {
            Some(p) => cfg.save_to(&p),
            None => cfg.save(),
        };
        if res.is_ok() {
            wrote = true;
        }
    }
    if let Some(lib) = lib_opt
        && lib.save().is_ok()
    {
        wrote = true;
    }
    wrote
}

struct PoolInner<J> {
    queue: VecDeque<J>,
    active_workers: usize,
    max_workers: usize,
    max_queue: usize,
}

type PoolHandler<J> = Arc<dyn Fn(J) + Send + Sync>;

/// Bounded, scale-to-zero background worker pool.
/// Threads are spawned on demand up to `max_workers` and exit automatically after `idle_timeout`.
pub struct BoundedWorkerPool<J: Send + 'static> {
    shared: Arc<(Mutex<PoolInner<J>>, Condvar)>,
    idle_timeout: Duration,
    handler: PoolHandler<J>,
    name: &'static str,
}

impl<J: Send + 'static> Clone for BoundedWorkerPool<J> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            idle_timeout: self.idle_timeout,
            handler: Arc::clone(&self.handler),
            name: self.name,
        }
    }
}

impl<J: Send + 'static> BoundedWorkerPool<J> {
    pub fn new<F>(
        name: &'static str,
        max_workers: usize,
        max_queue: usize,
        idle_timeout: Duration,
        handler: F,
    ) -> Self
    where
        F: Fn(J) + Send + Sync + 'static,
    {
        Self {
            shared: Arc::new((
                Mutex::new(PoolInner {
                    queue: VecDeque::new(),
                    active_workers: 0,
                    max_workers: max_workers.max(1),
                    max_queue: max_queue.max(1),
                }),
                Condvar::new(),
            )),
            idle_timeout,
            handler: Arc::new(handler),
            name,
        }
    }

    pub fn submit(&self, job: J) {
        let should_spawn = {
            let (lock, cvar) = &*self.shared;
            let mut inner = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while inner.queue.len() >= inner.max_queue {
                inner.queue.pop_front();
            }
            inner.queue.push_back(job);
            let spawn = inner.active_workers < inner.max_workers
                && inner.queue.len() > inner.active_workers;
            let spawn_first = inner.active_workers == 0;
            if spawn || spawn_first {
                inner.active_workers += 1;
                true
            } else {
                cvar.notify_one();
                false
            }
        };

        if should_spawn {
            let shared = Arc::clone(&self.shared);
            let handler = Arc::clone(&self.handler);
            let idle_timeout = self.idle_timeout;
            let spawned = thread::Builder::new()
                .name(self.name.to_string())
                .stack_size(512 * 1024)
                .spawn(move || {
                    let (lock, cvar) = &*shared;
                    loop {
                        let job_opt = {
                            let mut inner = match lock.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            if let Some(j) = inner.queue.pop_front() {
                                Some(j)
                            } else {
                                let (mut inner, _) = match cvar.wait_timeout(inner, idle_timeout) {
                                    Ok(pair) => pair,
                                    Err(p) => p.into_inner(),
                                };
                                if let Some(j) = inner.queue.pop_front() {
                                    Some(j)
                                } else {
                                    inner.active_workers = inner.active_workers.saturating_sub(1);
                                    None
                                }
                            }
                        };
                        match job_opt {
                            Some(job) => handler(job),
                            None => break,
                        }
                    }
                });
            if spawned.is_err() {
                let (lock, _) = &*self.shared;
                let mut inner = match lock.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                inner.active_workers = inner.active_workers.saturating_sub(1);
            }
        }
    }

    pub fn active_workers(&self) -> usize {
        let (lock, _) = &*self.shared;
        match lock.lock() {
            Ok(g) => g.active_workers,
            Err(p) => p.into_inner().active_workers,
        }
    }
}

struct LatestSlot<J> {
    pending: Option<J>,
    active: bool,
}

/// Scale-to-zero single-slot latest-wins background worker.
/// Rapid bursts coalesce so only the newest job executes, and the worker thread exits when idle.
pub struct LatestWorker<J: Send + 'static> {
    slot: Arc<Mutex<LatestSlot<J>>>,
    handler: Arc<dyn Fn(J) + Send + Sync>,
    name: &'static str,
    stack_size: usize,
}

impl<J: Send + 'static> Clone for LatestWorker<J> {
    fn clone(&self) -> Self {
        Self {
            slot: Arc::clone(&self.slot),
            handler: Arc::clone(&self.handler),
            name: self.name,
            stack_size: self.stack_size,
        }
    }
}

impl<J: Send + 'static> LatestWorker<J> {
    pub fn new<F>(name: &'static str, stack_size: usize, handler: F) -> Self
    where
        F: Fn(J) + Send + Sync + 'static,
    {
        Self {
            slot: Arc::new(Mutex::new(LatestSlot {
                pending: None,
                active: false,
            })),
            handler: Arc::new(handler),
            name,
            stack_size,
        }
    }

    pub fn submit(&self, job: J) {
        let should_spawn = {
            let mut slot = match self.slot.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            slot.pending = Some(job);
            if slot.active {
                false
            } else {
                slot.active = true;
                true
            }
        };
        if should_spawn {
            let slot_bg = Arc::clone(&self.slot);
            let handler = Arc::clone(&self.handler);
            let spawned = thread::Builder::new()
                .name(self.name.to_string())
                .stack_size(self.stack_size)
                .spawn(move || {
                    loop {
                        let job_opt = {
                            let mut slot = match slot_bg.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            match slot.pending.take() {
                                Some(j) => Some(j),
                                None => {
                                    slot.active = false;
                                    None
                                }
                            }
                        };
                        let Some(job) = job_opt else {
                            break;
                        };
                        handler(job);
                    }
                });
            if spawned.is_err() {
                let mut slot = match self.slot.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                slot.active = false;
            }
        }
    }
}

/// Thread-safe in-flight ID tracker whose RAII tickets guarantee release on drop/eviction.
#[derive(Clone, Default)]
pub struct InflightSet {
    inner: Arc<Mutex<HashSet<String>>>,
}

impl InflightSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn try_acquire(&self, id: String) -> Option<InflightTicket> {
        let mut set = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if set.insert(id.clone()) {
            Some(InflightTicket {
                inner: Arc::clone(&self.inner),
                id,
            })
        } else {
            None
        }
    }
}

pub struct InflightTicket {
    inner: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for InflightTicket {
    fn drop(&mut self) {
        let mut set = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        set.remove(&self.id);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "dayscape_store_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ))
    }

    fn sample_item(id: &str, path: PathBuf) -> WallpaperItem {
        WallpaperItem {
            id: id.to_string(),
            startdate: "20261215".to_string(),
            full_date_string: "Dec 15, 2026".to_string(),
            title: format!("Title {id}"),
            headline: "Headline".to_string(),
            description: "Description".to_string(),
            copyright_text: "© Bing".to_string(),
            copyright_link: "https://www.bing.com".to_string(),
            quiz_link: String::new(),
            urlbase: "https://www.bing.com/th?id=test".to_string(),
            source_type: "BingImageOfTheDay".to_string(),
            local_path: Some(path),
        }
    }

    #[test]
    fn upsert_and_list_downloaded() {
        let dir = temp_dir("upsert");
        let wp_dir = dir.join("wallpapers");
        fs::create_dir_all(&wp_dir).unwrap();
        let idx_path = dir.join("library.json");

        let p1 = wp_dir.join("a.jpg");
        let p2 = wp_dir.join("b.jpg");
        fs::write(&p1, b"jpg1").unwrap();
        fs::write(&p2, b"jpg2").unwrap();

        let mut store = LibraryStore::load_from(&idx_path).unwrap();
        store.upsert_item(&sample_item("a", p1.clone()));
        store.upsert_item(&sample_item("b", p2.clone()));
        store.save().unwrap();

        let reloaded = LibraryStore::load_from(&idx_path).unwrap();
        let list = reloaded.list_downloaded();
        assert_eq!(list.len(), 2);

        fs::remove_file(&p1).unwrap();
        let after_del = reloaded.list_downloaded();
        assert_eq!(after_del.len(), 1);
        assert_eq!(after_del[0].id, "b");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_cache_keeps_active_wallpaper() {
        let dir = temp_dir("prune");
        let wp_dir = dir.join("wallpapers");
        fs::create_dir_all(&wp_dir).unwrap();
        let idx_path = dir.join("library.json");

        let mut store = LibraryStore::load_from(&idx_path).unwrap();
        let mut paths = Vec::new();
        for i in 0..4 {
            let p = wp_dir.join(format!("wp_{i}.jpg"));
            fs::write(&p, format!("img{i}")).unwrap();
            store.upsert_item(&sample_item(&format!("wp_{i}"), p.clone()));
            paths.push(p);
            thread::sleep(Duration::from_millis(15));
        }
        store.save().unwrap();

        // wp_0 is oldest; mark it as keep_path so wp_1 & wp_2 should be pruned when max_count = 2.
        let removed = store.prune_cache(&wp_dir, 2, Some(&paths[0])).unwrap();
        assert_eq!(removed, 2);
        assert!(paths[0].exists(), "active wallpaper must be kept");
        assert!(paths[3].exists(), "newest wallpaper must be kept");
        assert!(!paths[1].exists());
        assert!(!paths[2].exists());
        assert_eq!(store.list_downloaded().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_confines_paths_and_prunes_orphaned_thumbs() {
        let dir = temp_dir("confine");
        let wp_dir = dir.join("wallpapers");
        let th_dir = dir.join("thumbs");
        fs::create_dir_all(&wp_dir).unwrap();
        fs::create_dir_all(&th_dir).unwrap();
        let idx_path = dir.join("library.json");

        let valid = wp_dir.join("valid.jpg");
        let outside = dir.join("outside.jpg");
        fs::write(&valid, b"ok").unwrap();
        fs::write(&outside, b"secret").unwrap();

        #[cfg(unix)]
        let symlink_path = wp_dir.join("link.jpg");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &symlink_path).unwrap();

        let mut store = LibraryStore::load_from(&idx_path).unwrap();
        store.upsert_item(&sample_item("valid", valid));
        store.upsert_item(&sample_item("outside", outside));
        #[cfg(unix)]
        store.upsert_item(&sample_item("link", symlink_path));

        let listed = store.list_downloaded();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "valid");
        assert!(store.get_local_path("valid").is_some());
        assert!(store.get_local_path("outside").is_none());
        #[cfg(unix)]
        assert!(store.get_local_path("link").is_none());

        let keep_thumb = th_dir.join("valid_thumb.jpg");
        let orphan_thumb = th_dir.join("orphan_thumb.jpg");
        fs::write(&keep_thumb, b"t1").unwrap();
        fs::write(&orphan_thumb, b"t2").unwrap();

        let mut keep_ids = HashSet::new();
        keep_ids.insert("valid".to_string());
        let removed = prune_orphaned_thumbnails(&th_dir, &keep_ids).unwrap();
        assert_eq!(removed, 1);
        assert!(keep_thumb.exists());
        assert!(!orphan_thumb.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_persister_coalesces_and_flushes() {
        let dir = temp_dir("persister");
        let cfg_path = dir.join("config.toml");
        let persister = StatePersister::new();

        for i in [10usize, 20, 30, 42] {
            let cfg = Config {
                max_cached_wallpapers: i,
                ..Default::default()
            };
            persister.save_config_to(cfg, cfg_path.clone());
        }
        persister.flush();

        let loaded = Config::load_from(&cfg_path).expect("load persisted config");
        assert_eq!(loaded.max_cached_wallpapers, 42);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_worker_pool_executes_and_scales_to_zero() {
        use std::sync::atomic::AtomicUsize;

        let done = Arc::new(AtomicUsize::new(0));
        let done_c = Arc::clone(&done);
        let pool = BoundedWorkerPool::new("test-pool", 2, 4, Duration::from_millis(60), move |n| {
            done_c.fetch_add(n, Ordering::SeqCst);
        });

        pool.submit(1);
        pool.submit(2);
        pool.submit(3);

        thread::sleep(Duration::from_millis(160));
        assert_eq!(done.load(Ordering::SeqCst), 6);
        assert_eq!(pool.active_workers(), 0);
    }

    #[test]
    fn load_sanitizes_stored_items_and_cleans_stale_temps() {
        let dir = temp_dir("sanitize_and_stale");
        let wp_dir = dir.join("wallpapers");
        fs::create_dir_all(&wp_dir).unwrap();
        let idx_path = dir.join("library.json");

        let wp_file = wp_dir.join("good_id.jpg");
        fs::write(&wp_file, b"img").unwrap();

        let mut store = LibraryStore::load_from(&idx_path).unwrap();
        let mut dirty = sample_item("good_id", wp_file.clone());
        dirty.title = "Bad\x1b[2JTitle\u{202E}".to_string();
        dirty.copyright_link = "javascript:alert(1)".to_string();
        store.upsert_item(&dirty);
        store.save().unwrap();

        let reloaded = LibraryStore::load_from(&idx_path).unwrap();
        let list = reloaded.list_downloaded();
        assert_eq!(list.len(), 1);
        assert!(!list[0].title.contains('\x1b'));
        assert!(!list[0].title.contains('\u{202E}'));
        assert_eq!(list[0].copyright_link, "");
        assert_eq!(
            reloaded.resolve_cached_wallpaper(&list[0], &wp_dir),
            Some(wp_file.clone())
        );

        let outside = dir.join("outside.jpg");
        fs::write(&outside, b"no").unwrap();
        let outside_item = sample_item("outside_id", outside);
        assert!(
            reloaded
                .resolve_cached_wallpaper(&outside_item, &wp_dir)
                .is_none()
        );

        let stale_part = wp_dir.join(".orphan.1.part");
        fs::write(&stale_part, b"partial").unwrap();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            cleanup_stale_temp_files(&wp_dir, Duration::from_millis(10)),
            1
        );
        assert!(!stale_part.exists());
        assert!(wp_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_persister_flush_does_not_deadlock_after_failed_write() {
        let dir = temp_dir("persist_err");
        fs::create_dir_all(&dir).unwrap();
        let bad_target = dir.join("is_a_dir");
        fs::create_dir_all(&bad_target).unwrap();
        let good_target = dir.join("config.toml");

        let persister = StatePersister::new();
        persister.save_config_to(Config::default(), bad_target);
        // Must clear `saving = false` even though renaming over a directory fails.
        persister.flush();

        let good_cfg = Config {
            max_cached_wallpapers: 77,
            ..Default::default()
        };
        persister.save_config_to(good_cfg, good_target.clone());
        persister.flush();

        let loaded = Config::load_from(&good_target).expect("load recovered config");
        assert_eq!(loaded.max_cached_wallpapers, 77);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_worker_and_inflight_ticket_behave_cleanly() {
        let set = InflightSet::new();
        {
            let _t1 = set.try_acquire("id1".to_string()).expect("first acquire");
            assert!(set.try_acquire("id1".to_string()).is_none());
        }
        // Released automatically on drop.
        assert!(set.try_acquire("id1".to_string()).is_some());

        let seen = Arc::new(Mutex::new(Vec::<usize>::new()));
        let seen_c = Arc::clone(&seen);
        let worker = LatestWorker::new("test-latest", 256 * 1024, move |v: usize| {
            thread::sleep(Duration::from_millis(25));
            seen_c.lock().unwrap().push(v);
        });
        for i in 1..=5 {
            worker.submit(i);
        }
        thread::sleep(Duration::from_millis(120));
        let vals = seen.lock().unwrap().clone();
        assert!(vals.contains(&5));
        assert!(vals.len() < 5);
    }
}
