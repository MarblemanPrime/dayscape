use crate::api::WallpaperItem;
use crate::config::library_index_path;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STORE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
        if !path.exists() {
            return Ok(Self {
                path: path.to_path_buf(),
                entries: Vec::new(),
            });
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read library index {}", path.display()))?;
        let mut store: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse library index {}", path.display()))?;
        store.path = path.to_path_buf();
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create library dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self).context("serialize library index")?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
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
            file.flush()
                .with_context(|| format!("flush temp library {}", tmp.display()))?;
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
        }
    }

    pub fn list_downloaded(&self) -> Vec<WallpaperItem> {
        let allowed_dir = self.allowed_wallpapers_dir();
        let mut items: Vec<&StoredEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.item
                    .local_path
                    .as_ref()
                    .map(|p| is_confined_regular_file(p, &allowed_dir))
                    .unwrap_or(false)
            })
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.saved_at_epoch));
        items.into_iter().map(|e| e.item.clone()).collect()
    }

    pub fn get_local_path(&self, id: &str) -> Option<PathBuf> {
        let allowed_dir = self.allowed_wallpapers_dir();
        self.entries
            .iter()
            .find(|e| e.item.id == id)
            .and_then(|e| e.item.local_path.clone())
            .filter(|p| is_confined_regular_file(p, &allowed_dir))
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
        let removed_set: HashSet<&Path> = removed_paths.iter().map(PathBuf::as_path).collect();
        self.entries.retain(|e| {
            e.item
                .local_path
                .as_ref()
                .map(|p| {
                    !removed_set.contains(p.as_path()) && is_confined_regular_file(p, &allowed_dir)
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
        self.entries.retain(|e| {
            e.item
                .local_path
                .as_ref()
                .map(|p| is_confined_regular_file(p, &allowed_dir))
                .unwrap_or(false)
        });
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

pub fn is_confined_regular_file(path: &Path, allowed_dir: &Path) -> bool {
    if !is_regular_non_symlink(path) {
        return false;
    }
    let Ok(canon_dir) = fs::canonicalize(allowed_dir) else {
        return false;
    };
    let Ok(canon_file) = fs::canonicalize(path) else {
        return false;
    };
    canon_file.starts_with(&canon_dir)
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

pub fn prune_wallpaper_files(
    wallpapers_dir: &Path,
    max_count: usize,
    keep_path: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    if !wallpapers_dir.exists() {
        return Ok(Vec::new());
    }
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

#[cfg(test)]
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
}
