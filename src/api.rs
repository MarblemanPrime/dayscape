use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) Dayscape/0.1";
const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_MANUAL_REDIRECTS: usize = 5;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

const ALLOWED_IMAGE_DOMAINS: &[&str] = &["bing.com", "bing.net", "bingapis.com"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WallpaperItem {
    pub id: String,
    pub startdate: String,
    pub full_date_string: String,
    pub title: String,
    pub headline: String,
    pub description: String,
    pub copyright_text: String,
    pub copyright_link: String,
    pub quiz_link: String,
    pub urlbase: String,
    pub source_type: String,
    pub local_path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct V2HpImagesResponse {
    #[serde(default)]
    images: Vec<RawV2Image>,
}

#[derive(Debug, Deserialize)]
struct RawV2Image {
    #[serde(default)]
    startdate: String,
    #[serde(rename = "fullDateString", default)]
    full_date_string: String,
    #[serde(default)]
    urlbase: String,
    #[serde(default)]
    copyrighttext: String,
    #[serde(default)]
    copyrightlink: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    headline: String,
    #[serde(default)]
    quiz: String,
    #[serde(rename = "sourceType", default)]
    source_type: String,
}

#[derive(Debug, Deserialize)]
struct ClassicArchiveResponse {
    #[serde(default)]
    images: Vec<RawClassicImage>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct RawClassicImage {
    #[serde(default)]
    startdate: String,
    #[serde(default)]
    urlbase: String,
    #[serde(default)]
    copyright: String,
    #[serde(default)]
    copyrightlink: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    quiz: String,
    #[serde(default = "default_true")]
    wp: bool,
}

impl WallpaperItem {
    /// Re-sanitizes display strings, links, and IDs when loading persisted data from disk.
    pub fn sanitize_in_place(&mut self) {
        self.startdate = sanitize_display_text(&self.startdate, 64, false);
        self.full_date_string = sanitize_display_text(&self.full_date_string, 64, false);
        self.source_type = sanitize_display_text(&self.source_type, 64, false);
        self.title = sanitize_display_text(&self.title, 300, false);
        self.headline = sanitize_display_text(&self.headline, 300, false);
        self.copyright_text = sanitize_display_text(&self.copyright_text, 300, false);
        self.description = sanitize_display_text(&self.description, 1200, true);
        self.copyright_link = sanitize_bing_link(&self.copyright_link);
        self.quiz_link = sanitize_bing_link(&self.quiz_link);
        if safe_file_stem(&self.id).is_err() {
            self.id = make_wallpaper_id(&self.startdate, &self.urlbase);
        }
    }
}

pub fn is_permitted_connect_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_permitted_connect_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            // Handle IPv4-mapped IPv6 (::ffff:a.b.c.d) using IPv4 rules.
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0xffff
            {
                let v4 = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                return is_permitted_connect_ipv4(v4, allow_loopback);
            }
            if v6.is_loopback() {
                return allow_loopback;
            }
            if v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
            {
                return false;
            }
            true
        }
    }
}

fn is_permitted_connect_ipv4(v4: Ipv4Addr, allow_loopback: bool) -> bool {
    if v4.is_loopback() {
        return allow_loopback;
    }
    let oct = v4.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0xC0) == 64;
    let is_benchmark = oct[0] == 198 && (oct[1] & 0xFE) == 18;
    let is_reserved = oct[0] >= 240;
    !(v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || is_cgnat
        || is_benchmark
        || is_reserved)
}

#[derive(Debug)]
struct PublicIpResolver {
    inner: ureq::unversioned::resolver::DefaultResolver,
    allow_loopback: bool,
}

impl ureq::unversioned::resolver::Resolver for PublicIpResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let resolved = self.inner.resolve(uri, config, timeout)?;
        let mut filtered = self.empty();
        for addr in &resolved {
            if is_permitted_connect_ip(addr.ip(), self.allow_loopback) {
                filtered.push(*addr);
            }
        }
        if filtered.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(filtered)
    }
}

#[derive(Clone)]
pub struct BingClient {
    agent: ureq::Agent,
    allow_loopback: bool,
    inflight: Arc<(Mutex<HashSet<PathBuf>>, Condvar)>,
}

impl Default for BingClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BingClient {
    pub fn new() -> Self {
        Self::with_options(false, 2)
    }

    pub fn new_daemon() -> Self {
        Self::with_options(false, 0)
    }

    pub fn with_allow_loopback(allow_loopback: bool) -> Self {
        Self::with_options(allow_loopback, 2)
    }

    fn with_options(allow_loopback: bool, max_idle_conns: usize) -> Self {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = ureq::Agent::config_builder()
            .https_only(!allow_loopback)
            .user_agent(USER_AGENT)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(20)))
            .max_response_header_size(16 * 1024)
            .input_buffer_size(32 * 1024)
            .output_buffer_size(4 * 1024)
            .max_idle_connections(max_idle_conns)
            .max_idle_connections_per_host(max_idle_conns)
            .max_idle_age(Duration::from_secs(15))
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            PublicIpResolver {
                inner: ureq::unversioned::resolver::DefaultResolver::default(),
                allow_loopback,
            },
        );
        Self {
            agent,
            allow_loopback,
            inflight: Arc::new((Mutex::new(HashSet::new()), Condvar::new())),
        }
    }

    pub fn fetch_wallpapers(&self, market: &str) -> Result<Vec<WallpaperItem>> {
        let mkt = url_encode_component(market);
        let v2_url = format!(
            "https://services.bingapis.com/ge-apps/api/v2/bwc/hpimages?mkt={mkt}&theme=bing"
        );

        match self.fetch_v2_wallpapers(&v2_url) {
            Ok(items) if !items.is_empty() => Ok(items),
            Ok(_) => self.fetch_classic_bing(&mkt),
            Err(err) => self.fetch_classic_bing(&mkt).with_context(|| {
                format!("v2 hpimages failed ({err:#}) and classic fallback failed")
            }),
        }
    }

    fn fetch_v2_wallpapers(&self, url: &str) -> Result<Vec<WallpaperItem>> {
        let body = self
            .fetch_text_with_redirects(url, MAX_JSON_BYTES)
            .context("read hpimages response")?;
        parse_v2_wallpapers_json(&body)
    }

    fn fetch_classic_bing(&self, encoded_market: &str) -> Result<Vec<WallpaperItem>> {
        let url = format!(
            "https://www.bing.com/HPImageArchive.aspx?format=js&idx=0&n=8&mkt={encoded_market}"
        );
        let body = self
            .fetch_text_with_redirects(&url, MAX_JSON_BYTES)
            .context("read HPImageArchive response")?;
        parse_classic_archive_json(&body)
    }

    fn get_with_validated_redirects(
        &self,
        initial_url: &str,
    ) -> Result<(String, ureq::http::Response<ureq::Body>)> {
        let mut current_url = initial_url.to_string();
        for hop in 0..=MAX_MANUAL_REDIRECTS {
            validate_download_url(&current_url, self.allow_loopback)?;

            let mut last_err = None;
            let mut resp_opt = None;
            for attempt in 0..2 {
                match self.agent.get(&current_url).call() {
                    Ok(resp) => {
                        resp_opt = Some(resp);
                        break;
                    }
                    Err(err) => {
                        let retryable = is_retryable_ureq_error(&err);
                        last_err = Some(err);
                        if attempt == 0 && retryable {
                            thread::sleep(Duration::from_millis(400));
                            continue;
                        }
                        break;
                    }
                }
            }

            let resp = match resp_opt {
                Some(r) => r,
                None => match last_err {
                    Some(err) => return Err(err).with_context(|| format!("GET {current_url}")),
                    None => return Err(anyhow!("request failed for {current_url}")),
                },
            };

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_MANUAL_REDIRECTS {
                    return Err(anyhow!("too many redirects fetching {initial_url}"));
                }
                let location = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        anyhow!("redirect missing Location header from {current_url}")
                    })?;
                current_url = resolve_redirect_url(&current_url, location)?;
                continue;
            }

            if !(200..300).contains(&status) {
                return Err(anyhow!("unexpected HTTP {status} from {current_url}"));
            }

            return Ok((current_url, resp));
        }

        Err(anyhow!("too many redirects fetching {initial_url}"))
    }

    fn fetch_text_with_redirects(&self, url: &str, max_bytes: u64) -> Result<String> {
        let (_final_url, mut resp) = self.get_with_validated_redirects(url)?;
        if let Some(len) = parse_declared_content_length(resp.headers())?
            && len > max_bytes
        {
            return Err(anyhow!(
                "response from {url} declared Content-Length {len} exceeding limit {max_bytes}"
            ));
        }
        resp.body_mut()
            .with_config()
            .limit(max_bytes)
            .read_to_string()
            .with_context(|| format!("read text body from {url}"))
    }

    pub fn download_wallpaper(&self, item: &WallpaperItem, dir: &Path) -> Result<PathBuf> {
        crate::config::ensure_private_dir(dir)
            .with_context(|| format!("create wallpapers dir {}", dir.display()))?;
        let stem = safe_file_stem(&item.id)?;
        let target = dir.join(format!("{stem}.jpg"));
        if is_nonempty_file(&target) {
            return Ok(target);
        }
        self.download_to_path(&item.urlbase, &target)?;
        Ok(target)
    }

    pub fn download_thumbnail(&self, item: &WallpaperItem, dir: &Path) -> Result<PathBuf> {
        crate::config::ensure_private_dir(dir)
            .with_context(|| format!("create thumbnails dir {}", dir.display()))?;
        let stem = safe_file_stem(&item.id)?;
        let target = dir.join(format!("{stem}_thumb.jpg"));
        if is_nonempty_file(&target) {
            return Ok(target);
        }
        let url = thumbnail_url(item);
        self.download_to_path(&url, &target)?;
        Ok(target)
    }

    fn download_to_path(&self, url: &str, target: &Path) -> Result<()> {
        // Deduplicate concurrent downloads targeting the same path across worker threads.
        let target_key = target.to_path_buf();
        let _guard = {
            let (lock, cvar) = &*self.inflight;
            let mut set = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while set.contains(&target_key) {
                set = match cvar.wait(set) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
            if is_nonempty_file(target) {
                return Ok(());
            }
            set.insert(target_key.clone());
            InflightGuard {
                inflight: Arc::clone(&self.inflight),
                key: target_key,
            }
        };

        let (final_url, mut resp) = self.get_with_validated_redirects(url)?;
        let expected_len = parse_declared_content_length(resp.headers())?;
        if expected_len == Some(0) {
            return Err(anyhow!("downloaded empty response from {final_url}"));
        }
        if let Some(len) = expected_len
            && len > MAX_DOWNLOAD_BYTES
        {
            return Err(anyhow!(
                "image download declared Content-Length {len} exceeding {MAX_DOWNLOAD_BYTES} bytes limit from {final_url}"
            ));
        }
        let mut reader = resp.body_mut().as_reader();

        // Read initial bytes directly into a stack buffer (at least 14 bytes if available)
        // to verify image magic bytes before creating any temporary file on disk.
        let mut chunk = [0u8; STREAM_CHUNK_BYTES];
        let mut filled = 0usize;
        while filled < 14 {
            let n = reader
                .read(&mut chunk[filled..])
                .with_context(|| format!("read image header from {final_url}"))?;
            if n == 0 {
                break;
            }
            filled += n;
        }

        if filled == 0 {
            return Err(anyhow!("downloaded empty response from {final_url}"));
        }
        if !is_supported_image_bytes(&chunk[..filled]) {
            return Err(anyhow!(
                "response from {final_url} is not a supported image format"
            ));
        }

        let parent = target
            .parent()
            .ok_or_else(|| anyhow!("target path has no parent: {}", target.display()))?;
        let stem = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("wallpaper");
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let part_path = parent.join(format!(".{stem}.{}.{seq}.part", std::process::id()));

        let write_res = (|| -> Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&part_path)
                .with_context(|| format!("create temp image {}", part_path.display()))?;
            file.write_all(&chunk[..filled])
                .with_context(|| format!("write temp image {}", part_path.display()))?;

            let mut total_bytes = filled as u64;
            loop {
                let n = reader
                    .read(&mut chunk)
                    .with_context(|| format!("stream image bytes from {final_url}"))?;
                if n == 0 {
                    break;
                }
                total_bytes += n as u64;
                if total_bytes > MAX_DOWNLOAD_BYTES {
                    return Err(anyhow!(
                        "image download exceeded {MAX_DOWNLOAD_BYTES} bytes limit from {final_url}"
                    ));
                }
                file.write_all(&chunk[..n])
                    .with_context(|| format!("write temp image {}", part_path.display()))?;
            }

            if let Some(expected) = expected_len
                && total_bytes != expected
            {
                return Err(anyhow!(
                    "truncated image download from {final_url}: got {total_bytes} of {expected} bytes"
                ));
            }

            file.sync_data()
                .with_context(|| format!("sync temp image {}", part_path.display()))?;
            drop(file);
            fs::rename(&part_path, target)
                .with_context(|| format!("finalize image {}", target.display()))?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&part_path);
        }
        write_res
    }
}

struct InflightGuard {
    inflight: Arc<(Mutex<HashSet<PathBuf>>, Condvar)>,
    key: PathBuf,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.inflight;
        let mut set = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        set.remove(&self.key);
        cvar.notify_all();
    }
}

fn parse_declared_content_length(headers: &ureq::http::HeaderMap) -> Result<Option<u64>> {
    let mut parsed_opt: Option<u64> = None;
    for val in headers.get_all("content-length") {
        let s = val
            .to_str()
            .map_err(|_| anyhow!("invalid non-ASCII Content-Length header"))?
            .trim();
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(anyhow!("malformed Content-Length header: {s:?}"));
        }
        let parsed = s
            .parse::<u64>()
            .map_err(|_| anyhow!("invalid Content-Length number: {s:?}"))?;
        if let Some(prev) = parsed_opt {
            if prev != parsed {
                return Err(anyhow!(
                    "conflicting Content-Length headers: {prev} vs {parsed}"
                ));
            }
        } else {
            parsed_opt = Some(parsed);
        }
    }
    Ok(parsed_opt)
}

pub fn resolve_redirect_url(base_url: &str, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty()
        || loc.contains('\\')
        || loc
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(anyhow!("invalid redirect Location header"));
    }
    if loc.starts_with("https://") || loc.starts_with("http://") {
        return Ok(loc.to_string());
    }
    let scheme_end = base_url
        .find("://")
        .ok_or_else(|| anyhow!("base URL missing scheme: {base_url}"))?;
    let scheme = &base_url[..scheme_end];
    if loc.starts_with("//") {
        return Ok(format!("{scheme}:{loc}"));
    }
    let after_scheme = &base_url[scheme_end + 3..];
    let origin_len = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let origin = &base_url[..scheme_end + 3 + origin_len];
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    if let Some(colon) = loc.find(':') {
        let before_delim = loc.find(['/', '?', '#']).unwrap_or(loc.len());
        if colon < before_delim {
            return Ok(loc.to_string());
        }
    }
    let base_path_and_query = &after_scheme[origin_len..];
    let base_path = base_path_and_query.split(['?', '#']).next().unwrap_or("/");
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir}{loc}"))
}

pub fn validate_download_url(url: &str, allow_loopback: bool) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed != url {
        return Err(anyhow!(
            "invalid download URL: empty or surrounding whitespace"
        ));
    }
    if url.contains('\\')
        || url
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(anyhow!(
            "invalid download URL: contains backslash/control/whitespace characters"
        ));
    }

    let (is_https, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(anyhow!(
            "unsupported download URL scheme (expected https://)"
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(anyhow!("invalid download URL authority"));
    }

    let (host, port) = parse_authority_host_port(authority)?;

    if allow_loopback && matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Ok(());
    }

    if !is_https {
        return Err(anyhow!("insecure HTTP download URL rejected: {url}"));
    }

    if let Some(p) = port
        && p != 443
    {
        return Err(anyhow!("non-standard HTTPS port rejected: {p}"));
    }

    let allowed = ALLOWED_IMAGE_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    if !allowed {
        return Err(anyhow!("untrusted download host rejected: {host}"));
    }

    Ok(())
}

pub(crate) fn parse_authority_host_port(authority: &str) -> Result<(String, Option<u16>)> {
    if authority.is_empty() || authority.contains('@') {
        return Err(anyhow!("invalid URL authority"));
    }
    let (raw_host, port_str) = if let Some(bracketed) = authority.strip_prefix('[') {
        let close = bracketed
            .find(']')
            .ok_or_else(|| anyhow!("unclosed IPv6 bracket in URL authority"))?;
        let host = &bracketed[..close];
        let rest = &bracketed[close + 1..];
        let port = if rest.is_empty() {
            None
        } else if let Some(p) = rest.strip_prefix(':') {
            Some(p)
        } else {
            return Err(anyhow!("invalid characters after IPv6 host"));
        };
        (host, port)
    } else if let Some((h, p)) = authority.split_once(':') {
        if p.contains(':') {
            return Err(anyhow!("invalid port syntax in URL authority"));
        }
        (h, Some(p))
    } else {
        (authority, None)
    };

    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err(anyhow!("missing URL host"));
    }
    if authority.starts_with('[') {
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(anyhow!("invalid IPv6 literal in URL authority"));
        }
    } else if host.parse::<Ipv4Addr>().is_err() && !is_valid_dns_hostname(&host) {
        return Err(anyhow!("invalid DNS hostname in URL authority: {host}"));
    }

    let port = match port_str {
        None => None,
        Some("") => return Err(anyhow!("empty port in URL authority")),
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(anyhow!("non-numeric port in URL authority"));
            }
            let parsed = p
                .parse::<u16>()
                .map_err(|_| anyhow!("invalid port number in URL authority"))?;
            Some(parsed)
        }
    };

    Ok((host, port))
}

fn is_valid_dns_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

pub fn is_supported_image_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || (bytes.len() >= 14 && bytes.starts_with(b"BM") && bytes[6..10] == [0, 0, 0, 0])
}

pub fn safe_file_stem(id: &str) -> Result<String> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return Err(anyhow!("unsafe wallpaper ID: {id:?}"));
    }
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(160)
        .collect();
    if sanitized.is_empty() || sanitized.chars().all(|c| c == '_') {
        return Err(anyhow!("invalid wallpaper ID: {id:?}"));
    }
    Ok(sanitized)
}

fn is_nonempty_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file() && m.len() > 0)
        .unwrap_or(false)
}

pub fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    out
}

pub fn thumbnail_url(item: &WallpaperItem) -> String {
    if item.urlbase.contains('?') {
        format!("{}&w=480&h=270&c=7", item.urlbase)
    } else {
        format!("{}?w=480&h=270&c=7", item.urlbase)
    }
}

pub fn make_wallpaper_id(startdate: &str, urlbase: &str) -> String {
    let raw_suffix = urlbase
        .split("id=")
        .nth(1)
        .unwrap_or(urlbase)
        .split('&')
        .next()
        .unwrap_or("wallpaper");

    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };

    let d = clean(startdate);
    let u = clean(raw_suffix);
    let trimmed_u = if u.len() > 72 { &u[..72] } else { &u };
    format!("bing_{d}_{trimmed_u}")
}

fn is_retryable_ureq_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::StatusCode(code) => *code == 429 || *code >= 500,
        ureq::Error::BadUri(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::Http(_)
        | ureq::Error::TooManyRedirects => false,
        _ => true,
    }
}

pub fn compute_next_index(
    items: &[WallpaperItem],
    current_index: usize,
    last_applied_id: Option<&str>,
    delta: isize,
    anchor_to_applied: bool,
) -> Option<usize> {
    let len = items.len();
    if len == 0 {
        return None;
    }
    if len == 1 {
        return Some(0);
    }
    let step = if delta == 0 { 1 } else { delta };
    let base = if anchor_to_applied {
        last_applied_id
            .and_then(|id| items.iter().position(|i| i.id == id))
            .unwrap_or_else(|| current_index.min(len - 1))
    } else {
        current_index.min(len - 1)
    };
    let mut next = ((base as isize + step).rem_euclid(len as isize)) as usize;
    if anchor_to_applied && last_applied_id == Some(items[next].id.as_str()) {
        next = ((next as isize + step.signum()).rem_euclid(len as isize)) as usize;
    }
    Some(next)
}

fn dedup_by_id(items: Vec<WallpaperItem>) -> Vec<WallpaperItem> {
    let mut seen = HashSet::with_capacity(items.len());
    items
        .into_iter()
        .filter(|item| seen.insert(item.id.clone()))
        .collect()
}

pub fn sanitize_display_text(raw: &str, max_chars: usize, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    for c in raw.chars() {
        if matches!(
            c,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
        ) {
            continue;
        }
        if c.is_control() {
            if allow_newlines && c == '\n' {
                out.push('\n');
            } else if matches!(c, '\n' | '\r' | '\t') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

fn sanitize_bing_link(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        format!("https://www.bing.com{trimmed}")
    } else {
        trimmed.to_string()
    };
    if crate::wallpaper::is_safe_http_url(&candidate) {
        candidate
    } else {
        String::new()
    }
}

pub fn parse_v2_wallpapers_json(raw: &str) -> Result<Vec<WallpaperItem>> {
    let parsed: V2HpImagesResponse = serde_json::from_str(raw).context("parse v2 hpimages JSON")?;

    let items = parsed
        .images
        .into_iter()
        .filter_map(|img| {
            let urlbase = img.urlbase.trim().to_string();
            if urlbase.is_empty() || validate_download_url(&urlbase, false).is_err() {
                return None;
            }
            let startdate = sanitize_display_text(&img.startdate, 64, false);
            let full_date_string = if img.full_date_string.trim().is_empty() {
                startdate.clone()
            } else {
                sanitize_display_text(&img.full_date_string, 64, false)
            };
            let id = make_wallpaper_id(&startdate, &urlbase);
            Some(WallpaperItem {
                id,
                startdate,
                full_date_string,
                title: sanitize_display_text(&img.title, 300, false),
                headline: sanitize_display_text(&img.headline, 300, false),
                description: sanitize_display_text(&img.description, 1200, true),
                copyright_text: sanitize_display_text(&img.copyrighttext, 300, false),
                copyright_link: sanitize_bing_link(&img.copyrightlink),
                quiz_link: sanitize_bing_link(&img.quiz),
                urlbase,
                source_type: sanitize_display_text(&img.source_type, 64, false),
                local_path: None,
            })
        })
        .collect();

    Ok(dedup_by_id(items))
}

pub fn parse_classic_archive_json(raw: &str) -> Result<Vec<WallpaperItem>> {
    let parsed: ClassicArchiveResponse =
        serde_json::from_str(raw).context("parse classic HPImageArchive JSON")?;

    let items = parsed
        .images
        .into_iter()
        .filter_map(|img| {
            if !img.wp {
                return None;
            }
            let raw_url = img.urlbase.trim();
            if raw_url.is_empty() {
                return None;
            }
            let full_url = if raw_url.starts_with("https://") || raw_url.starts_with("http://") {
                raw_url.to_string()
            } else if raw_url.starts_with('/') && !raw_url.starts_with("//") {
                format!("https://www.bing.com{raw_url}_UHD.jpg")
            } else {
                return None;
            };
            if validate_download_url(&full_url, false).is_err() {
                return None;
            }
            let startdate = sanitize_display_text(&img.startdate, 64, false);
            let full_date_string = format_classic_date(&startdate);
            let id = make_wallpaper_id(&startdate, &full_url);
            Some(WallpaperItem {
                id,
                startdate,
                full_date_string,
                title: sanitize_display_text(&img.title, 300, false),
                headline: String::new(),
                description: String::new(),
                copyright_text: sanitize_display_text(&img.copyright, 300, false),
                copyright_link: sanitize_bing_link(&img.copyrightlink),
                quiz_link: sanitize_bing_link(&img.quiz),
                urlbase: full_url,
                source_type: "BingImageOfTheDay".to_string(),
                local_path: None,
            })
        })
        .collect();

    Ok(dedup_by_id(items))
}

#[allow(clippy::manual_is_multiple_of)]
fn format_classic_date(startdate: &str) -> String {
    if startdate.len() == 8
        && startdate.is_ascii()
        && let (Ok(year), Ok(month), Ok(day)) = (
            startdate[0..4].parse::<u32>(),
            startdate[4..6].parse::<u32>(),
            startdate[6..8].parse::<u32>(),
        )
    {
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                    29
                } else {
                    28
                }
            }
            _ => 0,
        };
        if (1..=max_day).contains(&day) {
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            return format!("{} {:02}, {:04}", MONTHS[(month - 1) as usize], day, year);
        }
    }
    startdate.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn url_encoding_handles_spaces_and_specials() {
        assert_eq!(url_encode_component("wild animal"), "wild%20animal");
        assert_eq!(
            url_encode_component("Animated Landscapes"),
            "Animated%20Landscapes"
        );
        assert_eq!(url_encode_component("en-US"), "en-US");
    }

    #[test]
    fn parses_v2_hpimages_and_thumbnail_url() {
        let json = r#"{
            "images": [
                {
                    "startdate": "20261215",
                    "fullDateString": "Dec 15, 2026",
                    "urlbase": "https://www.bing.com/th?id=OHR.BlackForest_EN-US3776423690_UHD.jpg",
                    "copyrighttext": "© Arnulf Hettrich/Getty Images",
                    "copyrightlink": "https://www.bing.com/search?q=Ravenna",
                    "title": "Christmas market in the Ravenna Gorge",
                    "description": "A festive scene in the Black Forest.",
                    "headline": "Aglow in the Black Forest",
                    "quiz": "https://www.bing.com/search?q=quiz",
                    "theme": ["bing"],
                    "sourceType": "BingImageOfTheDay"
                }
            ]
        }"#;
        let items = parse_v2_wallpapers_json(json).expect("parse v2");
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.title, "Christmas market in the Ravenna Gorge");
        assert_eq!(item.headline, "Aglow in the Black Forest");
        assert_eq!(item.full_date_string, "Dec 15, 2026");
        assert_eq!(
            thumbnail_url(item),
            "https://www.bing.com/th?id=OHR.BlackForest_EN-US3776423690_UHD.jpg&w=480&h=270&c=7"
        );
        assert!(item.id.starts_with("bing_20261215_OHR_BlackForest"));
    }

    #[test]
    fn parses_classic_archive_fallback() {
        let json = r#"{
            "images": [
                {
                    "startdate": "20261215",
                    "urlbase": "/th?id=OHR.BlackForest_EN-US3776423690",
                    "copyright": "Black Forest (© Test)",
                    "copyrightlink": "/search?q=Ravenna",
                    "title": "Christmas market",
                    "quiz": "/search?q=quiz"
                },
                {
                    "startdate": "20261214",
                    "urlbase": "/th?id=OHR.NotWallpaper_EN-US1234567890",
                    "copyright": "Restricted (© Test)",
                    "copyrightlink": "/search?q=restricted",
                    "title": "Not downloadable",
                    "quiz": "/search?q=quiz",
                    "wp": false
                }
            ]
        }"#;
        let items = parse_classic_archive_json(json).expect("parse classic");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].urlbase,
            "https://www.bing.com/th?id=OHR.BlackForest_EN-US3776423690_UHD.jpg"
        );
        assert_eq!(items[0].full_date_string, "Dec 15, 2026");
        assert_eq!(
            items[0].copyright_link,
            "https://www.bing.com/search?q=Ravenna"
        );
    }

    #[test]
    fn formats_classic_dates_and_handles_leap_years() {
        assert_eq!(format_classic_date("20261215"), "Dec 15, 2026");
        assert_eq!(format_classic_date("20240229"), "Feb 29, 2024");
        assert_eq!(format_classic_date("20000229"), "Feb 29, 2000");
        assert_eq!(format_classic_date("20250229"), "20250229");
        assert_eq!(format_classic_date("19000229"), "19000229");
        assert_eq!(format_classic_date("20261301"), "20261301");
        assert_eq!(format_classic_date("bad"), "bad");
        assert_eq!(format_classic_date("2026😀1"), "2026😀1");
    }

    #[test]
    fn wallpaper_id_sanitizes_unsafe_chars() {
        let id = make_wallpaper_id(
            "Wild_1",
            "https://www.bing.com/th?id=OBGA.AdobeStock_123.jpg&rf=LaDigue",
        );
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert!(id.starts_with("bing_Wild_1_OBGA_AdobeStock_123_jpg"));
    }

    #[test]
    fn compute_next_index_handles_anchoring_and_wrapping() {
        let mk = |id: &str| WallpaperItem {
            id: id.to_string(),
            startdate: "20261215".to_string(),
            full_date_string: "Dec 15, 2026".to_string(),
            title: id.to_string(),
            headline: String::new(),
            description: String::new(),
            copyright_text: String::new(),
            copyright_link: String::new(),
            quiz_link: String::new(),
            urlbase: "https://www.bing.com/th?id=x".to_string(),
            source_type: String::new(),
            local_path: None,
        };
        let empty: Vec<WallpaperItem> = Vec::new();
        assert_eq!(compute_next_index(&empty, 0, None, 1, true), None);

        let one = vec![mk("a")];
        assert_eq!(compute_next_index(&one, 0, Some("a"), 1, true), Some(0));

        let items = vec![mk("a"), mk("b"), mk("c")];
        // When current_index drifted to 0 but active wallpaper is "b" (index 1),
        // tray Next (anchor_to_applied = true) must advance to "c" (index 2), NOT "b"!
        assert_eq!(compute_next_index(&items, 0, Some("b"), 1, true), Some(2));
        // Wrap around forward & backward.
        assert_eq!(compute_next_index(&items, 0, Some("c"), 1, true), Some(0));
        assert_eq!(compute_next_index(&items, 0, Some("a"), -1, true), Some(2));
        // Home preview stepping (anchor_to_applied = false) uses current_index.
        assert_eq!(compute_next_index(&items, 0, Some("b"), 1, false), Some(1));
    }

    #[test]
    fn parses_v2_deduplicates_duplicate_ids() {
        let json = r#"{
            "images": [
                {"startdate": "20261215", "urlbase": "https://www.bing.com/th?id=OHR.Dup_UHD.jpg", "title": "First"},
                {"startdate": "20261215", "urlbase": "https://www.bing.com/th?id=OHR.Dup_UHD.jpg", "title": "Duplicate"},
                {"startdate": "20261214", "urlbase": "https://www.bing.com/th?id=OHR.Second_UHD.jpg", "title": "Second"}
            ]
        }"#;
        let items = parse_v2_wallpapers_json(json).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "First");
        assert_eq!(items[1].title, "Second");
    }

    #[test]
    fn resolves_redirect_locations() {
        assert_eq!(
            resolve_redirect_url("https://www.bing.com/th?id=a", "https://cdn.bing.com/b.jpg")
                .unwrap(),
            "https://cdn.bing.com/b.jpg"
        );
        assert_eq!(
            resolve_redirect_url("https://www.bing.com/th?id=a", "//cdn.bing.com/b.jpg").unwrap(),
            "https://cdn.bing.com/b.jpg"
        );
        assert_eq!(
            resolve_redirect_url("https://www.bing.com/a/b", "/th?id=c").unwrap(),
            "https://www.bing.com/th?id=c"
        );
        assert_eq!(
            resolve_redirect_url("https://www.bing.com/a/b", "c.jpg").unwrap(),
            "https://www.bing.com/a/c.jpg"
        );
        assert_eq!(
            resolve_redirect_url("https://www.bing.com/a", "file:///etc/passwd").unwrap(),
            "file:///etc/passwd"
        );
        assert!(resolve_redirect_url("https://www.bing.com/a", "   ").is_err());
    }

    #[test]
    fn sanitize_display_text_strips_escapes_and_bidi_controls() {
        let dirty = "Hello\x1b]52;c;evil\x07\x1b[2J\u{202E}World\r\nLine2\0";
        let single_line = sanitize_display_text(dirty, 300, false);
        assert!(!single_line.contains('\x1b'));
        assert!(!single_line.contains('\x07'));
        assert!(!single_line.contains('\u{202E}'));
        assert!(!single_line.contains('\0'));
        assert!(!single_line.contains('\n'));
        assert!(single_line.contains("Hello"));
        assert!(single_line.contains("World"));

        let multi_line = sanitize_display_text("Line1\nLine2\x1b[31m!", 300, true);
        assert_eq!(multi_line, "Line1\nLine2[31m!");
    }

    #[test]
    fn classic_parser_blocks_relative_host_injection_and_bad_links() {
        let json = r#"{
            "images": [
                {
                    "startdate": "20261215",
                    "urlbase": ".evil.bing.com/x",
                    "title": "Injected host suffix"
                },
                {
                    "startdate": "20261214",
                    "urlbase": "//evil.example.com/x",
                    "title": "Protocol-relative external"
                },
                {
                    "startdate": "20261213",
                    "urlbase": "/th?id=OHR.Good_UHD",
                    "copyrightlink": "javascript:alert(1)",
                    "quiz": "https://evil.example.com/quiz",
                    "title": "Valid image with unsafe links"
                }
            ]
        }"#;
        let items = parse_classic_archive_json(json).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Valid image with unsafe links");
        assert_eq!(items[0].copyright_link, "");
        assert_eq!(items[0].quiz_link, "");
    }

    #[test]
    fn permitted_connect_ip_blocks_non_global_ranges() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(!is_permitted_connect_ip(ip("203.0.113.1"), false));
        assert!(is_permitted_connect_ip(ip("13.107.21.200"), false));
        assert!(is_permitted_connect_ip(ip("2620:1ec:c11::200"), false));

        assert!(!is_permitted_connect_ip(ip("127.0.0.1"), false));
        assert!(is_permitted_connect_ip(ip("127.0.0.1"), true));
        assert!(!is_permitted_connect_ip(ip("::1"), false));
        assert!(is_permitted_connect_ip(ip("::1"), true));

        assert!(!is_permitted_connect_ip(ip("10.0.0.1"), false));
        assert!(!is_permitted_connect_ip(ip("172.16.0.1"), false));
        assert!(!is_permitted_connect_ip(ip("192.168.1.1"), false));
        assert!(!is_permitted_connect_ip(ip("169.254.169.254"), false));
        assert!(!is_permitted_connect_ip(ip("100.64.0.1"), false));
        assert!(!is_permitted_connect_ip(ip("0.0.0.0"), false));
        assert!(!is_permitted_connect_ip(ip("fe80::1"), false));
        assert!(!is_permitted_connect_ip(ip("fc00::1"), false));
        assert!(!is_permitted_connect_ip(
            ip("::ffff:169.254.169.254"),
            false
        ));
        assert!(!is_permitted_connect_ip(ip("::ffff:127.0.0.1"), false));
        assert!(is_permitted_connect_ip(ip("::ffff:127.0.0.1"), true));
    }

    #[test]
    fn url_validation_rejects_backslash_and_malformed_hosts() {
        assert!(validate_download_url(r"https://evil.com\.bing.com/a.jpg", false).is_err());
        assert!(validate_download_url("https://bad_host.bing.com/a.jpg", false).is_err());
        assert!(validate_download_url("https://-bad.bing.com/a.jpg", false).is_err());
        assert!(validate_download_url("https://www.bing.com/th?id=a.jpg", false).is_ok());
    }

    #[test]
    fn parsers_reject_loopback_urls() {
        let v2 = r#"{"images":[{"startdate":"20261215","urlbase":"http://127.0.0.1:8080/x.jpg","title":"Loop"}]}"#;
        assert!(parse_v2_wallpapers_json(v2).unwrap().is_empty());

        let classic = r#"{"images":[{"startdate":"20261215","urlbase":"http://localhost/x.jpg","title":"Loop"}]}"#;
        assert!(parse_classic_archive_json(classic).unwrap().is_empty());
    }

    #[test]
    fn content_length_rejects_conflicting_duplicates_and_strict_bmp_magic() {
        let mut h = ureq::http::HeaderMap::new();
        h.append("content-length", ureq::http::HeaderValue::from_static("42"));
        h.append("content-length", ureq::http::HeaderValue::from_static("42"));
        assert_eq!(parse_declared_content_length(&h).unwrap(), Some(42));

        h.append("content-length", ureq::http::HeaderValue::from_static("99"));
        assert!(parse_declared_content_length(&h).is_err());

        assert!(!is_supported_image_bytes(b"BM error page!"));
        assert!(is_supported_image_bytes(
            b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00"
        ));
    }
}
