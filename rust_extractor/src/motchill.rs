//! Motchill (motchilln.me): its catalog, film pages and episodes, and playback.
//!
//! The site is a WordPress front over three video hosts, offered per episode as servers:
//! - `main`: a KKPhim-network HLS playlist (`kvp*.com`), readable cross-origin, with that
//!   network's ad breaks spliced in, which the players already know how to cut;
//! - `nguonc`: a `streamc.xyz` embed whose playlist is issued by a bootstrap call and whose
//!   segments answer only that embed's Referer;
//! - `vsmov`: a `streamvsmov.com` embed whose segments are MPEG-TS behind a PNG header, not
//!   readable cross-origin, with soft subtitles as WebVTT files.
//!
//! Each becomes one HLS playlist served by the engine: `main` with absolute segment links, the
//! other two with their segments read through the engine's segment proxy. Every engine link
//! that makes the engine fetch something carries an HMAC, so the proxy reads only what the
//! engine itself handed out.

use crate::scraper::{clean_html_text, extract_attr, extract_between};
use crate::{hmac_sha256, url_encode, DEFAULT_UA};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::sync::{Condvar, LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const SITE: &str = "https://motchilln.me";

/// Site pages in flight at once; the site is slow to build them, so a few at a time is plenty.
const MAX_SITE_REQUESTS: usize = 4;
/// Posters in flight at once: a list page names 92 of them.
const MAX_IMAGE_REQUESTS: usize = 8;
/// A poster is tens of kilobytes; anything far larger is not one.
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// How much of a segment's head is searched for its first timestamps.
const PTS_SEARCH_BYTES: usize = 256 * 1024;
const LIST_TTL: Duration = Duration::from_secs(300);
const FILM_TTL: Duration = Duration::from_secs(600);
const WATCH_TTL: Duration = Duration::from_secs(1200);
const DIRECTORY_TTL: Duration = Duration::from_secs(6 * 3600);
/// Issued `nguonc` playlists live an hour; signed `vsmov` masters similarly long.
const PLAYLIST_TTL: Duration = Duration::from_secs(1500);
/// How far into a proxied segment its MPEG-TS start is looked for.
const TS_SEARCH_BYTES: usize = 8192;
const TS_PACKET: usize = 188;

/// Video hosts: Nguồn C's hosts refuse HTTP/1.1, so these requests go out over HTTP/2.
static MEDIA_CLIENT: LazyLock<reqwest::blocking::Client> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .user_agent(DEFAULT_UA)
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(16)
        .build()
        .expect("the HTTP client builds with static settings")
});

/// A request to a video host, with its player's Referer and Origin when it needs them.
fn media_get(url: &str, referer: Option<&str>) -> Result<reqwest::blocking::Response, String> {
    let mut req = MEDIA_CLIENT.get(url);
    if let Some(referer) = referer.filter(|r| !r.is_empty()) {
        req = req.header("Referer", referer);
        if let Some(origin) = origin_of(referer) {
            req = req.header("Origin", origin);
        }
    }
    req.send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|e| format!("UPSTREAM_DOWN: Máy chủ phim không trả lời ({})", error_chain(&e)))
}

/// An error and its causes on one line; reqwest's own message leaves out why a request failed.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        cause = inner.source();
    }
    text
}

// ───────────────────────────── small infrastructure ─────────────────────────────

struct TtlCache {
    ttl: Duration,
    max: usize,
    map: Mutex<HashMap<String, (Instant, String)>>,
}

impl TtlCache {
    fn new(ttl: Duration, max: usize) -> Self {
        Self { ttl, max, map: Mutex::new(HashMap::new()) }
    }

    fn get(&self, key: &str) -> Option<String> {
        let map = self.map.lock().unwrap();
        map.get(key)
            .filter(|(at, _)| at.elapsed() < self.ttl)
            .map(|(_, value)| value.clone())
    }

    fn put(&self, key: String, value: String) {
        let mut map = self.map.lock().unwrap();
        if map.len() >= self.max {
            let ttl = self.ttl;
            map.retain(|_, (at, _)| at.elapsed() < ttl);
            if map.len() >= self.max {
                map.clear();
            }
        }
        map.insert(key, (Instant::now(), value));
    }

    fn get_or_try(&self, key: &str, fetch: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
        if let Some(hit) = self.get(key) {
            return Ok(hit);
        }
        let value = fetch()?;
        self.put(key.to_string(), value.clone());
        Ok(value)
    }
}

static LIST_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(LIST_TTL, 256));
static FILM_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(FILM_TTL, 256));
static WATCH_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(WATCH_TTL, 512));
static DIRECTORY_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(DIRECTORY_TTL, 2));
static PLAYLIST_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(PLAYLIST_TTL, 256));

/// Caps the requests in flight to one kind of upstream.
struct Gate {
    max: usize,
    busy: Mutex<usize>,
    freed: Condvar,
}

static SITE_GATE: Gate = Gate { max: MAX_SITE_REQUESTS, busy: Mutex::new(0), freed: Condvar::new() };
static IMAGE_GATE: Gate = Gate { max: MAX_IMAGE_REQUESTS, busy: Mutex::new(0), freed: Condvar::new() };

fn through_gate<T>(gate: &'static Gate, work: impl FnOnce() -> T) -> T {
    {
        let mut busy = gate.busy.lock().unwrap();
        while *busy >= gate.max {
            busy = gate.freed.wait(busy).unwrap();
        }
        *busy += 1;
    }
    struct Release(&'static Gate);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0.busy.lock().unwrap() -= 1;
            self.0.freed.notify_one();
        }
    }
    let _release = Release(gate);
    work()
}

static PROXY_KEY: OnceLock<[u8; 32]> = OnceLock::new();

/// The key engine links are signed with; set once at startup so links survive a restart.
pub fn set_proxy_key(key: [u8; 32]) {
    let _ = PROXY_KEY.set(key);
}

fn proxy_key() -> &'static [u8; 32] {
    PROXY_KEY.get_or_init(|| {
        let mut key = [0_u8; 32];
        let _ = getrandom::getrandom(&mut key);
        key
    })
}

fn sign(parts: &[&str]) -> String {
    let mac = hmac_sha256(proxy_key(), parts.join("\n").as_bytes());
    mac[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn signed(parts: &[&str], sig: &str) -> bool {
    let expected = sign(parts);
    expected.len() == sig.len()
        && expected
            .bytes()
            .zip(sig.bytes())
            .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

// ───────────────────────────── text helpers ─────────────────────────────

/// Plain text of an HTML fragment, with numeric entities (`&#8211;`) decoded too.
fn text(raw: &str) -> String {
    let cleaned = clean_html_text(raw);
    let mut out = String::with_capacity(cleaned.len());
    let mut rest = cleaned.as_str();
    while let Some(pos) = rest.find("&#") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        let (digits, radix) = match after.strip_prefix(['x', 'X']) {
            Some(hex) => (hex, 16),
            None => (after, 10),
        };
        let len = digits.find(';').filter(|&n| n > 0 && n <= 8);
        let decoded = len
            .and_then(|n| u32::from_str_radix(&digits[..n], radix).ok())
            .and_then(char::from_u32);
        match (decoded, len) {
            (Some(ch), Some(n)) => {
                out.push(ch);
                rest = &digits[n + 1..];
            }
            _ => {
                out.push_str("&#");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn attr_text(tag: &str, attr: &str) -> String {
    extract_attr(tag, attr).map(text).unwrap_or_default()
}

fn absolute(src: &str) -> String {
    let src = src.trim();
    if src.starts_with("https://") || src.starts_with("http://") {
        src.to_string()
    } else if let Some(rest) = src.strip_prefix("//") {
        format!("https://{rest}")
    } else if src.starts_with('/') {
        format!("{SITE}{src}")
    } else if src.is_empty() {
        String::new()
    } else {
        format!("{SITE}/{src}")
    }
}

/// A site image as viewers load it: from the engine's own image route on the image host,
/// since the ISPs that block the site block its images too.
fn image_url(src: &str) -> String {
    let url = absolute(src);
    match url.strip_prefix(SITE).and_then(|path| path.strip_prefix("/wp-content/uploads/")) {
        Some(rest) => format!("{}/mc-img/{rest}", IMAGE_ORIGIN.as_str()),
        None => url,
    }
}

/// The engine's public image host (`PUBLIC_CDN_ORIGIN`, as for the anime posters).
static IMAGE_ORIGIN: LazyLock<String> = LazyLock::new(|| {
    std::env::var("PUBLIC_CDN_ORIGIN")
        .ok()
        .map(|origin| origin.trim().trim_end_matches('/').to_string())
        .filter(|origin| !origin.is_empty())
        .unwrap_or_else(|| "https://cdn1.lvn123.site".into())
});

/// The site keeps each film's wide key art beside its vertical poster.
fn backdrop_of(poster: &str) -> String {
    match poster.strip_suffix("-thumb.webp") {
        Some(stem) => format!("{stem}-poster.webp"),
        None => poster.to_string(),
    }
}

pub fn valid_slug(slug: &str) -> bool {
    (1..=200).contains(&slug.len())
        && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `/phim/<slug>` of a site link, absolute or root-relative.
fn film_slug(href: &str) -> Option<&str> {
    let rest = &href[href.find("/phim/")? + "/phim/".len()..];
    let slug = rest.split(['/', '?', '#']).next()?;
    valid_slug(slug).then_some(slug)
}

fn year_in(value: &str) -> Option<u32> {
    let last = value.split_whitespace().last()?;
    let year = last.trim_matches(|c: char| !c.is_ascii_digit()).parse::<u32>().ok()?;
    (1900..=2100).contains(&year).then_some(year)
}

/// Resolve an HLS URI against the playlist it came from.
fn join_url(base: &str, rel: &str) -> String {
    if rel.starts_with("https://") || rel.starts_with("http://") {
        return rel.to_string();
    }
    let scheme_end = base.find("://").map_or(0, |p| p + 3);
    if let Some(rest) = rel.strip_prefix("//") {
        return format!("{}{rest}", &base[..scheme_end]);
    }
    if rel.starts_with('/') {
        let host_end = base[scheme_end..].find('/').map_or(base.len(), |p| scheme_end + p);
        return format!("{}{rel}", &base[..host_end]);
    }
    let base = base.split(['?', '#']).next().unwrap_or(base);
    let dir_end = base[scheme_end..].rfind('/').map_or(base.len(), |p| scheme_end + p + 1);
    format!("{}{rel}", &base[..dir_end])
}

fn origin_of(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")? + 3;
    let host_end = url[scheme_end..].find(['/', '?', '#']).map_or(url.len(), |p| scheme_end + p);
    Some(&url[..host_end])
}

fn host_of(url: &str) -> Option<&str> {
    origin_of(url).map(|origin| &origin[origin.find("://").map_or(0, |p| p + 3)..])
}

// ───────────────────────────── site pages ─────────────────────────────

/// How the engine reaches the site. Vietnamese ISPs block it by DNS and SNI, so it is read
/// through the ProtonVPN container's HTTP proxy (`MOTCHILL_PROXY`, e.g.
/// `http://motchill-vpn:8888`); without one, through a relay (`MOTCHILL_RELAY`, a Cloudflare
/// Worker that answers only with `MOTCHILL_RELAY_KEY`); without either, directly.
enum SiteRoute {
    Proxy(ureq::Agent),
    Relay { agent: ureq::Agent, base: String, key: String },
    Direct(ureq::Agent),
}

fn page_agent(proxy: Option<ureq::Proxy>) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(DEFAULT_UA)
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(20))
        .timeout_write(Duration::from_secs(10))
        .max_idle_connections(16)
        .max_idle_connections_per_host(8);
    if let Some(proxy) = proxy {
        builder = builder.proxy(proxy);
    }
    builder.build()
}

static SITE_ROUTE: LazyLock<Result<SiteRoute, String>> = LazyLock::new(|| {
    let env = |name: &str| {
        std::env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
    };
    if let Some(proxy) = env("MOTCHILL_PROXY") {
        let proxy = ureq::Proxy::new(&proxy)
            .map_err(|e| format!("UNAVAILABLE: MOTCHILL_PROXY không hợp lệ ({e})"))?;
        return Ok(SiteRoute::Proxy(page_agent(Some(proxy))));
    }
    if let Some(base) = env("MOTCHILL_RELAY") {
        return Ok(SiteRoute::Relay {
            agent: page_agent(None),
            base: base.trim_end_matches('/').to_string(),
            key: env("MOTCHILL_RELAY_KEY").unwrap_or_default(),
        });
    }
    Ok(SiteRoute::Direct(page_agent(None)))
});

/// A request for `path` on the site along the configured route.
fn site_request(path: &str) -> Result<ureq::Request, String> {
    let route = SITE_ROUTE.as_ref().map_err(String::clone)?;
    let req = match route {
        SiteRoute::Proxy(agent) | SiteRoute::Direct(agent) => agent.get(&format!("{SITE}{path}")),
        SiteRoute::Relay { agent, base, key } => agent.get(&format!("{base}{path}")).set("X-Relay-Key", key),
    };
    Ok(req.set("Referer", &format!("{SITE}/")).set("Accept-Language", "vi-VN,vi;q=0.9"))
}

/// Call the site, once more after a network failure or a server error.
fn call_site(path: &str) -> Result<ureq::Response, String> {
    let mut last = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(500));
        }
        match site_request(path)?.call() {
            Ok(resp) => return Ok(resp),
            Err(ureq::Error::Status(404, _)) => {
                return Err("NOT_FOUND: Không tìm thấy trang này trên Motchill".into())
            }
            Err(ureq::Error::Status(code, _)) => {
                last = format!("mã {code}");
                if code < 500 && code != 429 {
                    break;
                }
            }
            Err(err) => last = err.to_string(),
        }
    }
    Err(format!("UPSTREAM_DOWN: Motchill không phản hồi ({last})"))
}

fn fetch_site(path: &str) -> Result<String, String> {
    through_gate(&SITE_GATE, || {
        call_site(path)?
            .into_string()
            .map_err(|e| format!("UPSTREAM_DOWN: Không đọc được trang Motchill: {e}"))
    })
}

/// A poster path under the site's `wp-content/uploads/`: `<year>/<month>/<file>.<image ext>`.
fn valid_image_path(rest: &str) -> bool {
    let parts: Vec<&str> = rest.split('/').collect();
    let digits = |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    let [year, month, file] = parts.as_slice() else {
        return false;
    };
    let lower = file.to_ascii_lowercase();
    digits(year, 4)
        && digits(month, 2)
        && (5..=200).contains(&file.len())
        && !file.starts_with('.')
        && file.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && [".webp", ".jpg", ".jpeg", ".png", ".gif"].iter().any(|ext| lower.ends_with(ext))
}

/// `/mc-img/<year>/<month>/<file>`: one poster, read along the site route.
pub fn image(rest: &str) -> Result<(String, Vec<u8>), String> {
    if !valid_image_path(rest) {
        return Err("BAD_REQUEST: Đường dẫn ảnh không hợp lệ".into());
    }
    through_gate(&IMAGE_GATE, || {
        let resp = call_site(&format!("/wp-content/uploads/{rest}"))?;
        let content_type = resp.header("Content-Type").unwrap_or("").to_string();
        if !content_type.starts_with("image/") {
            return Err("UPSTREAM_DOWN: Motchill không trả ảnh".into());
        }
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_IMAGE_BYTES)
            .read_to_end(&mut body)
            .map_err(|e| format!("UPSTREAM_DOWN: Ảnh bị ngắt giữa chừng ({e})"))?;
        Ok((content_type, body))
    })
}

/// Film cards of a list or search page.
pub fn parse_list(html: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<li class=\"item no-margin-left") {
        let from = &rest[pos..];
        let end = from.find("</li>").map_or(from.len(), |e| e + "</li>".len());
        if let Some(item) = parse_item(&from[..end]) {
            items.push(item);
        }
        rest = &from[end..];
    }
    items
}

fn parse_item(block: &str) -> Option<Value> {
    let slug = film_slug(extract_attr(block, "href")?)?;
    let poster = extract_attr(block, "data-original").map(image_url).unwrap_or_default();
    let heading = extract_between(block, "<h3 class=\"name-title\">", "</h3>").unwrap_or("");
    let title = heading
        .find('>')
        .and_then(|start| heading[start + 1..].split("</a>").next())
        .map(text)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| attr_text(block, "title"));
    Some(json!({
        "slug": slug,
        "title": title,
        "original_title": extract_between(block, "<span class=\"original-title-home\">", "</span>")
            .map(text)
            .unwrap_or_default(),
        "year": year_in(&attr_text(heading, "title")).unwrap_or(0),
        "label": extract_between(block, "<span class=\"label\">", "</span>").map(text).unwrap_or_default(),
        "backdrop": backdrop_of(&poster),
        "poster": poster,
    }))
}

/// The last page number a list's pager names; a list without a pager has one page.
pub fn parse_total_pages(html: &str) -> u32 {
    let Some(pager) = extract_between(html, "<div class=\"pagination\">", "</div>") else {
        return 1;
    };
    let mut last = 1;
    for piece in pager.split("/page/").skip(1).chain(pager.split("current\">").skip(1)) {
        let digits: String = piece.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = digits.parse::<u32>() {
            last = last.max(n);
        }
    }
    last
}

fn list_answer(html: &str, page: u32) -> String {
    json!({
        "success": true,
        "page": page,
        "total_pages": parse_total_pages(html),
        "items": parse_list(html),
    })
    .to_string()
}

fn valid_list_path(path: &str) -> bool {
    if path == "phim" {
        return true;
    }
    match path.split_once('/') {
        Some((kind, slug)) => {
            matches!(kind, "danh-sach" | "the-loai" | "quoc-gia") && valid_slug(slug)
        }
        None => false,
    }
}

/// One page of a list: `phim` (newest), `danh-sach/<slug>`, `the-loai/<slug>`, `quoc-gia/<slug>`.
pub fn list(path: &str, page: u32) -> Result<String, String> {
    let path = path.trim_matches('/');
    if !valid_list_path(path) {
        return Err("BAD_REQUEST: Danh sách Motchill không hợp lệ".into());
    }
    let page = page.clamp(1, 10_000);
    let url_path = if page > 1 { format!("/{path}/page/{page}") } else { format!("/{path}") };
    LIST_CACHE.get_or_try(&url_path, || Ok(list_answer(&fetch_site(&url_path)?, page)))
}

pub fn search(query: &str, page: u32) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 100 {
        return Err("BAD_REQUEST: Từ khóa tìm kiếm không hợp lệ".into());
    }
    let page = page.clamp(1, 1000);
    let encoded = url_encode(query);
    let url_path = if page > 1 { format!("/page/{page}/?s={encoded}") } else { format!("/?s={encoded}") };
    LIST_CACHE.get_or_try(&url_path, || Ok(list_answer(&fetch_site(&url_path)?, page)))
}

/// `(slug, name)` of every `href="<prefix><slug>"` link, first name kept, in page order.
fn menu_links(html: &str, prefix: &str) -> Vec<Value> {
    let mut seen = Vec::<String>::new();
    let mut out = Vec::new();
    for piece in html.split("href=\"").skip(1) {
        let Some(href_end) = piece.find('"') else { continue };
        let href = piece[..href_end].strip_prefix(SITE).unwrap_or(&piece[..href_end]);
        let Some(slug) = href.strip_prefix(prefix).map(|s| s.trim_end_matches('/')) else { continue };
        if !valid_slug(slug) || seen.iter().any(|s| s == slug) {
            continue;
        }
        let name = piece[href_end..]
            .find('>')
            .and_then(|start| piece[href_end + start + 1..].split("</a>").next())
            .map(text)
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        seen.push(slug.to_string());
        out.push(json!({ "slug": slug, "name": name }));
    }
    out
}

fn list_name(slug: &str, parsed: &str) -> String {
    match slug {
        "phim-bo" => "Phim bộ".into(),
        "phim-le" => "Phim lẻ".into(),
        "phim-chieu-rap" => "Phim chiếu rạp".into(),
        "tv-shows" => "TV Shows".into(),
        "hoat-hinh" => "Hoạt hình".into(),
        _ => parsed.to_string(),
    }
}

pub fn parse_directories(html: &str) -> Value {
    let lists: Vec<Value> = menu_links(html, "/danh-sach/")
        .into_iter()
        .map(|item| {
            let slug = item["slug"].as_str().unwrap_or("").to_string();
            let name = list_name(&slug, item["name"].as_str().unwrap_or(""));
            json!({ "slug": slug, "name": name })
        })
        .collect();
    json!({
        "success": true,
        "lists": lists,
        "categories": menu_links(html, "/the-loai/"),
        "countries": menu_links(html, "/quoc-gia/"),
    })
}

pub fn directories() -> Result<String, String> {
    DIRECTORY_CACHE.get_or_try("directories", || Ok(parse_directories(&fetch_site("/")?).to_string()))
}

/// `(href, text)` of each link in a fragment.
fn links(fragment: &str) -> Vec<(String, String)> {
    fragment
        .split("<a ")
        .skip(1)
        .filter_map(|piece| {
            let href = extract_attr(piece, "href")?.to_string();
            let inner = piece[piece.find('>')? + 1..].split("</a>").next()?;
            Some((href, text(inner)))
        })
        .collect()
}

fn slug_links(fragment: &str, prefix: &str) -> Vec<Value> {
    links(fragment)
        .into_iter()
        .filter_map(|(href, name)| {
            let path = href.strip_prefix(SITE).unwrap_or(&href);
            let slug = path.strip_prefix(prefix)?.trim_end_matches('/');
            (valid_slug(slug) && !name.is_empty()).then(|| json!({ "slug": slug, "name": name }))
        })
        .collect()
}

/// The facts table of a film page: label (without its colon) → value fragment.
fn facts(html: &str) -> Vec<(String, &str)> {
    let Some(table) = extract_between(html, "<div class=\"dinfo\">", "</dl>") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for piece in table.split("<dt>").skip(1) {
        let Some((label, rest)) = piece.split_once("</dt>") else { continue };
        let Some(dd) = rest.find("<dd").and_then(|p| rest[p..].find('>').map(|q| p + q + 1)) else {
            continue;
        };
        let value = rest[dd..].split("</dd>").next().unwrap_or("");
        out.push((text(label).trim_end_matches(':').trim().to_string(), value));
    }
    out
}

/// A film page without its episodes: `(detail, first watch link)`.
pub fn parse_film(html: &str, slug: &str) -> Result<(Value, Option<String>), String> {
    let title = extract_between(html, "<span class=\"title\" itemprop=\"name\">", "</span>")
        .map(text)
        .filter(|t| !t.is_empty())
        .ok_or("NOT_FOUND: Không tìm thấy phim này trên Motchill")?;
    let real_name = extract_between(html, "<span class=\"real-name\">", "</span>").map(text).unwrap_or_default();
    let (original_title, mut year) = match real_name.rsplit_once('(') {
        Some((name, tail)) if year_in(tail).is_some() => (name.trim().to_string(), year_in(tail)),
        _ => (real_name.clone(), None),
    };
    let poster = html
        .find("itemprop=\"image\"")
        .and_then(|pos| extract_attr(&html[pos..], "src"))
        .or_else(|| {
            extract_between(html, "<meta property=\"og:image\" content=\"", "\"")
        })
        .map(image_url)
        .unwrap_or_default();

    let mut detail = json!({
        "success": true,
        "slug": slug,
        "title": title,
        "original_title": original_title,
        "backdrop": backdrop_of(&poster),
        "poster": poster,
        "description": html
            .find("id=\"info-film\"")
            .and_then(|pos| extract_between(&html[pos..], "<div class=\"tab\">", "</div>"))
            .map(text)
            .unwrap_or_default(),
        "label": "",
        "episode_total": "",
        "duration": "",
        "language": "",
        "state": "",
        "countries": [],
        "categories": [],
        "directors": [],
        "actors": [],
        "list": Value::Null,
    });
    for (label, value) in facts(html) {
        let names = || -> Vec<String> {
            links(value).into_iter().map(|(_, name)| name).filter(|n| !n.is_empty()).collect()
        };
        match label.as_str() {
            "Trạng thái" => detail["label"] = json!(text(value)),
            "Số tập" => detail["episode_total"] = json!(text(value)),
            "Thời lượng" => detail["duration"] = json!(text(value)),
            "Ngôn ngữ" => detail["language"] = json!(text(value)),
            "Tình trạng" => detail["state"] = json!(text(value)),
            "Quốc gia" => detail["countries"] = json!(slug_links(value, "/quoc-gia/")),
            "Thể loại" => detail["categories"] = json!(slug_links(value, "/the-loai/")),
            "Đạo diễn" => detail["directors"] = json!(names()),
            "Diễn viên" => detail["actors"] = json!(names()),
            "Năm sản xuất" => year = year.or_else(|| year_in(&text(value))),
            _ => {}
        }
    }
    detail["year"] = json!(year.unwrap_or(0));
    if let Some(crumbs) = extract_between(html, "<ol class=\"breadcrumb\"", "</ol>") {
        if let Some(list) = slug_links(crumbs, "/danh-sach/").into_iter().next() {
            detail["list"] = list;
        }
    }
    let watch_prefix = format!("/phim/{slug}/");
    let watch = html.split("href=\"").skip(1).find_map(|piece| {
        let href = &piece[..piece.find('"')?];
        let path = href.strip_prefix(SITE).unwrap_or(href);
        let tap = path.strip_prefix(&watch_prefix)?;
        (tap.starts_with("tap-") && valid_slug(tap)).then(|| format!("{SITE}{path}"))
    });
    Ok((detail, watch))
}

/// One server offered on a watch page.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub kind: String,
    pub link: String,
}

/// The episode lists and the servers of a watch page.
pub fn parse_watch(html: &str) -> (Vec<Value>, Vec<Source>) {
    let mut servers = Vec::new();
    for piece in html.split("<div class=\"server-episode-block\">").skip(1) {
        let name = text(piece.split("</div>").next().unwrap_or(""));
        let name = name.trim_matches(|c: char| c == '#' || c == ':' || c.is_whitespace()).to_string();
        let Some(list) = extract_between(piece, "<div class=\"list-episode\">", "</div>") else { continue };
        let episodes: Vec<Value> = links(list)
            .into_iter()
            .filter_map(|(href, label)| {
                let url = absolute(&href);
                let tap = url.trim_end_matches('/').rsplit('/').next()?.to_string();
                (url.starts_with(&format!("{SITE}/phim/")) && valid_slug(&tap))
                    .then(|| json!({ "name": label, "slug": tap, "watch_url": url }))
            })
            .collect();
        if !episodes.is_empty() {
            servers.push(json!({ "name": name, "episodes": episodes }));
        }
    }
    let sources = html
        .split("chooseStreamingServer(this)\"")
        .skip(1)
        .filter_map(|piece| {
            let tag = &piece[..piece.find('>')?];
            let kind = extract_attr(tag, "data-source")?.to_string();
            let link = extract_attr(tag, "data-link")?.replace("&amp;", "&").replace("http://", "https://");
            (!link.is_empty()).then_some(Source { kind, link })
        })
        .collect();
    (servers, sources)
}

/// `(slug, episode)` of a site watch link.
pub fn parse_watch_url(url: &str) -> Option<(&str, &str)> {
    let path = url.trim().strip_prefix(SITE)?.strip_prefix("/phim/")?;
    let (slug, tap) = path.trim_end_matches('/').split_once('/')?;
    (valid_slug(slug) && tap.starts_with("tap-") && valid_slug(tap)).then_some((slug, tap))
}

pub fn is_watch_url(url: &str) -> bool {
    parse_watch_url(url).is_some()
}

/// The watch page of one episode, read once: `{"servers": [...], "sources": [...]}`.
fn watch_page(slug: &str, tap: &str) -> Result<Value, String> {
    let path = format!("/phim/{slug}/{tap}");
    let body = WATCH_CACHE.get_or_try(&path, || {
        let (servers, sources) = parse_watch(&fetch_site(&path)?);
        let sources: Vec<Value> =
            sources.into_iter().map(|s| json!({ "kind": s.kind, "link": s.link })).collect();
        Ok(json!({ "servers": servers, "sources": sources }).to_string())
    })?;
    serde_json::from_str(&body).map_err(|e| format!("UPSTREAM_DOWN: {e}"))
}

pub fn film(slug: &str) -> Result<String, String> {
    if !valid_slug(slug) {
        return Err("BAD_REQUEST: Mã phim không hợp lệ".into());
    }
    FILM_CACHE.get_or_try(slug, || {
        let (mut detail, watch) = parse_film(&fetch_site(&format!("/phim/{slug}"))?, slug)?;
        let servers = match watch.as_deref().and_then(parse_watch_url) {
            Some((s, tap)) => watch_page(s, tap)?["servers"].clone(),
            None => json!([]),
        };
        detail["servers"] = servers;
        Ok(detail.to_string())
    })
}

// ───────────────────────────── playback ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Main,
    NguonC,
    Vsmov,
}

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "main" => Some(Self::Main),
            "nguonc" => Some(Self::NguonC),
            "vsmov" => Some(Self::Vsmov),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::NguonC => "nguonc",
            Self::Vsmov => "vsmov",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Main => "Motchill · Nguồn chính",
            Self::NguonC => "Motchill · Nguồn C",
            Self::Vsmov => "Motchill · VSMov",
        }
    }
}

/// The playlists of one source: a master when subtitles come along, and the media playlist.
struct Built {
    master: Option<String>,
    media: String,
}

fn get_text(url: &str, referer: Option<&str>) -> Result<String, String> {
    media_get(url, referer)?
        .text()
        .map_err(|e| format!("UPSTREAM_DOWN: Không đọc được danh sách phát ({e})"))
}

fn stream_inf_bandwidth(tag: &str) -> u64 {
    tag.split(',')
        .find_map(|part| part.trim().strip_prefix("BANDWIDTH="))
        .and_then(|v| v.trim_matches('"').parse().ok())
        .unwrap_or(0)
}

/// The media playlist behind `url` (the best variant of a master) and its own URL.
fn media_playlist(url: &str, referer: Option<&str>) -> Result<(String, String), String> {
    let text = get_text(url, referer)?;
    if !text.trim_start().starts_with("#EXTM3U") {
        return Err("UPSTREAM_DOWN: Máy chủ phim không trả danh sách phát".into());
    }
    if !text.contains("#EXT-X-STREAM-INF") {
        return Ok((url.to_string(), text));
    }
    let mut best: Option<(u64, String)> = None;
    let mut pending: Option<u64> = None;
    for line in text.lines().map(str::trim) {
        if let Some(tag) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(stream_inf_bandwidth(tag));
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(bandwidth) = pending.take() {
                if best.as_ref().map_or(true, |(b, _)| bandwidth > *b) {
                    best = Some((bandwidth, join_url(url, line)));
                }
            }
        }
    }
    let (_, variant) = best.ok_or("UPSTREAM_DOWN: Danh sách phát không có luồng nào")?;
    let media = get_text(&variant, referer)?;
    Ok((variant, media))
}

/// Make every URI of a media playlist absolute, then pass it through `map`.
fn rewrite(playlist: &str, base: &str, map: impl Fn(&str) -> String) -> Result<String, String> {
    if !playlist.contains("#EXTINF") {
        return Err("UPSTREAM_DOWN: Danh sách phát không có đoạn phim nào".into());
    }
    let mut out = String::with_capacity(playlist.len() * 2);
    for line in playlist.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            match line.find("URI=\"") {
                Some(pos) => {
                    let start = pos + "URI=\"".len();
                    let end = line[start..].find('"').map_or(line.len(), |e| start + e);
                    out.push_str(&line[..start]);
                    out.push_str(&map(&join_url(base, &line[start..end])));
                    out.push_str(&line[end..]);
                }
                None => out.push_str(line),
            }
        } else {
            out.push_str(&map(&join_url(base, line)));
        }
        out.push('\n');
    }
    Ok(out)
}

fn total_seconds(playlist: &str) -> f64 {
    playlist
        .lines()
        .filter_map(|line| line.trim().strip_prefix("#EXTINF:"))
        .filter_map(|rest| rest.split(',').next()?.trim().parse::<f64>().ok())
        .sum()
}

pub fn segment_url(url: &str, referer: &str) -> String {
    format!(
        "/api/mc/seg?u={}&r={}&sig={}",
        url_encode(url),
        url_encode(referer),
        sign(&["seg", url, referer])
    )
}

fn playlist_url(kind: Kind, link: &str) -> String {
    format!(
        "/api/mc/playlist.m3u8?k={}&u={}&sig={}",
        kind.as_str(),
        url_encode(link),
        sign(&["pl", kind.as_str(), link])
    )
}

fn subtitle_url(vtt: &str, seconds: u64, first_pts: u64) -> String {
    let (seconds, first_pts) = (seconds.to_string(), first_pts.to_string());
    format!(
        "/api/mc/subs.m3u8?u={}&d={seconds}&t={first_pts}&sig={}",
        url_encode(vtt),
        sign(&["sub", vtt, &seconds, &first_pts])
    )
}

/// The earliest presentation timestamp (90 kHz) among the first PES packet of each stream in
/// the head of an MPEG-TS segment.
pub fn first_pts(ts: &[u8]) -> Option<u64> {
    let mut seen: Vec<u16> = Vec::new();
    let mut earliest: Option<u64> = None;
    for packet in ts.chunks_exact(TS_PACKET) {
        if packet[0] != 0x47 {
            break;
        }
        let unit_start = packet[1] & 0x40 != 0;
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        let adaptation = (packet[3] >> 4) & 3;
        if !unit_start || adaptation == 0 || adaptation == 2 || seen.contains(&pid) {
            continue;
        }
        let payload = if adaptation == 3 { 5 + usize::from(packet[4]) } else { 4 };
        let Some(pes) = packet.get(payload..) else { continue };
        // A PES header with a PTS; tables (PAT, PMT) start with a pointer field instead.
        if pes.len() < 14 || pes[..3] != [0, 0, 1] || pes[7] & 0x80 == 0 {
            continue;
        }
        seen.push(pid);
        let pts = (u64::from(pes[9] >> 1) & 7) << 30
            | u64::from(pes[10]) << 22
            | u64::from(pes[11] >> 1) << 15
            | u64::from(pes[12]) << 7
            | u64::from(pes[13] >> 1);
        earliest = Some(earliest.map_or(pts, |e| e.min(pts)));
    }
    earliest
}

/// The first timestamp of a relayed segment, read from its head.
fn segment_first_pts(url: &str, referer: &str) -> Result<u64, String> {
    let mut resp = media_get(url, Some(referer))?;
    let mut head = vec![0_u8; PTS_SEARCH_BYTES];
    let mut filled = 0;
    while filled < head.len() {
        match resp.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(format!("UPSTREAM_DOWN: Đoạn phim đầu bị ngắt ({e})")),
        }
    }
    head.truncate(filled);
    first_pts(&head[ts_start(&head)..])
        .ok_or_else(|| "UPSTREAM_DOWN: Không đọc được mốc thời gian của video".into())
}

/// Players place WebVTT cues on the stream's MPEG-TS clock, counting from 0 when a file names
/// no anchor. VSMov's files count from the start of the video, whose first timestamp is about
/// 1.4 s, so every line would show that much early: `X-TIMESTAMP-MAP` pins the file's 0 to the
/// video's first timestamp. A file that already carries an anchor is left as it is.
pub fn anchor_subtitles(vtt: &str, first_pts: u64) -> Result<String, String> {
    let vtt = vtt.strip_prefix('\u{feff}').unwrap_or(vtt);
    if !vtt.starts_with("WEBVTT") {
        return Err("UPSTREAM_DOWN: Phụ đề không đúng định dạng WebVTT".into());
    }
    let (signature, rest) = vtt.split_once('\n').unwrap_or((vtt, ""));
    let anchored = rest
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .any(|line| line.starts_with("X-TIMESTAMP-MAP="));
    if anchored {
        return Ok(vtt.to_string());
    }
    Ok(format!(
        "{}\nX-TIMESTAMP-MAP=MPEGTS:{first_pts},LOCAL:00:00:00.000\n{rest}",
        signature.trim_end_matches('\r')
    ))
}

/// POST `body` to a `streamc.xyz` embed as its own player does, and read the JSON reply.
fn post_embed(embed: &str, origin: &str, body: &Value) -> Result<Value, String> {
    let reply = MEDIA_CLIENT
        .post(embed)
        .header("Content-Type", "application/json")
        .header("Origin", origin)
        .header("Referer", embed)
        .body(body.to_string())
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|e| format!("UPSTREAM_DOWN: Nguồn C không mở được tập này ({e})"))?
        .text()
        .map_err(|e| format!("UPSTREAM_DOWN: Nguồn C trả lời dở dang ({e})"))?;
    serde_json::from_str(&reply).map_err(|e| format!("UPSTREAM_DOWN: Nguồn C trả lời lạ ({e})"))
}

/// The playlist a `streamc.xyz` embed issues to its own player.
fn nguonc_playlist(embed: &str) -> Result<String, String> {
    let origin = origin_of(embed).ok_or("BAD_REQUEST: Link Nguồn C không hợp lệ")?;
    if !host_of(embed).is_some_and(|h| h.ends_with(".streamc.xyz")) || !embed.contains("/embed.php?hash=") {
        return Err("BAD_REQUEST: Link Nguồn C không hợp lệ".into());
    }
    let reply = post_embed(
        embed,
        origin,
        &json!({
            "action": "bootstrap",
            "referrer": format!("{SITE}/"),
            "frame_origins": [SITE],
            "request_grant": true,
            "playlist_format": "hls",
            "pretty_url": true,
            "path_chunks": true,
            "bootstrap_format": "json",
        }),
    )?;
    if let Some(playlist) = reply["preissued"]["playlist"].as_str() {
        return Ok(playlist.to_string());
    }
    if reply["turnstileEnabled"].as_bool() == Some(true) {
        return Err("UNAVAILABLE: Nguồn C đang đòi xác minh người dùng".into());
    }
    // Without a pre-issued grant the player asks for one with its bootstrap token.
    let token = reply["bootstrap"].as_str().ok_or("UPSTREAM_DOWN: Nguồn C không cấp quyền xem")?;
    let granted = post_embed(
        embed,
        origin,
        &json!({
            "action": "issue",
            "bootstrap": token,
            "turnstile_response": Value::Null,
            "playlist_format": "hls",
            "pretty_url": true,
            "path_chunks": true,
        }),
    )?;
    granted["playlist"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "UPSTREAM_DOWN: Nguồn C không cấp danh sách phát".into())
}

/// A `streamvsmov.com` embed: its master playlist and its subtitle files `(code, url)`.
fn vsmov_embed(embed: &str) -> Result<(String, Vec<(String, String)>), String> {
    if !host_of(embed).is_some_and(|h| h.ends_with(".streamvsmov.com")) || !embed.contains("/video/") {
        return Err("BAD_REQUEST: Link VSMov không hợp lệ".into());
    }
    let page = get_text(embed, Some(&format!("{SITE}/")))?;
    let base = extract_between(&page, "const baseUrl = \"", "\"").ok_or("UPSTREAM_DOWN: Trang VSMov thiếu nguồn phát")?;
    let hash = extract_between(&page, "const videoHash = \"", "\"").ok_or("UPSTREAM_DOWN: Trang VSMov thiếu nguồn phát")?;
    let signed_master = extract_between(&page, "signedMasterUrl: \"", "\"").filter(|u| !u.is_empty());
    let use_signed = extract_between(&page, "enableSignedUrl: ", ",").is_some_and(|v| v.trim() == "true");
    let master = match signed_master {
        Some(url) if use_signed => url.replace("\\/", "/"),
        _ => format!("{base}/stream/{hash}/master.m3u8"),
    };
    let subtitles = extract_between(&page, "subtitles: ", "],")
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&format!("{raw}]")).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|sub| {
            let url = join_url(&format!("{base}/"), sub["url"].as_str()?);
            let code = sub["code"].as_str().unwrap_or("").to_string();
            Some((code, url))
        })
        .collect();
    Ok((master, subtitles))
}

fn language_name(code: &str) -> (&'static str, &str) {
    match code {
        "vie" | "vi" => ("Tiếng Việt", "vi"),
        "eng" | "en" => ("English", "en"),
        _ => ("Phụ đề", code),
    }
}

fn build(kind: Kind, link: &str) -> Result<Built, String> {
    match kind {
        Kind::Main => {
            let (base, media) = media_playlist(link, None)?;
            Ok(Built { master: None, media: rewrite(&media, &base, str::to_string)? })
        }
        Kind::NguonC => {
            let playlist = nguonc_playlist(link)?;
            let referer = format!("{}/", origin_of(link).unwrap_or(link));
            let (base, media) = media_playlist(&playlist, Some(&referer))?;
            Ok(Built { master: None, media: rewrite(&media, &base, |u| segment_url(u, &referer))? })
        }
        Kind::Vsmov => {
            let (master, subtitles) = vsmov_embed(link)?;
            let referer = format!("{}/", origin_of(link).unwrap_or(link));
            let (base, media) = media_playlist(&master, Some(&referer))?;
            let first_segment = media
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .map(|line| join_url(&base, line));
            let media = rewrite(&media, &base, |u| segment_url(u, &referer))?;
            let Some(first_segment) = first_segment.filter(|_| !subtitles.is_empty()) else {
                return Ok(Built { master: None, media });
            };
            let first_pts = segment_first_pts(&first_segment, &referer)?;
            let seconds = total_seconds(&media).ceil() as u64;
            let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
            let default_index = subtitles.iter().position(|(code, _)| language_name(code).1 == "vi").unwrap_or(0);
            for (index, (code, vtt)) in subtitles.iter().enumerate() {
                let (name, language) = language_name(code);
                let default = if index == default_index { "YES" } else { "NO" };
                text.push_str(&format!(
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\",LANGUAGE=\"{language}\",DEFAULT={default},AUTOSELECT={default},URI=\"{}\"\n",
                    subtitle_url(vtt, seconds, first_pts)
                ));
            }
            text.push_str("#EXT-X-STREAM-INF:BANDWIDTH=3500000,SUBTITLES=\"subs\"\n");
            text.push_str(&format!("{}&media=1\n", playlist_url(kind, link)));
            Ok(Built { master: Some(text), media })
        }
    }
}

fn built(kind: Kind, link: &str) -> Result<Built, String> {
    let key = format!("{}|{link}", kind.as_str());
    let body = PLAYLIST_CACHE.get_or_try(&key, || {
        let b = build(kind, link)?;
        Ok(json!({ "master": b.master, "media": b.media }).to_string())
    })?;
    let value: Value = serde_json::from_str(&body).map_err(|e| format!("UPSTREAM_DOWN: {e}"))?;
    Ok(Built {
        master: value["master"].as_str().map(str::to_string),
        media: value["media"].as_str().unwrap_or("").to_string(),
    })
}

/// What `/api/stream` answers for a Motchill watch link: the first server that plays.
pub fn resolve_stream(url: &str) -> Result<Value, String> {
    let (slug, tap) = parse_watch_url(url).ok_or("BAD_REQUEST: Link tập Motchill không hợp lệ")?;
    let page = watch_page(slug, tap)?;
    let mut sources: Vec<(Kind, String)> = page["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| Some((Kind::parse(s["kind"].as_str()?)?, s["link"].as_str()?.to_string())))
        .collect();
    // Direct segments cost the engine nothing, Nguồn C is light to relay, VSMov is heavy.
    sources.sort_by_key(|(kind, _)| match kind {
        Kind::Main => 0,
        Kind::NguonC => 1,
        Kind::Vsmov => 2,
    });
    let mut errors = Vec::new();
    for (kind, link) in sources {
        match built(kind, &link) {
            Ok(_) => {
                return Ok(json!({
                    "success": true,
                    "type": "hls",
                    "server": kind.label(),
                    "url": playlist_url(kind, &link),
                    "adFilter": kind == Kind::Main,
                }))
            }
            Err(err) => errors.push(format!("{}: {err}", kind.label())),
        }
    }
    if errors.is_empty() {
        return Err("UNAVAILABLE: Tập này chưa có máy chủ phát trên Motchill".into());
    }
    Err(format!("UNAVAILABLE: Chưa máy chủ nào của Motchill phát được tập này ({})", errors.join("; ")))
}

/// `/api/mc/playlist.m3u8?k=&u=&sig=[&media=1]`.
pub fn playlist(kind: &str, link: &str, sig: &str, media: bool) -> Result<String, String> {
    let kind = Kind::parse(kind).ok_or("BAD_REQUEST: Loại nguồn không hợp lệ")?;
    if !signed(&["pl", kind.as_str(), link], sig) {
        return Err("BAD_REQUEST: Chữ ký danh sách phát không hợp lệ".into());
    }
    let b = built(kind, link)?;
    Ok(match (b.master, media) {
        (Some(master), false) => master,
        (_, _) => b.media,
    })
}

/// `/api/mc/subs.m3u8?u=&d=&t=&sig=`: one subtitle file as a subtitle playlist; the file itself
/// comes from the engine, anchored to the video's first timestamp `t`.
pub fn subtitle_playlist(vtt: &str, seconds: &str, first_pts: &str, sig: &str) -> Result<String, String> {
    if !signed(&["sub", vtt, seconds, first_pts], sig) {
        return Err("BAD_REQUEST: Chữ ký phụ đề không hợp lệ".into());
    }
    let seconds: u64 = seconds.parse().map_err(|_| "BAD_REQUEST: Thời lượng không hợp lệ")?;
    let file = format!(
        "/api/mc/subs.vtt?u={}&t={first_pts}&sig={}",
        url_encode(vtt),
        sign(&["vtt", vtt, first_pts])
    );
    Ok(format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{seconds}\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{seconds},\n{file}\n#EXT-X-ENDLIST\n"
    ))
}

/// `/api/mc/subs.vtt?u=&t=&sig=`: a subtitle file read from its host and anchored to `t`.
pub fn subtitle_file(vtt: &str, first_pts: &str, sig: &str) -> Result<String, String> {
    if !signed(&["vtt", vtt, first_pts], sig) {
        return Err("BAD_REQUEST: Chữ ký phụ đề không hợp lệ".into());
    }
    let first_pts: u64 = first_pts.parse().map_err(|_| "BAD_REQUEST: Mốc thời gian không hợp lệ")?;
    let referer = format!("{}/", origin_of(vtt).unwrap_or(vtt));
    anchor_subtitles(&get_text(vtt, Some(&referer))?, first_pts)
}

/// Where the MPEG-TS stream starts in the head of a segment: 0 when it starts at once or is
/// not TS at all (keys, plain files), else the first sync byte confirmed by the next packets.
pub fn ts_start(head: &[u8]) -> usize {
    if head.first() == Some(&0x47) {
        return 0;
    }
    (0..head.len().min(TS_SEARCH_BYTES))
        .find(|&i| {
            head[i] == 0x47
                && (1..=2).all(|k| head.get(i + k * TS_PACKET).is_some_and(|&b| b == 0x47))
        })
        .unwrap_or(0)
}

/// An opened proxied segment.
pub struct Segment {
    pub content_type: String,
    pub length: Option<u64>,
    pub body: Box<dyn Read + Send>,
}

/// `/api/mc/seg?u=&r=&sig=`: a segment read with its host's Referer, with any disguise in front
/// of its MPEG-TS packets cut off.
pub fn open_segment(url: &str, referer: &str, sig: &str) -> Result<Segment, String> {
    if !signed(&["seg", url, referer], sig) {
        return Err("BAD_REQUEST: Chữ ký đoạn phim không hợp lệ".into());
    }
    let resp = media_get(url, Some(referer))?;
    let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let length = header("Content-Length").and_then(|v| v.trim().parse::<u64>().ok());
    let upstream_type = header("Content-Type").unwrap_or_else(|| "application/octet-stream".into());
    let mut reader = resp;
    let mut head = vec![0_u8; TS_SEARCH_BYTES + 2 * TS_PACKET + 1];
    let mut filled = 0;
    while filled < head.len() {
        match reader.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(format!("UPSTREAM_DOWN: Đoạn phim bị ngắt ({e})")),
        }
    }
    head.truncate(filled);
    let start = ts_start(&head);
    let is_ts = head.get(start) == Some(&0x47);
    head.drain(..start);
    Ok(Segment {
        content_type: if is_ts { "video/mp2t".into() } else { upstream_type },
        length: length.map(|l| l.saturating_sub(start as u64)),
        body: Box::new(Cursor::new(head).chain(reader)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(b) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
        String::from_utf8(out).unwrap()
    }

    const LIST_HTML: &str = r#"
<div class="list-films film-new"><ul>
<li class="item no-margin-left1">
    <span class="label">Tập 3 Vietsub</span>
    <a href="https://motchilln.me/phim/tin-hieu-chet-choc-dau-vet-phan-2" title="Tín Hiệu Chết Chóc (Dấu Vết) &#8211; Phần 2">
        <img class="img-film lazy"
             data-original="/wp-content/uploads/2026/12/tin-hieu-chet-choc-dau-vet-phan-2-43819-thumb.webp" />
    </a>
    <div class="name">
        <h3 class="name-title">
            <a href="https://motchilln.me/phim/tin-hieu-chet-choc-dau-vet-phan-2" title="Tín Hiệu Chết Chóc (Dấu Vết) &#8211; Phần 2 2026">
                Tín Hiệu Chết Chóc (Dấu Vết) &#8211; Phần 2            </a>
        </h3>
		 <span class="original-title-home">
            Signal Season 2        </span>
    </div>
</li>
<li class="item no-margin-left">
    <span class="label"> </span>
    <a href="https://motchilln.me/phim/buoc-toi-hanh-phuc" title="Bước Tới Hạnh Phúc">
        <img class="img-film lazy" data-original="/wp-content/uploads/2026/12/buoc-toi-hanh-phuc-44367-thumb.webp" />
    </a>
    <div class="name"><h3 class="name-title"><a href="https://motchilln.me/phim/buoc-toi-hanh-phuc" title="Bước Tới Hạnh Phúc">Bước Tới Hạnh Phúc</a></h3></div>
</li>
</ul>
<div class="pagination"> <ul> <li><a aria-current="page" class="page-numbers current">1</a></li>
<li><a class="page-numbers" href="https://motchilln.me/phim/page/2">2</a></li>
<li><a class="page-numbers" href="https://motchilln.me/phim/page/141">141</a></li></ul> </div>
"#;

    #[test]
    fn list_cards_carry_title_year_label_and_both_images() {
        let items = parse_list(LIST_HTML);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["slug"], "tin-hieu-chet-choc-dau-vet-phan-2");
        assert_eq!(items[0]["title"], "Tín Hiệu Chết Chóc (Dấu Vết) – Phần 2");
        assert_eq!(items[0]["original_title"], "Signal Season 2");
        assert_eq!(items[0]["year"], 2026);
        assert_eq!(items[0]["label"], "Tập 3 Vietsub");
        assert_eq!(
            items[0]["poster"],
            "https://cdn1.lvn123.site/mc-img/2026/12/tin-hieu-chet-choc-dau-vet-phan-2-43819-thumb.webp"
        );
        assert_eq!(
            items[0]["backdrop"],
            "https://cdn1.lvn123.site/mc-img/2026/12/tin-hieu-chet-choc-dau-vet-phan-2-43819-poster.webp"
        );
        assert_eq!(items[1]["year"], 0);
        assert_eq!(items[1]["label"], "");
        assert_eq!(parse_total_pages(LIST_HTML), 141);
        assert_eq!(parse_total_pages("<ul></ul>"), 1);
    }

    const FILM_HTML: &str = r#"
<ol class="breadcrumb">
  <li><a href="/" title="Xem Phim">Xem Phim</a></li>
  <li><a itemprop="item" href="https://motchilln.me/danh-sach/phim-bo/" title="Phim bộ"><span itemprop="name">Phim bộ</span></a></li>
  <li>Văn Vũ Vương</li>
</ol>
<div class="poster">
  <a class="adspruce-streamlink" href="https://motchilln.me/phim/van-vu-vuong/tap-1-sv-0" title="Văn Vũ Vương">
    <img alt="Văn Vũ Vương" itemprop="image" src="/wp-content/uploads/2026/11/van-vu-vuong-42418-thumb.webp" title="Văn Vũ Vương"/>
  </a>
</div>
<h1><span class="title" itemprop="name">Văn Vũ Vương</span></h1>
<h2><span class="real-name">Sword & Silence                            (2026)</span></h2>
<div class="dinfo"><dl class="col">
  <dt>Trạng thái:</dt><dd class="film-status"><span class="badge badge-info">Tập 9                                    Vietsub + Thuyết Minh</span></dd>
  <dt>Số tập:</dt><dd>28</dd>
  <dt>Thời lượng:</dt><dd>70 phút/tập</dd>
  <dt>Ngôn ngữ:</dt><dd>Vietsub + Thuyết Minh</dd>
  <dt>Tình trạng:</dt><dd> Đang chiếu </dd>
  <dt>Quốc gia:</dt><dd><a href="https://motchilln.me/quoc-gia/han-quoc" title="Hàn Quốc">Hàn Quốc</a>, </dd>
  <dt>Đạo diễn:</dt><dd><a href="https://motchilln.me/dao-dien/goo-sung-joon">Goo Sung-joon</a>, <a href="https://motchilln.me/dao-dien/kim-young-jo">Kim Young-jo</a>, </dd>
  <dt>Thể loại:</dt><dd><a href="https://motchilln.me/the-loai/chinh-kich" title="Chính kịch">Chính kịch</a>, <a href="https://motchilln.me/the-loai/hanh-dong">Hành Động</a>, </dd>
  <dt>Năm sản xuất:</dt><dd>2026</dd>
</dl></div>
<div class="left-content" id="info-film"><h2 class="heading">Tóm Tắt Phim</h2>
<div class="tab"> <div style="text-align: justify;"> <p><p>Sáu thế kỷ chiến tranh &amp; loạn lạc.</p> </p> </div> </div></div>
"#;

    #[test]
    fn film_page_gives_facts_lists_and_the_first_episode_link() {
        let (detail, watch) = parse_film(FILM_HTML, "van-vu-vuong").unwrap();
        assert_eq!(detail["title"], "Văn Vũ Vương");
        assert_eq!(detail["original_title"], "Sword & Silence");
        assert_eq!(detail["year"], 2026);
        assert_eq!(detail["label"], "Tập 9 Vietsub + Thuyết Minh");
        assert_eq!(detail["episode_total"], "28");
        assert_eq!(detail["duration"], "70 phút/tập");
        assert_eq!(detail["state"], "Đang chiếu");
        assert_eq!(detail["countries"], json!([{ "slug": "han-quoc", "name": "Hàn Quốc" }]));
        assert_eq!(detail["categories"][1], json!({ "slug": "hanh-dong", "name": "Hành Động" }));
        assert_eq!(detail["directors"], json!(["Goo Sung-joon", "Kim Young-jo"]));
        assert_eq!(detail["list"], json!({ "slug": "phim-bo", "name": "Phim bộ" }));
        assert_eq!(detail["description"], "Sáu thế kỷ chiến tranh & loạn lạc.");
        assert_eq!(detail["backdrop"], "https://cdn1.lvn123.site/mc-img/2026/11/van-vu-vuong-42418-poster.webp");
        assert_eq!(watch.as_deref(), Some("https://motchilln.me/phim/van-vu-vuong/tap-1-sv-0"));
        assert!(parse_film("<html>404</html>", "x").unwrap_err().starts_with("NOT_FOUND:"));
    }

    const WATCH_HTML: &str = r#"
<div class="control-box clear">
  <div class="server-episode-block"><i class="fa fa-film"></i> #Vietsub: </div>
  <div class="episodes"><div class="list-episode">
    <a class=""  href="https://motchilln.me/phim/van-vu-vuong/tap-1-sv-0"> 1 </a>
    <a class="current"  href="https://motchilln.me/phim/van-vu-vuong/tap-2-sv-0"> 2 </a>
  </div></div>
</div>
<div class="control-box clear">
  <div class="server-episode-block"><i class="fa fa-film"></i> #Thuyết minh: </div>
  <div class="episodes"><div class="list-episode">
    <a class=""  href="https://motchilln.me/phim/van-vu-vuong/tap-1-sv-1"> 1 </a>
  </div></div>
</div>
<a onclick="chooseStreamingServer(this)" data-type="embed"
   data-source="main" data-id="1" data-link="" class="streaming-server" style="display:none;" title="Nguồn chính (HLS)">
<a onclick="chooseStreamingServer(this)" data-type="m3u8"
   data-source="main" data-id="1" data-link="http://a.kvp726.com/20261115/cu0Efpbp/index.m3u8" class="streaming-server">
<a onclick="chooseStreamingServer(this)" data-type="embed"
   data-source="nguonc" data-id="1" data-link="https://embed10.streamc.xyz/embed.php?hash=0234af1dd616c8fd3038295bbcabc88d" class="streaming-server">
"#;

    #[test]
    fn watch_page_gives_episode_lists_and_playable_servers() {
        let (servers, sources) = parse_watch(WATCH_HTML);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "Vietsub");
        assert_eq!(servers[1]["name"], "Thuyết minh");
        assert_eq!(
            servers[0]["episodes"][1],
            json!({ "name": "2", "slug": "tap-2-sv-0", "watch_url": "https://motchilln.me/phim/van-vu-vuong/tap-2-sv-0" })
        );
        // The empty main server is dropped; http links are upgraded.
        assert_eq!(
            sources,
            vec![
                Source { kind: "main".into(), link: "https://a.kvp726.com/20261115/cu0Efpbp/index.m3u8".into() },
                Source {
                    kind: "nguonc".into(),
                    link: "https://embed10.streamc.xyz/embed.php?hash=0234af1dd616c8fd3038295bbcabc88d".into()
                },
            ]
        );
    }

    #[test]
    fn only_site_watch_links_and_known_lists_are_accepted() {
        assert_eq!(
            parse_watch_url("https://motchilln.me/phim/van-vu-vuong/tap-2-sv-0"),
            Some(("van-vu-vuong", "tap-2-sv-0"))
        );
        assert_eq!(parse_watch_url("https://motchilln.me/phim/van-vu-vuong"), None);
        assert_eq!(parse_watch_url("https://evil.example/phim/a/tap-1"), None);
        assert_eq!(parse_watch_url("https://motchilln.me/phim/a/../../x"), None);
        assert!(valid_list_path("phim"));
        assert!(valid_list_path("the-loai/hanh-dong"));
        assert!(!valid_list_path("wp-admin/x"));
        assert!(!valid_list_path("the-loai/../x"));
    }

    #[test]
    fn playlists_get_absolute_or_proxied_links() {
        let media = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:6.0,\nseg1.ts\n#EXTINF:4.5,\n/abs/seg2.ts\n#EXT-X-ENDLIST\n";
        let out = rewrite(media, "https://cdn.example/a/b/index.m3u8", str::to_string).unwrap();
        assert!(out.contains("URI=\"https://cdn.example/a/b/key.bin\""));
        assert!(out.contains("\nhttps://cdn.example/a/b/seg1.ts\n"));
        assert!(out.contains("\nhttps://cdn.example/abs/seg2.ts\n"));
        assert_eq!(total_seconds(media), 10.5);

        let proxied = rewrite(media, "https://cdn.example/a/index.m3u8", |u| segment_url(u, "https://e.example/")).unwrap();
        let line = proxied.lines().find(|l| l.starts_with("/api/mc/seg?")).unwrap();
        let query = line.trim_start_matches("/api/mc/seg?");
        let param = |name: &str| {
            query.split('&').find_map(|kv| kv.strip_prefix(&format!("{name}="))).map(percent_decode)
        };
        let (u, r, sig) = (param("u").unwrap(), param("r").unwrap(), param("sig").unwrap());
        assert_eq!(u, "https://cdn.example/a/seg1.ts");
        assert!(signed(&["seg", &u, &r], &sig));
        assert!(!signed(&["seg", "https://other.example/x", &r], &sig));
        assert!(rewrite("#EXTM3U\n", "https://x/", str::to_string).is_err());
    }

    #[test]
    fn disguised_segments_start_at_their_first_confirmed_ts_packet() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&[0x47, 1, 2]); // a stray sync byte inside the disguise
        data.resize(633, 0);
        for _ in 0..4 {
            let mut packet = vec![0_u8; TS_PACKET];
            packet[0] = 0x47;
            data.extend_from_slice(&packet);
        }
        assert_eq!(ts_start(&data), 633);
        assert_eq!(ts_start(&data[633..]), 0);
        assert_eq!(ts_start(&[1, 2, 3, 4]), 0);
    }

    /// A TS packet starting a PES packet with the given PTS on `pid`.
    fn pes_packet(pid: u16, stream_id: u8, pts: u64) -> Vec<u8> {
        let mut packet = vec![0xff_u8; TS_PACKET];
        packet[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10]);
        let marker = |bits: u64, low: u8| (bits as u8) | low;
        packet[4..18].copy_from_slice(&[
            0, 0, 1, stream_id, 0, 0, 0x80, 0x80, 5,
            marker(((pts >> 30) & 7) << 1, 0x21),
            (pts >> 22) as u8,
            marker(((pts >> 15) & 0x7f) << 1, 1),
            (pts >> 7) as u8,
            marker((pts & 0x7f) << 1, 1),
        ]);
        packet
    }

    #[test]
    fn the_first_timestamp_is_the_earliest_stream_start() {
        // As in a VSMov segment: a table, the video starting at 1.4393 s, the audio at 1.4 s.
        let mut pat = vec![0xff_u8; TS_PACKET];
        pat[..8].copy_from_slice(&[0x47, 0x40, 0x00, 0x10, 0x00, 0x00, 0xb0, 0x0d]);
        let data = [pat, pes_packet(256, 0xe0, 129_540), pes_packet(257, 0xc0, 126_000), pes_packet(256, 0xe0, 100)]
            .concat();
        // The second video PES (PTS 100) is not a stream start and is ignored.
        assert_eq!(first_pts(&data), Some(126_000));
        assert_eq!(first_pts(&data[..TS_PACKET]), None);
        // Values above 2^32 survive: the PTS clock is 33 bits wide.
        assert_eq!(first_pts(&pes_packet(256, 0xe0, (1 << 32) + 5)), Some((1 << 32) + 5));
    }

    #[test]
    fn subtitles_are_anchored_to_the_video_start() {
        let vtt = "\u{feff}WEBVTT\r\n\r\n00:41.708 --> 00:43.251\r\nBỘ PHIM TÁI HIỆN\r\n";
        let anchored = anchor_subtitles(vtt, 126_000).unwrap();
        assert!(anchored.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:126000,LOCAL:00:00:00.000\n"));
        assert!(anchored.ends_with("\r\n00:41.708 --> 00:43.251\r\nBỘ PHIM TÁI HIỆN\r\n"));
        // A file that already names its anchor is kept as it is.
        let own = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000\nA\n";
        assert_eq!(anchor_subtitles(own, 126_000).unwrap(), own);
        assert!(anchor_subtitles("1\n00:00:01,000 --> 00:00:02,000\nSRT\n", 0).is_err());
    }

    #[test]
    fn only_upload_posters_are_relayed() {
        assert!(valid_image_path("2026/11/van-vu-vuong-42418-thumb.webp"));
        assert!(valid_image_path("2024/12/cropped-favicon2-32x32.PNG"));
        assert!(!valid_image_path("2026/11/../../wp-config.php"));
        assert!(!valid_image_path("2026/11/x.php"));
        assert!(!valid_image_path("2026/11/sub/x.webp"));
        assert!(!valid_image_path("26/11/x.webp"));
        assert!(!valid_image_path("2026/11/.hidden.webp"));
    }

    #[test]
    fn numeric_entities_are_decoded() {
        assert_eq!(text("A &#8211; B &#x27;C&#x27; &amp; D &#99999999999;"), "A – B 'C' & D &#99999999999;");
    }
}
