#![allow(clippy::unwrap_used, clippy::expect_used)]

use dayscape::api::{
    BingClient, WallpaperItem, make_wallpaper_id, parse_v2_wallpapers_json, validate_download_url,
};
use dayscape::storage::LibraryStore;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "dayscape_it_{name}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockServer {
    addr: std::net::SocketAddr,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(status: u16, body: Vec<u8>) -> Self {
        Self::start_with_location(status, body, None)
    }

    fn start_with_location(status: u16, body: Vec<u8>, location: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_c = hits.clone();
        let stop_c = stop.clone();

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        let reason = match status {
                            200 => "OK",
                            302 => "Found",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let loc_hdr = location
                            .as_deref()
                            .map(|l| format!("Location: {l}\r\n"))
                            .unwrap_or_default();
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\n{loc_hdr}Content-Length: {}\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn sample_item(id: &str, urlbase: &str) -> WallpaperItem {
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
        urlbase: urlbase.to_string(),
        source_type: "BingImageOfTheDay".to_string(),
        local_path: None,
    }
}

#[test]
fn download_wallpaper_and_thumbnail_cache_hits_and_error_handling() {
    let dir = temp_dir("mock_dl");
    let wp_dir = dir.join("wallpapers");
    let th_dir = dir.join("thumbs");
    let payload = b"\xff\xd8\xff\xe0FAKE_JPEG_DATA_12345".to_vec();
    let ok_server = MockServer::start(200, payload.clone());

    let client = BingClient::with_allow_loopback(true);
    let item = sample_item("test_item", &ok_server.url("/th?id=OHR.Test_UHD.jpg"));

    let saved = client
        .download_wallpaper(&item, &wp_dir)
        .expect("download ok");
    assert_eq!(fs::read(&saved).unwrap(), payload);
    assert!(!saved.with_extension("jpg.part").exists());
    assert_eq!(ok_server.hits.load(Ordering::SeqCst), 1);

    // Second call must hit on-disk cache without hitting HTTP server again.
    let cached = client
        .download_wallpaper(&item, &wp_dir)
        .expect("cache hit");
    assert_eq!(cached, saved);
    assert_eq!(ok_server.hits.load(Ordering::SeqCst), 1);

    let thumb = client.download_thumbnail(&item, &th_dir).expect("thumb ok");
    assert_eq!(fs::read(&thumb).unwrap(), payload);
    assert_eq!(ok_server.hits.load(Ordering::SeqCst), 2);

    // HTTP 404 must fail cleanly without leaving a target file.
    let err_server = MockServer::start(404, b"missing".to_vec());
    let err_item = sample_item("missing_item", &err_server.url("/th?id=missing.jpg"));
    let err = client.download_wallpaper(&err_item, &wp_dir);
    assert!(err.is_err());
    assert!(!wp_dir.join("missing_item.jpg").exists());

    // Empty 200 response must fail cleanly.
    let empty_server = MockServer::start(200, Vec::new());
    let empty_item = sample_item("empty_item", &empty_server.url("/th?id=empty.jpg"));
    let empty_err = client.download_wallpaper(&empty_item, &wp_dir);
    assert!(empty_err.is_err());
    assert!(!wp_dir.join("empty_item.jpg").exists());

    // Non-image HTTP 200 payload (e.g. HTML error page) must be rejected cleanly.
    let html_server = MockServer::start(200, b"<html><body>Error</body></html>".to_vec());
    let html_item = sample_item("html_item", &html_server.url("/th?id=html.jpg"));
    let html_err = client.download_wallpaper(&html_item, &wp_dir);
    assert!(html_err.is_err());
    assert!(!wp_dir.join("html_item.jpg").exists());

    // Oversized Content-Length must be rejected upfront without creating a target file.
    let huge_listener = TcpListener::bind("127.0.0.1:0").expect("bind huge server");
    let huge_addr = huge_listener.local_addr().unwrap();
    let huge_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = huge_listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
        }
    });
    let huge_item = sample_item(
        "huge_item",
        &format!("http://{huge_addr}/th?id=OHR.Huge_UHD.jpg"),
    );
    assert!(client.download_wallpaper(&huge_item, &wp_dir).is_err());
    assert!(!wp_dir.join("huge_item.jpg").exists());
    let _ = huge_handle.join();

    // Truncated body (fewer bytes than Content-Length) must be rejected and leave no cached file.
    let trunc_listener = TcpListener::bind("127.0.0.1:0").expect("bind trunc server");
    let trunc_addr = trunc_listener.local_addr().unwrap();
    let trunc_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = trunc_listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let mut resp = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n".to_vec();
            resp.extend_from_slice(b"\xff\xd8\xff\xe0TRUNCATED_JPEG_BYTES");
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
        }
    });
    let trunc_item = sample_item(
        "trunc_item",
        &format!("http://{trunc_addr}/th?id=OHR.Trunc_UHD.jpg"),
    );
    assert!(client.download_wallpaper(&trunc_item, &wp_dir).is_err());
    assert!(!wp_dir.join("trunc_item.jpg").exists());
    let part_leftovers: Vec<_> = fs::read_dir(&wp_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(part_leftovers.is_empty());
    let _ = trunc_handle.join();

    // Path traversal ID must be rejected and cannot escape wp_dir.
    let traversal_item = sample_item("../../evil", &ok_server.url("/th?id=OHR.Test_UHD.jpg"));
    let trav_err = client.download_wallpaper(&traversal_item, &wp_dir);
    assert!(trav_err.is_err());
    assert!(!dir.join("evil.jpg").exists());

    // Allowed redirect (302 -> loopback target) succeeds.
    let redir_ok = MockServer::start_with_location(
        302,
        Vec::new(),
        Some(ok_server.url("/th?id=OHR.Redirected_UHD.jpg")),
    );
    let redir_item = sample_item("redir_ok", &redir_ok.url("/start"));
    let redir_saved = client
        .download_wallpaper(&redir_item, &wp_dir)
        .expect("allowed redirect should succeed");
    assert_eq!(fs::read(&redir_saved).unwrap(), payload);

    // Untrusted redirect (302 -> external host or file://) must be rejected before connecting.
    let redir_evil = MockServer::start_with_location(
        302,
        Vec::new(),
        Some("https://evil.example.com/payload.jpg".to_string()),
    );
    let evil_item = sample_item("redir_evil", &redir_evil.url("/start"));
    assert!(client.download_wallpaper(&evil_item, &wp_dir).is_err());
    assert!(!wp_dir.join("redir_evil.jpg").exists());

    let redir_file =
        MockServer::start_with_location(302, Vec::new(), Some("file:///etc/passwd".to_string()));
    let file_item = sample_item("redir_file", &redir_file.url("/start"));
    assert!(client.download_wallpaper(&file_item, &wp_dir).is_err());
    assert!(!wp_dir.join("redir_file.jpg").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn download_url_validation_enforces_https_and_bing_allowlist() {
    assert!(
        validate_download_url(
            "https://www.bing.com/th?id=OHR.BlackForest_EN-US3776423690_UHD.jpg",
            false
        )
        .is_ok()
    );
    assert!(
        validate_download_url(
            "https://services.bingapis.com/ge-apps/api/v2/bwc/hpimages",
            false
        )
        .is_ok()
    );
    assert!(validate_download_url("https://www.bing.com:443/th?id=a.jpg", false).is_ok());
    assert!(validate_download_url("https://www.bing.com:8443/th?id=a.jpg", false).is_err());
    assert!(validate_download_url("https://evil.akamaized.net/a.jpg", false).is_err());
    assert!(validate_download_url("https://www.microsoft.com/a.jpg", false).is_err());
    assert!(validate_download_url("http://www.bing.com/th?id=test.jpg", false).is_err());
    assert!(validate_download_url("file:///etc/passwd", false).is_err());
    assert!(validate_download_url("https://evil.example.com/a.jpg", false).is_err());
    assert!(validate_download_url("http://127.0.0.1:8080/a.jpg", false).is_err());
    assert!(validate_download_url("https://www.bing.com/\nfoo", false).is_err());
    assert!(validate_download_url("https://user@www.bing.com/a.jpg", false).is_err());
    assert!(validate_download_url("http://127.0.0.1:8080/a.jpg", true).is_ok());
}

#[test]
fn concurrent_downloads_are_deduplicated() {
    let dir = temp_dir("dedup_dl");
    let wp_dir = dir.join("wallpapers");
    let payload = b"\xff\xd8\xff\xe0CONCURRENT_JPEG_DATA".to_vec();
    let server = MockServer::start(200, payload.clone());
    let client = BingClient::with_allow_loopback(true);
    let item = sample_item("shared_item", &server.url("/th?id=OHR.Shared_UHD.jpg"));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        let it = item.clone();
        let d = wp_dir.clone();
        handles.push(thread::spawn(move || c.download_wallpaper(&it, &d)));
    }
    for h in handles {
        let p = h.join().expect("thread join").expect("download ok");
        assert_eq!(fs::read(p).unwrap(), payload);
    }
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parses_v2_wallpaper_edge_cases() {
    let raw_wallpapers = r#"{
        "images": [
            {"startdate": "20261215", "urlbase": "", "title": "Skip empty"},
            {
                "startdate": "20261215",
                "urlbase": "https://www.bing.com/th?id=OHR.Café_UHD.jpg",
                "title": "Café & Mountains 🏔️",
                "description": "Unicode test",
                "theme": ["travel"]
            }
        ]
    }"#;
    let items = parse_v2_wallpapers_json(raw_wallpapers).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].full_date_string, "20261215");
    assert_eq!(items[0].title, "Café & Mountains 🏔️");
    assert_eq!(
        items[0].id,
        make_wallpaper_id("20261215", "https://www.bing.com/th?id=OHR.Café_UHD.jpg")
    );
}

#[test]
fn library_store_lifecycle_and_clear_cache_preserves_active() {
    let dir = temp_dir("lib_lifecycle");
    let wp_dir = dir.join("wallpapers");
    let th_dir = dir.join("thumbs");
    fs::create_dir_all(&wp_dir).unwrap();
    fs::create_dir_all(&th_dir).unwrap();
    let idx = dir.join("library.json");

    let active_path = wp_dir.join("active.jpg");
    let other_path = wp_dir.join("other.jpg");
    let thumb_path = th_dir.join("other_thumb.jpg");
    fs::write(&active_path, b"active").unwrap();
    fs::write(&other_path, b"other").unwrap();
    fs::write(&thumb_path, b"thumb").unwrap();

    let mut store = LibraryStore::load_from(&idx).unwrap();
    let mut active = sample_item("active", "https://example.com/a");
    active.local_path = Some(active_path.clone());
    let mut other = sample_item("other", "https://example.com/o");
    other.local_path = Some(other_path.clone());

    store.upsert_item(&active);
    store.upsert_item(&other);
    store.save().unwrap();
    assert_eq!(store.list_downloaded().len(), 2);

    let removed = store
        .clear_cache(&wp_dir, &th_dir, Some(&active_path))
        .unwrap();
    assert_eq!(removed, 2);
    assert!(active_path.exists());
    assert!(!other_path.exists());
    assert!(!thumb_path.exists());

    let reloaded = LibraryStore::load_from(&idx).unwrap();
    let list = reloaded.list_downloaded();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "active");

    let _ = fs::remove_dir_all(&dir);
}
