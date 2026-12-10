//! Skip‑intro feature: the engine's two HTTP endpoints behind `/api/skip` and
//! `/api/skip/detect`.
//!
//! `/api/skip` is the fast "database" tier: it asks community skip‑time databases
//! (AniSkip for AnimeVietSub anime, IntroDB + TheIntroDB for KKPhim dramas/movies)
//! and returns the intro/recap/outro segments they know about. `/api/skip/detect`
//! is the heavy fallback: it fingerprints the audio of two adjacent episodes and
//! takes the shared head as the intro.
//!
//! Both endpoints always answer `200` with `{"success":true,…}` and an (possibly
//! empty) `segments` list; a title that no source knows about is never an error.
//! The HTTP contract is frozen and shared with the web and Android players.

use rusty_chromaprint::{match_fingerprints, Configuration, Fingerprinter, Segment as FpSegment};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// A real desktop browser User‑Agent. AniList/AniSkip/IntroDB are public community
/// services that reject obviously scripted clients; presenting as a browser keeps
/// them answering.
const BROWSER_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
     Chrome/124.0.0.0 Safari/537.36";

const SKIP_TTL: Duration = Duration::from_secs(86_400); // 24h, DB tier
const FP_TTL: Duration = Duration::from_secs(604_800); // 7d, fingerprint tier
const MAL_TTL: Duration = Duration::from_secs(604_800); // 7d, slug→MAL id
const CACHE_MAX_ENTRIES: usize = 1024;

/// Fingerprint fetch/decode budget. Audio of ~135 s covers the latest possible
/// intro end (`15 s + 120 s`), and the byte caps protect the VPS from large variants.
const FP_TARGET_SECS: f64 = 135.0;
const FP_MAX_AUDIO_BYTES: usize = 12 * 1024 * 1024; // per episode
const FP_MAX_SEGMENT_BYTES: usize = 6 * 1024 * 1024; // per HLS segment
const FP_MAX_SAMPLES: usize = 180 * 48_000 * 2; // safety cap on decoded i16

/// Intro acceptance: the shared head must begin near the start, run for a plausible
/// intro length, and match strongly (chromaprint `score` is 0‑best … 32‑worst).
const FP_MAX_START_SECS: f64 = 15.0;
const FP_MIN_DURATION_SECS: f64 = 20.0;
const FP_MAX_DURATION_SECS: f64 = 120.0;
const FP_MAX_SCORE: f64 = 10.0;

// ───────────────────────────── HTTP client ──────────────────────────────

static SKIP_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .user_agent(BROWSER_UA)
        .timeout_connect(Duration::from_secs(6))
        .timeout(Duration::from_secs(15))
        .max_idle_connections(16)
        .max_idle_connections_per_host(4)
        .build()
});

/// A `GET` that yields the body text, or `None` for any transport/status error
/// (including the `404`s these databases use for "no data"). Callers treat an
/// absent body as "nothing found", never as a failure.
fn get_text(url: &str) -> Option<String> {
    match SKIP_AGENT.get(url).call() {
        Ok(resp) => resp.into_string().ok(),
        Err(_) => None,
    }
}

/// A `POST` of a JSON body returning the response text (used only for AniList).
fn post_json(url: &str, body: &str) -> Option<String> {
    match SKIP_AGENT
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        .send_string(body)
    {
        Ok(resp) => resp.into_string().ok(),
        Err(_) => None,
    }
}

/// A bounded binary `GET` (never more than `cap` bytes) for audio segments.
fn get_bytes(url: &str, cap: usize) -> Option<Vec<u8>> {
    let resp = SKIP_AGENT.get(url).call().ok()?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(cap as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

// ───────────────────────────── TTL cache ────────────────────────────────

struct TtlCache {
    ttl: Duration,
    map: Mutex<HashMap<String, (Instant, String)>>,
}

impl TtlCache {
    fn new(ttl: Duration) -> Self {
        TtlCache {
            ttl,
            map: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        let mut guard = self.map.lock().unwrap();
        if let Some((stored, body)) = guard.get(key) {
            if stored.elapsed() < self.ttl {
                return Some(body.clone());
            }
            guard.remove(key);
        }
        None
    }

    fn put(&self, key: String, body: String) {
        let mut guard = self.map.lock().unwrap();
        guard.retain(|_, (stored, _)| stored.elapsed() < self.ttl);
        while guard.len() >= CACHE_MAX_ENTRIES {
            let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (stored, _))| *stored)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            guard.remove(&oldest);
        }
        guard.insert(key, (Instant::now(), body));
    }
}

/// DB‑tier results keyed `skip:<source>:<id>:<season>:<ep>`, segments‑array JSON.
static SKIP_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(SKIP_TTL));
/// Fingerprint results keyed `skipfp:<source>:<id>:<season>` (per‑film).
static FP_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(FP_TTL));
/// AVS slug → MAL id (empty string = proven unmappable, so we stop re‑querying).
static MAL_CACHE: LazyLock<TtlCache> = LazyLock::new(|| TtlCache::new(MAL_TTL));

/// One in‑flight fingerprint job per film, so a burst of episode loads does not
/// start the same heavy decode many times over.
static DETECT_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn detect_lock(key: &str) -> Arc<Mutex<()>> {
    let mut guard = DETECT_LOCKS.lock().unwrap();
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

// ───────────────────────────── Segment model ────────────────────────────

/// One skip region on the episode timeline. `kind` is the frozen contract type.
#[derive(Clone, Debug, PartialEq)]
struct Segment {
    kind: &'static str, // "intro" | "recap" | "outro"
    start: f64,
    end: f64,
    source: String,
}

impl Segment {
    fn to_json(&self) -> Value {
        json!({
            "type": self.kind,
            "start": self.start,
            "end": self.end,
            "source": self.source,
        })
    }
}

/// Keep one segment per `kind`, honouring input order (so a higher‑priority source
/// listed first wins over a later one for the same type).
fn dedup_by_type(segs: Vec<Segment>) -> Vec<Segment> {
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut out = Vec::new();
    for seg in segs {
        if seg.end > seg.start && seen.insert(seg.kind) {
            out.push(seg);
        }
    }
    out
}

fn segments_json_array(segs: &[Segment]) -> String {
    Value::Array(segs.iter().map(Segment::to_json).collect()).to_string()
}

/// Wrap a segments‑array JSON string in the frozen envelope.
fn body_from_segments_json(cached: bool, segs_json: &str) -> String {
    format!("{{\"success\":true,\"cached\":{cached},\"segments\":{segs_json}}}")
}

// ───────────────────────────── /api/skip ────────────────────────────────

/// Serve the DB tier. Returns the full response body on success (always `200`
/// shape), or a `BAD_REQUEST:`‑prefixed error only for a malformed request.
pub fn handle_skip(
    source: &str,
    id: &str,
    ep: &str,
    dur: Option<&str>,
    imdb: Option<&str>,
    tmdb: Option<&str>,
    season: Option<&str>,
    fetch_detail: impl FnOnce(&str) -> Result<Value, String>,
) -> Result<String, String> {
    let source = source.trim();
    if source != "avs" && source != "kk" {
        return Err("BAD_REQUEST: query parameter `source` must be `avs` or `kk`".into());
    }
    let id = id.trim();
    if id.is_empty() {
        return Err("BAD_REQUEST: Missing required query parameter: id".into());
    }

    let ep_num = episode_label_to_number(ep).unwrap_or(0);
    let season_num = season
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&s| s >= 1)
        .unwrap_or(1);

    let cache_key = format!("skip:{source}:{id}:{season_num}:{ep_num}");
    if let Some(arr) = SKIP_CACHE.get(&cache_key) {
        return Ok(body_from_segments_json(true, &arr));
    }

    let segs = if source == "avs" {
        fetch_avs_segments(id, ep_num, dur, fetch_detail)
    } else {
        fetch_kk_segments(id, ep_num, season_num, imdb, tmdb)
    };
    let segs = dedup_by_type(segs);

    let arr = segments_json_array(&segs);
    SKIP_CACHE.put(cache_key, arr.clone());
    Ok(body_from_segments_json(false, &arr))
}

/// AVS: AVS detail → MAL id (AniList) → AniSkip skip‑times.
fn fetch_avs_segments(
    slug: &str,
    ep: i64,
    dur: Option<&str>,
    fetch_detail: impl FnOnce(&str) -> Result<Value, String>,
) -> Vec<Segment> {
    if ep < 1 {
        return Vec::new(); // AniSkip is per numbered episode
    }
    let Some(mal) = resolve_mal_id(slug, fetch_detail) else {
        return Vec::new();
    };
    let dur_secs = dur.and_then(|d| d.trim().parse::<f64>().ok()).unwrap_or(0.0);
    let url = format!(
        "https://api.aniskip.com/v2/skip-times/{mal}/{ep}?types[]=op&types[]=ed&types[]=mixed-op\
         &types[]=mixed-ed&types[]=recap&episodeLength={dur_secs}"
    );
    match get_text(&url) {
        Some(body) => parse_aniskip(&body),
        None => Vec::new(),
    }
}

/// KK: IntroDB (by IMDb) merged with TheIntroDB (by TMDB, or IMDb if no TMDB).
fn fetch_kk_segments(
    _slug: &str,
    ep: i64,
    season: i64,
    imdb: Option<&str>,
    tmdb: Option<&str>,
) -> Vec<Segment> {
    let imdb = imdb.map(str::trim).filter(|s| !s.is_empty());
    let tmdb = tmdb.map(str::trim).filter(|s| !s.is_empty());
    let is_movie = ep < 1;

    let mut segs = Vec::new();

    if let Some(imdb) = imdb {
        let url = if is_movie {
            format!("https://api.introdb.app/segments?imdb_id={imdb}&is_movie=true")
        } else {
            format!("https://api.introdb.app/segments?imdb_id={imdb}&season={season}&episode={ep}")
        };
        if let Some(body) = get_text(&url) {
            segs.extend(parse_introdb(&body));
        }
    }

    let theintrodb_url = if let Some(tmdb) = tmdb {
        Some(if is_movie {
            format!("https://api.theintrodb.org/v4/media?tmdb_id={tmdb}")
        } else {
            format!("https://api.theintrodb.org/v4/media?tmdb_id={tmdb}&season={season}&episode={ep}")
        })
    } else {
        imdb.map(|imdb| {
            if is_movie {
                format!("https://api.theintrodb.org/v4/media?imdb_id={imdb}")
            } else {
                format!(
                    "https://api.theintrodb.org/v4/media?imdb_id={imdb}&season={season}&episode={ep}"
                )
            }
        })
    };
    if let Some(url) = theintrodb_url {
        if let Some(body) = get_text(&url) {
            segs.extend(parse_theintrodb(&body));
        }
    }

    segs
}

// ──────────────────────── DB response parsing ───────────────────────────

/// AniSkip `/v2/skip-times` → segments. `op`/`mixed-op`→intro, `ed`/`mixed-ed`→
/// outro, `recap`→recap.
fn parse_aniskip(body: &str) -> Vec<Segment> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    if !v["found"].as_bool().unwrap_or(false) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(results) = v["results"].as_array() {
        for r in results {
            let kind = match r["skipType"].as_str().unwrap_or("") {
                "op" | "mixed-op" => "intro",
                "ed" | "mixed-ed" => "outro",
                "recap" => "recap",
                _ => continue,
            };
            let start = r["interval"]["startTime"].as_f64();
            let end = r["interval"]["endTime"].as_f64();
            if let (Some(start), Some(end)) = (start, end) {
                if end > start {
                    out.push(Segment {
                        kind,
                        start,
                        end,
                        source: "aniskip".into(),
                    });
                }
            }
        }
    }
    out
}

/// IntroDB `/segments` → segments. Each of `intro`/`recap`/`outro` is an object
/// with `start_sec`/`end_sec` (or null).
fn parse_introdb(body: &str) -> Vec<Segment> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, kind) in [("intro", "intro"), ("recap", "recap"), ("outro", "outro")] {
        let node = &v[key];
        if node.is_object() {
            if let (Some(start), Some(end)) = (node["start_sec"].as_f64(), node["end_sec"].as_f64())
            {
                if end > start {
                    out.push(Segment {
                        kind,
                        start,
                        end,
                        source: "introdb".into(),
                    });
                }
            }
        }
    }
    out
}

/// TheIntroDB `/v4/media` → segments. `intro`/`recap`/`credits` are arrays of
/// `{start_ms,end_ms}`; `credits`→outro. Times are milliseconds.
fn parse_theintrodb(body: &str) -> Vec<Segment> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, kind) in [("intro", "intro"), ("recap", "recap"), ("credits", "outro")] {
        if let Some(arr) = v[key].as_array() {
            for seg in arr {
                if let (Some(start), Some(end)) =
                    (seg["start_ms"].as_f64(), seg["end_ms"].as_f64())
                {
                    if end > start {
                        out.push(Segment {
                            kind,
                            start: start / 1000.0,
                            end: end / 1000.0,
                            source: "theintrodb".into(),
                        });
                    }
                }
            }
        }
    }
    out
}

// ─────────────────────── AVS slug → MAL id (AniList) ─────────────────────

/// Map an AVS film to its MyAnimeList id via AniList, with a long‑lived cache
/// (empty string marks a proven miss so we don't re‑query forever).
fn resolve_mal_id(
    slug: &str,
    fetch_detail: impl FnOnce(&str) -> Result<Value, String>,
) -> Option<i64> {
    if let Some(cached) = MAL_CACHE.get(slug) {
        return cached.parse::<i64>().ok();
    }
    let detail = fetch_detail(slug).ok()?;

    let title = detail["title"].as_str().unwrap_or("").trim();
    let sub_title = detail["sub_title"].as_str().unwrap_or("");
    let release = detail["season_release"].as_str().unwrap_or("");
    let (season, year) = parse_avs_season(release);
    let candidates = build_candidates(title, sub_title);
    if candidates.is_empty() {
        MAL_CACHE.put(slug.to_string(), String::new());
        return None;
    }

    // Try the romaji‑ish alt titles first (they match AniList best), then the
    // Vietnamese main title; three queries at most.
    let mut queries: Vec<String> = sub_title
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !title.is_empty() {
        queries.push(title.to_string());
    }

    for q in queries.into_iter().take(3) {
        let q = truncate_chars(&q, 100);
        let Some(v) = anilist_search(&q) else {
            continue;
        };
        if let Some(media) = v["data"]["Page"]["media"].as_array() {
            if let Some(mal) = pick_mal_id(media, &candidates, year, season.as_deref()) {
                MAL_CACHE.put(slug.to_string(), mal.to_string());
                return Some(mal);
            }
        }
    }

    MAL_CACHE.put(slug.to_string(), String::new());
    None
}

fn anilist_search(title: &str) -> Option<Value> {
    const QUERY: &str = "query ($s: String) { Page(perPage: 10) { media(search: $s, type: ANIME) \
        { id idMal title { romaji english native } synonyms season seasonYear episodes format } } }";
    let body = json!({ "query": QUERY, "variables": { "s": title } }).to_string();
    let text = post_json("https://graphql.anilist.co", &body)?;
    serde_json::from_str::<Value>(&text).ok()
}

/// Score each AniList media against the AVS candidate titles and pick the best
/// one that shares an exact (normalized) title. Score = 3·title‑overlap +
/// 2·year‑match + 1·season‑match.
fn pick_mal_id(
    media: &[Value],
    candidates: &HashSet<String>,
    year: Option<i64>,
    season: Option<&str>,
) -> Option<i64> {
    let mut best: Option<(i32, i64)> = None;
    for m in media {
        let mut titles = Vec::new();
        for key in ["romaji", "english", "native"] {
            if let Some(t) = m["title"][key].as_str() {
                titles.push(normalize_title(t));
            }
        }
        if let Some(syn) = m["synonyms"].as_array() {
            for s in syn {
                if let Some(t) = s.as_str() {
                    titles.push(normalize_title(t));
                }
            }
        }
        let overlap = titles
            .iter()
            .any(|t| !t.is_empty() && candidates.contains(t));
        if !overlap {
            continue;
        }
        let mal = match m["idMal"].as_i64() {
            Some(v) if v > 0 => v,
            _ => continue,
        };
        let mut score = 3;
        if let (Some(y), Some(sy)) = (year, m["seasonYear"].as_i64()) {
            if y == sy {
                score += 2;
            }
        }
        if let (Some(se), Some(ms)) = (season, m["season"].as_str()) {
            if se.eq_ignore_ascii_case(ms) {
                score += 1;
            }
        }
        if best.map_or(true, |(bs, _)| score > bs) {
            best = Some((score, mal));
        }
    }
    best.map(|(_, mal)| mal)
}

fn build_candidates(title: &str, sub_title: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let t = normalize_title(title);
    if !t.is_empty() {
        set.insert(t);
    }
    for alt in sub_title.split(',') {
        let a = normalize_title(alt);
        if !a.is_empty() {
            set.insert(a);
        }
    }
    set
}

/// AVS "Mùa Thu - 2026" → (AniList season, year). đông=WINTER, xuân=SPRING,
/// hạ=SUMMER, thu=FALL.
fn parse_avs_season(release: &str) -> (Option<String>, Option<i64>) {
    let normalized = normalize_title(release); // accents stripped, lowercased
    let season = if normalized.contains("thu") {
        Some("FALL")
    } else if normalized.contains("dong") {
        Some("WINTER")
    } else if normalized.contains("xuan") {
        Some("SPRING")
    } else if normalized.contains("ha") {
        Some("SUMMER")
    } else {
        None
    };
    (season.map(str::to_string), find_year(release))
}

fn find_year(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(u8::is_ascii_digit) {
            // Only a standalone 4‑digit run is a year.
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                if let Ok(y) = std::str::from_utf8(&bytes[i..i + 4]).unwrap().parse::<i64>() {
                    if (1900..=2100).contains(&y) {
                        return Some(y);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

// ────────────────────────── text normalization ──────────────────────────

/// Normalize a title for exact matching: lowercase, strip diacritics (Vietnamese
/// + Latin), drop everything but `[a-z0-9]`, collapse whitespace.
fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.to_lowercase().chars() {
        let base = strip_accent(ch);
        if base.is_ascii_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(base);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Fold a (already lowercased) character to its ASCII base letter. Non‑letters and
/// unknown characters are returned unchanged (and treated as separators upstream).
fn strip_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ấ' | 'ầ'
        | 'ẩ' | 'ẫ' | 'ậ' | 'ä' | 'å' => 'a',
        'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' | 'ë' => 'e',
        'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' | 'ï' | 'î' => 'i',
        'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ớ' | 'ờ'
        | 'ở' | 'ỡ' | 'ợ' | 'ö' => 'o',
        'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' | 'ü' | 'û' => 'u',
        'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' | 'ÿ' => 'y',
        'đ' => 'd',
        'ç' => 'c',
        'ñ' => 'n',
        other => other,
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// AVS/KK episode labels ("01", "Tập 12", "1265_END", "12.5", "624-625") → the
/// leading integer. Ranges/non‑numeric fall back to the first integer; pure text
/// yields `None`.
pub fn episode_label_to_number(label: &str) -> Option<i64> {
    let mut digits = String::new();
    for ch in label.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse::<i64>().ok()
}

// ───────────────────────── /api/skip/detect ─────────────────────────────

/// Serve the fingerprint tier. For `kind=hls` (KKPhim) it decodes and compares the
/// two episode audios; AVS (encrypted/scrambled HDX MP4, whose `moov` cannot be
/// reached in a bounded prefix fetch) is deferred and returns an empty result.
pub fn handle_detect(
    source: &str,
    id: &str,
    season: Option<&str>,
    cur: &str,
    adj: &str,
    kind: &str,
) -> Result<String, String> {
    let source = source.trim();
    if source != "avs" && source != "kk" {
        return Err("BAD_REQUEST: query parameter `source` must be `avs` or `kk`".into());
    }
    let id = id.trim();
    if id.is_empty() {
        return Err("BAD_REQUEST: Missing required query parameter: id".into());
    }
    let season_num = season
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&s| s >= 1)
        .unwrap_or(1);

    let cache_key = format!("skipfp:{source}:{id}:{season_num}");
    if let Some(arr) = FP_CACHE.get(&cache_key) {
        return Ok(body_from_segments_json(true, &arr));
    }

    // Single‑flight per film; re‑check the cache after acquiring the lock in case
    // another request computed it while we waited.
    let lock = detect_lock(&cache_key);
    let _guard = lock.lock().unwrap();
    if let Some(arr) = FP_CACHE.get(&cache_key) {
        return Ok(body_from_segments_json(true, &arr));
    }

    let segs = if kind == "hls" {
        detect_hls(cur, adj)
    } else {
        // avs HDX MP4 fingerprinting deferred (see function doc).
        Vec::new()
    };

    let arr = segments_json_array(&segs);
    FP_CACHE.put(cache_key, arr.clone());
    Ok(body_from_segments_json(false, &arr))
}

/// Fingerprint two HLS episodes and return the shared head as an intro.
fn detect_hls(cur: &str, adj: &str) -> Vec<Segment> {
    let (first, second) = std::thread::scope(|s| {
        let cur_job = s.spawn(|| fetch_and_decode_hls(cur));
        let adj_res = fetch_and_decode_hls(adj);
        let cur_res = cur_job.join().ok().flatten();
        (cur_res, adj_res)
    });
    let (Some((s1, r1, c1)), Some((s2, r2, c2))) = (first, second) else {
        return Vec::new();
    };
    detect_intro(&s1, r1, c1, &s2, r2, c2)
}

/// Fetch (bounded) and decode the first ~135 s of an HLS stream to interleaved i16.
fn fetch_and_decode_hls(m3u8_url: &str) -> Option<(Vec<i16>, u32, u32)> {
    let playlist = get_text(m3u8_url)?;
    let (media_url, media_playlist) = resolve_media_playlist(m3u8_url, playlist)?;
    let (init, segments) = parse_hls_segments(&media_url, &media_playlist);

    let mut data = Vec::new();
    if let Some(init_url) = init {
        if let Some(bytes) = get_bytes(&init_url, FP_MAX_SEGMENT_BYTES) {
            data.extend(bytes);
        }
    }
    let mut secs = 0.0_f64;
    for (url, seg_secs) in segments {
        if data.len() >= FP_MAX_AUDIO_BYTES || secs >= FP_TARGET_SECS {
            break;
        }
        if let Some(bytes) = get_bytes(&url, FP_MAX_SEGMENT_BYTES) {
            data.extend(bytes);
        }
        secs += seg_secs;
    }
    if data.is_empty() {
        return None;
    }
    decode_audio(data)
}

/// Resolve a master playlist to a media playlist; a media playlist is returned
/// as‑is. Returns `(media_playlist_url, media_playlist_text)`.
fn parse_stream_inf_bandwidth(attrs: &str) -> Option<u64> {
    let mut in_quotes = false;
    let mut start = 0;
    let bytes = attrs.as_bytes();
    for i in 0..=bytes.len() {
        if i < bytes.len() && bytes[i] == b'"' {
            in_quotes = !in_quotes;
        } else if i == bytes.len() || (bytes[i] == b',' && !in_quotes) {
            let part = attrs[start..i].trim();
            if let Some(val) = part.strip_prefix("BANDWIDTH=") {
                let val = val.trim().trim_matches('"');
                if let Ok(bw) = val.parse::<u64>() {
                    return Some(bw);
                }
            }
            start = i + 1;
        }
    }
    None
}

fn select_lowest_bandwidth_variant(base_url: &str, playlist: &str) -> Option<String> {
    let mut first_variant: Option<String> = None;
    let mut best_bw_variant: Option<(u64, String)> = None;
    let mut pending_stream_inf = false;
    let mut pending_bw: Option<u64> = None;

    for raw_line in playlist.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_stream_inf = true;
            pending_bw = parse_stream_inf_bandwidth(attrs);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let resolved = join_url(base_url, line);
        if first_variant.is_none() {
            first_variant = Some(resolved.clone());
        }
        if pending_stream_inf {
            if let Some(bw) = pending_bw {
                if best_bw_variant
                    .as_ref()
                    .map_or(true, |(best_bw, _)| bw < *best_bw)
                {
                    best_bw_variant = Some((bw, resolved));
                }
            }
            pending_stream_inf = false;
            pending_bw = None;
        }
    }

    best_bw_variant.map(|(_, uri)| uri).or(first_variant)
}

fn resolve_media_playlist(url: &str, playlist: String) -> Option<(String, String)> {
    if !playlist.contains("#EXT-X-STREAM-INF") {
        return Some((url.to_string(), playlist));
    }
    let variant = select_lowest_bandwidth_variant(url, &playlist)?;
    let text = get_text(&variant)?;
    Some((variant, text))
}

/// Parse a media playlist into `(EXT-X-MAP init url, [(segment url, duration)])`.
fn parse_hls_segments(base: &str, playlist: &str) -> (Option<String>, Vec<(String, f64)>) {
    let mut init = None;
    let mut segments = Vec::new();
    let mut pending_dur = 0.0_f64;
    for line in playlist.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = attr_value(rest, "URI") {
                init = Some(join_url(base, &uri));
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_dur = rest
                .split(',')
                .next()
                .and_then(|d| d.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
        } else if !line.starts_with('#') {
            segments.push((join_url(base, line), pending_dur));
            pending_dur = 0.0;
        }
    }
    (init, segments)
}

/// Extract an `KEY="value"` attribute from an HLS tag body.
fn attr_value(s: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = s.find(&needle)? + needle.len();
    let end = s[start..].find('"')? + start;
    Some(s[start..end].to_string())
}

/// Resolve an HLS URI (absolute, root‑relative, or path‑relative) against a base.
fn join_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let scheme_end = base.find("://").map(|p| p + 3).unwrap_or(0);
    if rel.starts_with('/') {
        let host_end = base[scheme_end..]
            .find('/')
            .map(|p| scheme_end + p)
            .unwrap_or(base.len());
        return format!("{}{}", &base[..host_end], rel);
    }
    // Strip the query/fragment and last path component of the base.
    let base_no_query = base.split(['?', '#']).next().unwrap_or(base);
    let dir_end = base_no_query[scheme_end..]
        .rfind('/')
        .map(|p| scheme_end + p + 1)
        .unwrap_or(base_no_query.len());
    format!("{}{}", &base_no_query[..dir_end], rel)
}

// ───────────────────────── audio decode (symphonia) ─────────────────────

/// Decode container bytes to interleaved i16, returning `(samples, rate, channels)`.
/// fMP4/ADTS go straight through symphonia; raw MPEG‑TS is first unwrapped to the
/// AAC ADTS elementary stream (symphonia has no TS demuxer).
fn decode_audio(data: Vec<u8>) -> Option<(Vec<i16>, u32, u32)> {
    if looks_like_mpegts(&data) {
        let adts = extract_adts_from_ts(&data);
        if adts.is_empty() {
            return None;
        }
        return symphonia_decode(adts);
    }
    symphonia_decode(data)
}

fn looks_like_mpegts(data: &[u8]) -> bool {
    data.len() >= 376 && data[0] == 0x47 && data[188] == 0x47
}

fn symphonia_decode(data: Vec<u8>) -> Option<(Vec<i16>, u32, u32)> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());
    let mut reader = symphonia::default::get_probe()
        .probe(
            &Hint::new(),
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;

    let (track_id, params) = {
        let track = reader.default_track(TrackType::Audio)?;
        let params = match &track.codec_params {
            Some(CodecParameters::Audio(p)) => p.clone(),
            _ => return None,
        };
        (track.id, params)
    };

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .ok()?;

    let mut samples: Vec<i16> = Vec::new();
    let mut rate = 0u32;
    let mut channels = 0u32;

    loop {
        let packet = match reader.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(_) => break,
        };
        if packet.track_id != track_id {
            continue;
        }
        let Ok(audio) = decoder.decode(&packet) else {
            continue;
        };
        if rate == 0 {
            let spec = audio.spec();
            rate = spec.rate();
            channels = spec.channels().count() as u32;
        }
        let count = audio.samples_interleaved();
        if count == 0 {
            continue;
        }
        let base = samples.len();
        samples.resize(base + count, 0);
        audio.copy_to_slice_interleaved::<i16, _>(&mut samples[base..]);
        if samples.len() >= FP_MAX_SAMPLES {
            break;
        }
    }

    if samples.is_empty() || rate == 0 || channels == 0 {
        return None;
    }
    Some((samples, rate, channels))
}

/// Pull the AAC ADTS elementary stream out of an MPEG‑TS byte buffer. AAC carried
/// in TS is a sequence of ADTS frames inside the PES payload, so reassembling the
/// audio PID's PES payload yields bytes symphonia's `AdtsReader` can decode.
fn extract_adts_from_ts(data: &[u8]) -> Vec<u8> {
    const PKT: usize = 188;
    let mut pmt_pid: Option<u16> = None;
    let mut audio_pid: Option<u16> = None;
    let mut out = Vec::new();

    let mut i = 0;
    while i + PKT <= data.len() {
        let pkt = &data[i..i + PKT];
        i += PKT;
        if pkt[0] != 0x47 {
            continue;
        }
        let payload_start = (pkt[1] & 0x40) != 0;
        let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
        let adaptation = (pkt[3] & 0x30) >> 4;
        if adaptation == 0 || adaptation == 2 {
            continue; // no payload
        }
        let mut off = 4;
        if adaptation == 3 {
            off += 1 + pkt[4] as usize; // adaptation field length byte + field
        }
        if off >= PKT {
            continue;
        }
        let payload = &pkt[off..];

        if pid == 0 {
            // PAT: first program's PMT PID (skip pointer_field).
            if payload_start {
                parse_pat(payload, &mut pmt_pid);
            }
        } else if Some(pid) == pmt_pid {
            if payload_start {
                parse_pmt(payload, &mut audio_pid);
            }
        } else if Some(pid) == audio_pid {
            append_pes_payload(payload, payload_start, &mut out);
        }
    }
    out
}

fn parse_pat(payload: &[u8], pmt_pid: &mut Option<u16>) {
    if payload.is_empty() {
        return;
    }
    let ptr = payload[0] as usize;
    let sec = &payload[1 + ptr..];
    // section: table_id(1) + flags/len(2) + tsid(2) + flags(1) + sec_no(1) + last(1)
    // then program loop of 4 bytes: program_number(2), reserved+pid(2).
    if sec.len() < 12 {
        return;
    }
    let section_length = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
    let end = (3 + section_length).min(sec.len());
    let mut p = 8;
    while p + 4 <= end.saturating_sub(4) {
        let program_number = ((sec[p] as u16) << 8) | sec[p + 1] as u16;
        let pid = (((sec[p + 2] & 0x1F) as u16) << 8) | sec[p + 3] as u16;
        if program_number != 0 {
            *pmt_pid = Some(pid);
            return;
        }
        p += 4;
    }
}

fn parse_pmt(payload: &[u8], audio_pid: &mut Option<u16>) {
    if payload.is_empty() {
        return;
    }
    let ptr = payload[0] as usize;
    if 1 + ptr >= payload.len() {
        return;
    }
    let sec = &payload[1 + ptr..];
    if sec.len() < 12 {
        return;
    }
    let section_length = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
    let end = (3 + section_length).min(sec.len());
    let program_info_length = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
    let mut p = 12 + program_info_length;
    while p + 5 <= end {
        let stream_type = sec[p];
        let pid = (((sec[p + 1] & 0x1F) as u16) << 8) | sec[p + 2] as u16;
        let es_info_length = (((sec[p + 3] & 0x0F) as usize) << 8) | sec[p + 4] as usize;
        // 0x0F = AAC in ADTS; prefer it for ADTS passthrough.
        if stream_type == 0x0F {
            *audio_pid = Some(pid);
            return;
        }
        p += 5 + es_info_length;
    }
}

fn append_pes_payload(payload: &[u8], payload_start: bool, out: &mut Vec<u8>) {
    if payload_start {
        // PES header: start code(3) + stream_id(1) + length(2) + flags(2) + hdr_len(1)
        if payload.len() < 9 || &payload[0..3] != [0x00, 0x00, 0x01] {
            return;
        }
        let pes_header_len = payload[8] as usize;
        let data_start = 9 + pes_header_len;
        if data_start <= payload.len() {
            out.extend_from_slice(&payload[data_start..]);
        }
    } else {
        out.extend_from_slice(payload);
    }
}

// ───────────────────────── fingerprint matching ─────────────────────────

fn fingerprint(samples: &[i16], rate: u32, channels: u32, cfg: &Configuration) -> Option<Vec<u32>> {
    let mut fp = Fingerprinter::new(cfg);
    fp.start(rate, channels.max(1)).ok()?;
    fp.consume(samples);
    fp.finish();
    let out = fp.fingerprint();
    if out.is_empty() {
        None
    } else {
        Some(out.to_vec())
    }
}

/// Compare two decoded episodes and, if a strong aligned segment starts near the
/// head of both, return it as the shared intro.
fn detect_intro(
    s1: &[i16],
    r1: u32,
    c1: u32,
    s2: &[i16],
    r2: u32,
    c2: u32,
) -> Vec<Segment> {
    let cfg = Configuration::preset_test2();
    let (Some(fp1), Some(fp2)) = (
        fingerprint(s1, r1, c1, &cfg),
        fingerprint(s2, r2, c2, &cfg),
    ) else {
        return Vec::new();
    };
    let matches = match match_fingerprints(&fp1, &fp2, &cfg) {
        Ok(m) => m,
        Err(_) => return Vec::new(),
    };
    best_head_segment(&matches, &cfg)
        .map(|seg| vec![seg])
        .unwrap_or_default()
}

/// From the matched segments, pick the best‑scoring one that looks like a shared
/// intro: starts within the first seconds of both episodes, plausible length.
fn best_head_segment(matches: &[FpSegment], cfg: &Configuration) -> Option<Segment> {
    let mut best: Option<(f64, Segment)> = None;
    for seg in matches {
        let start1 = seg.start1(cfg) as f64;
        let start2 = seg.start2(cfg) as f64;
        let duration = seg.duration(cfg) as f64;
        if start1 > FP_MAX_START_SECS
            || start2 > FP_MAX_START_SECS
            || duration < FP_MIN_DURATION_SECS
            || duration > FP_MAX_DURATION_SECS
            || seg.score > FP_MAX_SCORE
        {
            continue;
        }
        let candidate = Segment {
            kind: "intro",
            start: start1.max(0.0),
            end: seg.end1(cfg) as f64,
            source: "fingerprint".into(),
        };
        if best.as_ref().map_or(true, |(score, _)| seg.score < *score) {
            best = Some((seg.score, candidate));
        }
    }
    best.map(|(_, seg)| seg)
}

// ──────────────────────────────── tests ─────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aniskip_maps_op_ed_recap() {
        let body = r#"{"found":true,"results":[
            {"skipType":"op","interval":{"startTime":84.1,"endTime":97.6},"episodeLength":1440},
            {"skipType":"mixed-ed","interval":{"startTime":1380.0,"endTime":1440.0},"episodeLength":1440},
            {"skipType":"recap","interval":{"startTime":0.0,"endTime":40.0},"episodeLength":1440},
            {"skipType":"ed","interval":{"startTime":10.0,"endTime":5.0},"episodeLength":1440}
        ]}"#;
        let segs = parse_aniskip(body);
        assert_eq!(segs.len(), 3, "the zero/negative interval is dropped");
        assert_eq!(segs[0].kind, "intro");
        assert!((segs[0].start - 84.1).abs() < 1e-9);
        assert!((segs[0].end - 97.6).abs() < 1e-9);
        assert_eq!(segs[0].source, "aniskip");
        assert_eq!(segs[1].kind, "outro"); // mixed-ed → outro
        assert_eq!(segs[2].kind, "recap");
    }

    #[test]
    fn aniskip_not_found_is_empty() {
        assert!(parse_aniskip(r#"{"found":false}"#).is_empty());
        assert!(parse_aniskip("not json").is_empty());
    }

    #[test]
    fn introdb_object_segments() {
        let body = r#"{"intro":{"start_sec":60.0,"end_sec":90.0},
            "recap":null,"outro":{"start_sec":1400.0,"end_sec":1440.0},"no_intro":false}"#;
        let segs = parse_introdb(body);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].kind, "intro");
        assert_eq!(segs[0].source, "introdb");
        assert_eq!(segs[1].kind, "outro");
        assert!((segs[0].start - 60.0).abs() < 1e-9);
    }

    #[test]
    fn theintrodb_ms_arrays_and_credits() {
        let body = r#"{"intro":[{"start_ms":84000,"end_ms":97000}],
            "recap":[],"credits":[{"start_ms":1380000,"end_ms":null},
            {"start_ms":1400000,"end_ms":1440000}]}"#;
        let segs = parse_theintrodb(body);
        assert_eq!(segs.len(), 2, "null-ended credit is dropped");
        assert_eq!(segs[0].kind, "intro");
        assert!((segs[0].start - 84.0).abs() < 1e-9); // ms → sec
        assert!((segs[0].end - 97.0).abs() < 1e-9);
        assert_eq!(segs[1].kind, "outro"); // credits → outro
        assert!((segs[1].start - 1400.0).abs() < 1e-9);
    }

    #[test]
    fn dedup_keeps_first_per_type() {
        let segs = vec![
            Segment { kind: "intro", start: 0.0, end: 30.0, source: "introdb".into() },
            Segment { kind: "intro", start: 1.0, end: 31.0, source: "theintrodb".into() },
            Segment { kind: "outro", start: 100.0, end: 120.0, source: "theintrodb".into() },
        ];
        let out = dedup_by_type(segs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].source, "introdb"); // first intro wins
        assert_eq!(out[1].kind, "outro");
    }

    #[test]
    fn episode_labels_parse_leading_integer() {
        assert_eq!(episode_label_to_number("01"), Some(1));
        assert_eq!(episode_label_to_number("12"), Some(12));
        assert_eq!(episode_label_to_number("1265_END"), Some(1265));
        assert_eq!(episode_label_to_number("12.5"), Some(12));
        assert_eq!(episode_label_to_number("624-625"), Some(624));
        assert_eq!(episode_label_to_number("Tập 7"), Some(7));
        assert_eq!(episode_label_to_number("Preview"), None);
        assert_eq!(episode_label_to_number(""), None);
    }

    #[test]
    fn season_release_parsing() {
        let (s, y) = parse_avs_season("Mùa Thu - 2026");
        assert_eq!(s.as_deref(), Some("FALL"));
        assert_eq!(y, Some(2026));
        let (s, y) = parse_avs_season("Mùa Đông - 2021");
        assert_eq!(s.as_deref(), Some("WINTER"));
        assert_eq!(y, Some(2021));
        assert_eq!(parse_avs_season("Mùa Xuân - 2019").0.as_deref(), Some("SPRING"));
        assert_eq!(parse_avs_season("Mùa Hạ - 2018").0.as_deref(), Some("SUMMER"));
    }

    #[test]
    fn normalize_strips_diacritics_and_symbols() {
        assert_eq!(normalize_title("Black Clover ★ 2nd Season"), "black clover 2nd season");
        assert_eq!(normalize_title("Thanh Gươm Diệt Quỷ"), "thanh guom diet quy");
    }

    #[test]
    fn anilist_scoring_prefers_exact_title_year_season() {
        let candidates = build_candidates("Black Clover 2nd Season", "Black Clover");
        let media = serde_json::json!([
            {"idMal": 111, "title": {"romaji": "Black Clover", "english": null, "native": null},
             "synonyms": [], "season": "FALL", "seasonYear": 2017},
            {"idMal": 999, "title": {"romaji": "Unrelated Show", "english": null, "native": null},
             "synonyms": [], "season": "FALL", "seasonYear": 2026}
        ]);
        let picked = pick_mal_id(media.as_array().unwrap(), &candidates, Some(2017), Some("FALL"));
        assert_eq!(picked, Some(111), "exact title overlap wins despite year mismatch elsewhere");

        // No overlap at all → no pick.
        let none = pick_mal_id(media.as_array().unwrap(), &build_candidates("Totally Different", ""), None, None);
        assert_eq!(none, None);
    }

    #[test]
    fn ts_payload_assembly_skips_pes_header() {
        // start-unit payload: PES header (9 bytes, hdr_len=0) then 3 data bytes.
        let mut start_payload = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00];
        start_payload.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let mut out = Vec::new();
        append_pes_payload(&start_payload, true, &mut out);
        assert_eq!(out, vec![0xAA, 0xBB, 0xCC]);
        append_pes_payload(&[0xDD, 0xEE], false, &mut out);
        assert_eq!(out, vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    }

    /// Deterministic, spectrally varied mono waveform so chromaprint produces a
    /// meaningful fingerprint (silence/constant tones degenerate).
    fn synth(seed: u64, n: usize) -> Vec<i16> {
        let mut state = seed.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(1);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            // LCG noise
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let noise = ((state >> 33) as i32 - (1 << 30)) as f64 / (1 << 30) as f64;
            // sweeping tones
            let t = i as f64 / 11025.0;
            let sweep = (2.0 * std::f64::consts::PI * (200.0 + 50.0 * (seed as f64 % 5.0)) * t
                + 3.0 * t * t)
                .sin();
            let tone = (2.0 * std::f64::consts::PI * 440.0 * t).sin();
            let v = 0.5 * sweep + 0.3 * tone + 0.2 * noise;
            out.push((v * 12000.0) as i16);
        }
        out
    }

    #[test]
    fn fingerprint_detects_shared_head_intro() {
        let rate = 11025u32;
        let head_len = (40.0 * rate as f64) as usize; // 40 s shared intro
        let tail_len = (25.0 * rate as f64) as usize; // divergent bodies

        let head = synth(1, head_len);
        let mut ep1 = head.clone();
        ep1.extend(synth(7, tail_len));
        let mut ep2 = head.clone();
        ep2.extend(synth(99, tail_len));

        let segs = detect_intro(&ep1, rate, 1, &ep2, rate, 1);
        assert_eq!(segs.len(), 1, "a shared head should be detected");
        let intro = &segs[0];
        assert_eq!(intro.kind, "intro");
        assert_eq!(intro.source, "fingerprint");
        assert!(intro.start <= 3.0, "intro starts near 0, got {}", intro.start);
        assert!(
            intro.end - intro.start >= FP_MIN_DURATION_SECS,
            "intro long enough, got {}",
            intro.end - intro.start
        );
    }

    #[test]
    fn master_playlist_selects_lowest_bandwidth_variant() {
        let base = "https://cdn.example.com/hls/film-01/master.m3u8";
        let master = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:CODECS=\"avc1.640028,mp4a.40.2\",AVERAGE-BANDWIDTH=400000,BANDWIDTH=4500000,RESOLUTION=1920x1080
1080p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2100000,RESOLUTION=1280x720
/hls/film-01/720p/index.m3u8
#EXT-X-STREAM-INF:RESOLUTION=640x360,BANDWIDTH=680000
360p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=854x480
480p/index.m3u8
";
        assert_eq!(
            select_lowest_bandwidth_variant(base, master).as_deref(),
            Some("https://cdn.example.com/hls/film-01/360p/index.m3u8")
        );

        let no_bw_master = "\
#EXTM3U
#EXT-X-STREAM-INF:RESOLUTION=1920x1080
first/index.m3u8
#EXT-X-STREAM-INF:RESOLUTION=640x360
second/index.m3u8
";
        assert_eq!(
            select_lowest_bandwidth_variant(base, no_bw_master).as_deref(),
            Some("https://cdn.example.com/hls/film-01/first/index.m3u8")
        );
    }
}
