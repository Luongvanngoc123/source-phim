//! The episode's second upstream server, "HDX", hosted by Abyss.
//!
//! Its page hands the browser an encrypted description of the video files instead of a
//! playlist: one MP4 per resolution, cut into parts, with the first 64 KiB of the first part
//! scrambled. This module turns an episode link into those file URLs and the keys that open
//! them, so the browser can read the video straight from the storage host.

use crate::{parent_host, scraper, url_encode, watch_page_on, DEFAULT_UA};
use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use md5::{Digest, Md5};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// The bytes at the start of the first part that are scrambled.
pub const ENCRYPTED_HEAD: u64 = 65536;

/// Host that serves the same embed page as `abyssplayer.com`, which several Vietnamese
/// networks refuse to connect to.
const EMBED_HOST: &str = "player.abyssplayer.com";

#[derive(Debug, PartialEq)]
pub struct ServerButton {
    pub id: String,
    pub play: String,
    pub href: String,
    pub name: String,
}

/// Lowercase hexadecimal MD5 of `input`, the form every Abyss key is written in.
pub fn md5_hex(input: &str) -> String {
    let digest = Md5::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The key the player signs its chunk tokens with for a path-addressed file.
///
/// It hashes the size's decimal digits as raw byte values, not their text, which is how the
/// player's own hash coerces the number before signing.
pub fn size_token_key(size: u64) -> String {
    let digits: Vec<u8> = size.to_string().bytes().map(|b| b - b'0').collect();
    let digest = Md5::digest(&digits);
    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The signed token the storage host wants for one part of a path-addressed file.
///
/// It is the part's path encrypted with AES-CTR under the size key, then written as base64
/// twice with the padding dropped, exactly as the backup server's own player does.
pub fn sora_token(path: &str, part: u64, size: u64) -> String {
    let key = size_token_key(size);
    let mut data = format!("{path}/{part}").into_bytes();
    let mut cipher = Aes256Ctr::new(key.as_bytes().into(), key.as_bytes()[..16].into());
    cipher.apply_keystream(&mut data);
    let inner = B64_STD.encode(&data);
    let inner = inner.trim_end_matches('=');
    B64_STD.encode(inner).trim_end_matches('=').to_string()
}

/// An HTTP client for reading parts, so one request reuses its connection to the host.
static SORA_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .user_agent(DEFAULT_UA)
        .timeout_connect(Duration::from_secs(6))
        // A cold part arrives steadily after a ~3 s first byte; ten silent seconds is a stall,
        // which the part fetch answers by resuming from the byte it reached.
        .timeout_read(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(15))
        .max_idle_connections(128)
        .max_idle_connections_per_host(32)
        .build()
});

pub fn shared_sora_agent() -> &'static ureq::Agent {
    &SORA_AGENT
}

const MAX_CONCURRENT_PREFETCHES: usize = 8;
/// How many times one part is resumed after its connection stalls or drops.
const MAX_PART_RESUMES: u32 = 4;

struct PartProgress {
    buf: Vec<u8>,
    completed: Option<Arc<Vec<u8>>>,
    done: bool,
    error: Option<String>,
}

impl PartProgress {
    fn as_slice(&self) -> &[u8] {
        self.completed
            .as_deref()
            .map(Vec::as_slice)
            .unwrap_or(&self.buf)
    }
}

/// In-flight progressive download buffer for one HDX `/sora/` part.
pub struct StreamingPart {
    progress: Mutex<PartProgress>,
    condvar: Condvar,
}

impl StreamingPart {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            progress: Mutex::new(PartProgress {
                buf: Vec::with_capacity(capacity),
                completed: None,
                done: false,
                error: None,
            }),
            condvar: Condvar::new(),
        }
    }

    pub fn push_bytes(&self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let mut progress = self.progress.lock().unwrap();
        progress.buf.extend_from_slice(chunk);
        self.condvar.notify_all();
    }

    fn finish_ok(&self) -> Arc<Vec<u8>> {
        let mut progress = self.progress.lock().unwrap();
        let bytes = Arc::new(std::mem::take(&mut progress.buf));
        progress.completed = Some(Arc::clone(&bytes));
        progress.done = true;
        self.condvar.notify_all();
        bytes
    }

    fn finish_ok_arc(&self, bytes: Arc<Vec<u8>>) {
        let mut progress = self.progress.lock().unwrap();
        progress.buf.clear();
        progress.completed = Some(bytes);
        progress.done = true;
        self.condvar.notify_all();
    }

    fn finish_err(&self, err: String) {
        let mut progress = self.progress.lock().unwrap();
        progress.error = Some(err);
        progress.done = true;
        self.condvar.notify_all();
    }

    fn wait_complete(&self) -> Result<Arc<Vec<u8>>, String> {
        let mut progress = self.progress.lock().unwrap();
        while !progress.done {
            progress = self.condvar.wait(progress).unwrap();
        }
        if let Some(err) = &progress.error {
            return Err(err.clone());
        }
        Ok(progress
            .completed
            .as_ref()
            .cloned()
            .unwrap_or_else(|| Arc::new(progress.buf.clone())))
    }
}

/// Handle to either a fully cached part or an actively streaming in-flight part.
pub enum PartHandle {
    Ready(Arc<Vec<u8>>),
    Streaming(Arc<StreamingPart>),
}

impl PartHandle {
    pub fn wait_first_byte(&self) -> Result<(), String> {
        match self {
            Self::Ready(_) => Ok(()),
            Self::Streaming(sp) => {
                let mut progress = sp.progress.lock().unwrap();
                while progress.as_slice().is_empty() && !progress.done && progress.error.is_none() {
                    progress = sp.condvar.wait(progress).unwrap();
                }
                if progress.as_slice().is_empty() {
                    if let Some(err) = &progress.error {
                        return Err(err.clone());
                    }
                }
                Ok(())
            }
        }
    }

    pub fn write_slice<W: Write>(
        &self,
        from: usize,
        end_excl: usize,
        out: &mut W,
    ) -> Result<(), String> {
        if from >= end_excl {
            return Ok(());
        }
        match self {
            Self::Ready(bytes) => {
                if from >= bytes.len() {
                    return Ok(());
                }
                let end = end_excl.min(bytes.len());
                for chunk in bytes[from..end].chunks(65_536) {
                    out.write_all(chunk).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            Self::Streaming(sp) => {
                let mut cursor = from;
                let mut scratch = [0_u8; 65_536];
                while cursor < end_excl {
                    let take_len = {
                        let mut progress = sp.progress.lock().unwrap();
                        while progress.as_slice().len() <= cursor
                            && !progress.done
                            && progress.error.is_none()
                        {
                            progress = sp.condvar.wait(progress).unwrap();
                        }
                        let slice = progress.as_slice();
                        if slice.len() <= cursor {
                            if let Some(err) = &progress.error {
                                return Err(err.clone());
                            }
                            break;
                        }
                        let avail = slice.len().min(end_excl) - cursor;
                        let n = avail.min(scratch.len());
                        scratch[..n].copy_from_slice(&slice[cursor..cursor + n]);
                        n
                    };
                    out.write_all(&scratch[..take_len])
                        .map_err(|e| e.to_string())?;
                    cursor += take_len;
                }
                Ok(())
            }
        }
    }
}

struct CacheEntry {
    bytes: Arc<Vec<u8>>,
    last_used: Instant,
    inserted_at: Instant,
}

struct CacheState {
    entries: HashMap<String, CacheEntry>,
    in_flight: HashMap<String, Arc<StreamingPart>>,
    total_bytes: usize,
}

/// Bounded, expiring cache for HDX parts with single-flight progressive streaming.
pub struct HdxPartCache {
    state: Mutex<CacheState>,
    max_bytes: usize,
    ttl: Duration,
    active_prefetches: AtomicUsize,
}

impl HdxPartCache {
    pub fn new(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            state: Mutex::new(CacheState {
                entries: HashMap::new(),
                in_flight: HashMap::new(),
                total_bytes: 0,
            }),
            max_bytes,
            ttl,
            active_prefetches: AtomicUsize::new(0),
        }
    }

    fn remove_expired(&self, state: &mut CacheState, now: Instant) {
        let ttl = self.ttl;
        let mut expired = Vec::new();
        for (key, entry) in &state.entries {
            if now.duration_since(entry.inserted_at) >= ttl {
                expired.push(key.clone());
            }
        }
        for key in expired {
            if let Some(entry) = state.entries.remove(&key) {
                state.total_bytes = state.total_bytes.saturating_sub(entry.bytes.len());
            }
        }
    }

    fn cache_insert(&self, state: &mut CacheState, key: String, bytes: Arc<Vec<u8>>, now: Instant) {
        let incoming_len = bytes.len();
        if incoming_len > self.max_bytes {
            return;
        }
        self.remove_expired(state, now);
        if let Some(previous) = state.entries.remove(&key) {
            state.total_bytes = state.total_bytes.saturating_sub(previous.bytes.len());
        }
        while state.total_bytes + incoming_len > self.max_bytes {
            let Some(oldest_key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(oldest) = state.entries.remove(&oldest_key) {
                state.total_bytes = state.total_bytes.saturating_sub(oldest.bytes.len());
            }
        }
        state.total_bytes += incoming_len;
        state.entries.insert(
            key,
            CacheEntry {
                bytes,
                last_used: now,
                inserted_at: now,
            },
        );
    }

    fn remove_in_flight_slot(&self, key: &str, slot: &Arc<StreamingPart>) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state
            .in_flight
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            state.in_flight.remove(key);
        }
    }

    fn try_acquire_prefetch_slot(&self) -> bool {
        loop {
            let active = self.active_prefetches.load(Ordering::Acquire);
            if active >= MAX_CONCURRENT_PREFETCHES {
                return false;
            }
            if self
                .active_prefetches
                .compare_exchange(active, active + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn start_streaming_internal<F>(
        self: &Arc<Self>,
        key: &str,
        is_prefetch: bool,
        producer: F,
    ) -> Option<PartHandle>
    where
        F: FnOnce(&StreamingPart) -> Result<(), String> + Send + 'static,
    {
        let now = Instant::now();
        let slot = {
            let mut state = self.state.lock().unwrap();
            self.remove_expired(&mut state, now);
            if let Some(entry) = state.entries.get_mut(key) {
                if !is_prefetch {
                    entry.last_used = now;
                }
                return Some(PartHandle::Ready(Arc::clone(&entry.bytes)));
            }
            if let Some(slot) = state.in_flight.get(key) {
                return Some(PartHandle::Streaming(Arc::clone(slot)));
            }
            if is_prefetch && !self.try_acquire_prefetch_slot() {
                return None;
            }
            let slot = Arc::new(StreamingPart::with_capacity(SORA_CHUNK as usize));
            state.in_flight.insert(key.to_string(), Arc::clone(&slot));
            slot
        };

        let guard = DetachedStreamingGuard {
            cache: Arc::clone(self),
            key: key.to_string(),
            slot: Arc::clone(&slot),
            is_prefetch,
            completed: false,
        };
        let _ = thread::Builder::new().spawn(move || {
            let mut guard = guard;
            match producer(&guard.slot) {
                Ok(()) => {
                    let bytes = guard.slot.finish_ok();
                    let mut state = guard.cache.state.lock().unwrap();
                    if state
                        .in_flight
                        .get(&guard.key)
                        .is_some_and(|current| Arc::ptr_eq(current, &guard.slot))
                    {
                        state.in_flight.remove(&guard.key);
                    }
                    guard
                        .cache
                        .cache_insert(&mut state, guard.key.clone(), bytes, Instant::now());
                    guard.completed = true;
                }
                Err(err) => {
                    guard.slot.finish_err(err);
                    guard.cache.remove_in_flight_slot(&guard.key, &guard.slot);
                    guard.completed = true;
                }
            }
        });

        Some(PartHandle::Streaming(slot))
    }

    pub fn start_with<F>(self: &Arc<Self>, key: &str, producer: F) -> PartHandle
    where
        F: FnOnce(&StreamingPart) -> Result<(), String> + Send + 'static,
    {
        self.start_streaming_internal(key, false, producer)
            .expect("non-prefetch start always yields a handle")
    }

    pub fn get_or_start(
        self: &Arc<Self>,
        origin: &str,
        path: &str,
        size: u64,
        part: u64,
    ) -> PartHandle {
        let key = format!("{origin}|{path}|{size}|{part}");
        let origin_owned = origin.to_string();
        let path_owned = path.to_string();
        self.start_with(&key, move |sp| {
            stream_sora_part_into(
                shared_sora_agent(),
                &origin_owned,
                &path_owned,
                size,
                part,
                sp,
            )
        })
    }

    pub fn get_or_fetch_with<F>(&self, key: &str, fetcher: F) -> Result<Arc<Vec<u8>>, String>
    where
        F: FnOnce() -> Result<Vec<u8>, String>,
    {
        let now = Instant::now();
        let (slot, leader) = {
            let mut state = self.state.lock().unwrap();
            self.remove_expired(&mut state, now);
            if let Some(entry) = state.entries.get_mut(key) {
                entry.last_used = now;
                return Ok(Arc::clone(&entry.bytes));
            }
            if let Some(slot) = state.in_flight.get(key) {
                (Arc::clone(slot), false)
            } else {
                let slot = Arc::new(StreamingPart::with_capacity(0));
                state.in_flight.insert(key.to_string(), Arc::clone(&slot));
                (slot, true)
            }
        };

        if !leader {
            return slot.wait_complete();
        }

        let mut cleanup = BorrowedStreamingGuard {
            cache: self,
            key: key.to_string(),
            slot: Arc::clone(&slot),
            completed: false,
        };
        match fetcher().map(Arc::new) {
            Ok(bytes) => {
                slot.finish_ok_arc(Arc::clone(&bytes));
                let mut state = self.state.lock().unwrap();
                if state
                    .in_flight
                    .get(key)
                    .is_some_and(|current| Arc::ptr_eq(current, &slot))
                {
                    state.in_flight.remove(key);
                }
                self.cache_insert(&mut state, key.to_string(), Arc::clone(&bytes), Instant::now());
                cleanup.completed = true;
                Ok(bytes)
            }
            Err(err) => {
                slot.finish_err(err.clone());
                self.remove_in_flight_slot(key, &slot);
                cleanup.completed = true;
                Err(err)
            }
        }
    }

    pub fn get_or_fetch(
        &self,
        origin: &str,
        path: &str,
        size: u64,
        part: u64,
    ) -> Result<Arc<Vec<u8>>, String> {
        let key = format!("{origin}|{path}|{size}|{part}");
        self.get_or_fetch_with(&key, || {
            fetch_sora_part(shared_sora_agent(), origin, path, size, part)
        })
    }

    pub fn prefetch(self: &Arc<Self>, origin: String, path: String, size: u64, part: u64) {
        let key = format!("{origin}|{path}|{size}|{part}");
        let _ = self.start_streaming_internal(&key, true, move |sp| {
            stream_sora_part_into(shared_sora_agent(), &origin, &path, size, part, sp)
        });
    }

    pub fn stats(&self) -> (usize, usize) {
        let mut state = self.state.lock().unwrap();
        self.remove_expired(&mut state, Instant::now());
        (state.entries.len(), state.total_bytes)
    }
}

fn abort_streaming_slot(cache: &HdxPartCache, key: &str, slot: &Arc<StreamingPart>) {
    {
        let mut progress = match slot.progress.lock() {
            Ok(progress) => progress,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !progress.done && progress.error.is_none() {
            progress.error = Some("UPSTREAM_DOWN: Yêu cầu phần phim HDX bị gián đoạn".to_string());
            progress.done = true;
            slot.condvar.notify_all();
        }
    }
    cache.remove_in_flight_slot(key, slot);
}

struct DetachedStreamingGuard {
    cache: Arc<HdxPartCache>,
    key: String,
    slot: Arc<StreamingPart>,
    is_prefetch: bool,
    completed: bool,
}

impl Drop for DetachedStreamingGuard {
    fn drop(&mut self) {
        if self.is_prefetch {
            self.cache.active_prefetches.fetch_sub(1, Ordering::AcqRel);
        }
        if !self.completed {
            abort_streaming_slot(&self.cache, &self.key, &self.slot);
        }
    }
}

struct BorrowedStreamingGuard<'a> {
    cache: &'a HdxPartCache,
    key: String,
    slot: Arc<StreamingPart>,
    completed: bool,
}

impl Drop for BorrowedStreamingGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            abort_streaming_slot(self.cache, &self.key, &self.slot);
        }
    }
}

fn stream_sora_part<F>(
    agent: &ureq::Agent,
    origin: &str,
    path: &str,
    size: u64,
    part: u64,
    mut on_chunk: F,
) -> Result<(), String>
where
    F: FnMut(&[u8]),
{
    let url = format!("{origin}/sora/{size}/{}", sora_token(path, part, size));
    let resp = match agent
        .get(&url)
        .set("Referer", "https://abyssplayer.com/")
        .call()
    {
        Ok(resp) => resp,
        Err(error)
            if matches!(
                error,
                ureq::Error::Transport(_) | ureq::Error::Status(500..=599, _)
            ) =>
        {
            thread::sleep(Duration::from_millis(100));
            agent
                .get(&url)
                .set("Referer", "https://abyssplayer.com/")
                .call()
                .map_err(|e| format!("UPSTREAM_DOWN: Không tải được phần phim HDX: {e}"))?
        }
        Err(error) => {
            return Err(format!(
                "UPSTREAM_DOWN: Không tải được phần phim HDX: {error}"
            ))
        }
    };

    let expected_len = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<usize>().ok());
    let mut reader = resp.into_reader();
    let mut chunk_buf = [0_u8; 32 * 1024];
    let mut filled: usize = 0;
    let mut resumes = 0_u32;
    // Bytes held when the last resume started; a resume that adds none ends the part.
    let mut filled_at_resume: Option<usize> = None;

    loop {
        let read_res = reader.read(&mut chunk_buf);
        let mid_drop_reason = match read_res {
            Ok(0) => {
                if let Some(exp) = expected_len {
                    if filled < exp {
                        Some(format!("kết thúc sớm ở byte {filled}/{exp}"))
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            Ok(n) => {
                filled += n;
                on_chunk(&chunk_buf[..n]);
                continue;
            }
            Err(err) => Some(err.to_string()),
        };

        let Some(reason) = mid_drop_reason else {
            continue;
        };
        let progressed = filled_at_resume.is_none_or(|at| filled > at);
        if filled == 0 || resumes >= MAX_PART_RESUMES || !progressed {
            return Err(format!("UPSTREAM_DOWN: Đọc phần phim HDX lỗi: {reason}"));
        }
        // Ask again for the rest, as many times as the budget allows while bytes keep coming.
        let range_header = format!("bytes={filled}-");
        filled_at_resume = Some(filled);
        let mut last_error = reason;
        loop {
            resumes += 1;
            thread::sleep(Duration::from_millis(100));
            match agent
                .get(&url)
                .set("Referer", "https://abyssplayer.com/")
                .set("Range", &range_header)
                .call()
            {
                Ok(range_resp) if range_resp.status() == 206 => {
                    reader = range_resp.into_reader();
                    break;
                }
                Ok(range_resp) => {
                    return Err(format!(
                        "UPSTREAM_DOWN: Đọc phần phim HDX lỗi ({last_error}); thử lại từ byte {filled} trả mã {}",
                        range_resp.status()
                    ));
                }
                Err(range_err) if resumes < MAX_PART_RESUMES => last_error = range_err.to_string(),
                Err(range_err) => {
                    return Err(format!(
                        "UPSTREAM_DOWN: Đọc phần phim HDX lỗi ({last_error}); thử lại từ byte {filled} lỗi: {range_err}"
                    ));
                }
            }
        }
    }

    Ok(())
}

fn stream_sora_part_into(
    agent: &ureq::Agent,
    origin: &str,
    path: &str,
    size: u64,
    part: u64,
    target: &StreamingPart,
) -> Result<(), String> {
    stream_sora_part(agent, origin, path, size, part, |chunk| {
        target.push_bytes(chunk);
    })
}

/// Read one part of a path-addressed file from the storage host.
///
/// The host serves `/sora/` only to requests that carry no browser `Origin` header, so the
/// engine fetches it: a plain HTTP client sends none. The whole part comes back at once.
pub fn fetch_sora_part(
    agent: &ureq::Agent,
    origin: &str,
    path: &str,
    size: u64,
    part: u64,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::with_capacity(SORA_CHUNK as usize);
    stream_sora_part(agent, origin, path, size, part, |chunk| {
        body.extend_from_slice(chunk);
    })?;
    Ok(body)
}

/// Decrypt what the embed page hands its player: AES-256-CTR with the key written as
/// hexadecimal text and its first half used again as the counter block.
pub fn decrypt_with_hex_key(key_hex: &str, data: &mut [u8]) -> Result<(), String> {
    let key = key_hex.as_bytes();
    let counter = key.get(..16).ok_or("Khóa HDX quá ngắn")?;
    if key.len() != 32 {
        return Err("Khóa HDX không đủ 32 ký tự".into());
    }
    let mut cipher = Aes256Ctr::new(key.into(), counter.into());
    cipher.apply_keystream(data);
    Ok(())
}

/// The largest whole-file source the engine reads on the browser's behalf.
const WHOLE_FILE_MAX_SIZE: u64 = 8_000_000_000;
/// How many whole-file sources' scrambled-or-not answers are remembered, and for how long.
const SCRAMBLE_CACHE_CAP: usize = 256;
const SCRAMBLE_CACHE_TTL: Duration = Duration::from_secs(600);

static SCRAMBLED_FILES: LazyLock<Mutex<HashMap<String, (Instant, bool)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether `url` names a whole-file source of `size` bytes, cut into `part_size` parts, on the
/// Abyss storage host and nothing else, so reading it for the browser is never an open proxy.
///
/// The file name carries the size between dots, as every whole-file source's does.
pub fn whole_file_source_ok(url: &str, size: u64, part_size: u64) -> bool {
    if !(1..=WHOLE_FILE_MAX_SIZE).contains(&size) || !(1..=size).contains(&part_size) {
        return false;
    }
    let Some((host, path)) = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let Some(label) = host.strip_suffix(".sssrr.org") else {
        return false;
    };
    if label.is_empty() || !label.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    if path.contains("..")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        return false;
    }
    path.rsplit('/')
        .next()
        .is_some_and(|name| name.contains(&format!(".{size}.")))
}

/// The stretch of a whole-file request one upstream read answers.
#[derive(Debug, PartialEq)]
pub struct WholeFileSpan {
    /// The part holding the first requested byte.
    pub part: u64,
    /// First and last bytes served, inclusive, counted in the whole file.
    pub start: u64,
    pub end: u64,
    /// The same bytes counted within the part.
    pub upstream_start: u64,
    pub upstream_end: u64,
}

/// Plan the answer to a request for `start..=end`: the part holding `start`, up to the end of
/// that part, exactly as the service worker's `planRequest` does. `start` lies within `size`.
pub fn plan_whole_file_span(start: u64, end: u64, size: u64, part_size: u64) -> WholeFileSpan {
    let part = start / part_size;
    let part_start = part * part_size;
    let part_end = size.min(part_start + part_size) - 1;
    let last = end.min(part_end);
    WholeFileSpan {
        part,
        start,
        end: last,
        upstream_start: start - part_start,
        upstream_end: last - part_start,
    }
}

/// The URL of one part: the first is the file itself, the rest carry their number.
pub fn whole_file_part_url(url: &str, part: u64) -> String {
    if part == 0 {
        url.to_string()
    } else {
        format!("{url}{part}")
    }
}

/// The key that opens a whole-file source's head: the MD5 of its file name, as in
/// `shape_sources`.
pub fn whole_file_key(url: &str) -> String {
    md5_hex(url.rsplit('/').next().unwrap_or_default())
}

/// Undo the scrambling of `data`, which starts `offset` bytes into the file.
///
/// The head is one AES-256-CTR stream from the file's first byte, so each byte is undone with
/// the keystream at its own position and `data` may start anywhere, even across the head's
/// end. Bytes past the head are left alone.
pub fn unscramble_head_at(key_hex: &str, offset: u64, data: &mut [u8]) -> Result<(), String> {
    if offset >= ENCRYPTED_HEAD {
        return Ok(());
    }
    let key = key_hex.as_bytes();
    if key.len() != 32 {
        return Err("Khóa HDX không đủ 32 ký tự".into());
    }
    let limit = data.len().min((ENCRYPTED_HEAD - offset) as usize);
    let mut cipher = Aes256Ctr::new(key.into(), key[..16].into());
    cipher.seek(offset);
    cipher.apply_keystream(&mut data[..limit]);
    Ok(())
}

/// Bytes 4 to 8 of an MP4 name its type; a file that already reads as one is not scrambled.
fn looks_like_mp4(head: &[u8]) -> bool {
    head.get(4..8) == Some(b"ftyp".as_slice())
}

/// Ask the storage host for bytes `from..=to` of one part of a whole-file source.
///
/// The host serves these files only with the Abyss player's Referer, which a browser inside
/// the Discord Activity cannot send, so the engine asks. Anything but a 206 is an error; a
/// network failure or server error is retried once, as the player does.
pub fn open_whole_file_range(url: &str, from: u64, to: u64) -> Result<ureq::Response, String> {
    let range = format!("bytes={from}-{to}");
    let request = || {
        SORA_AGENT
            .get(url)
            .set("Range", &range)
            .set("Referer", "https://abyssplayer.com/")
            .call()
    };
    let response = match request() {
        Err(ureq::Error::Transport(_) | ureq::Error::Status(500..=599, _)) => {
            thread::sleep(Duration::from_millis(100));
            request()
        }
        other => other,
    };
    match response {
        Ok(response) if response.status() == 206 => Ok(response),
        Ok(response) => Err(format!(
            "UPSTREAM_DOWN: Máy chủ HDX trả mã {} thay vì 206",
            response.status()
        )),
        Err(error) => Err(format!("UPSTREAM_DOWN: Không tải được tệp phim HDX: {error}")),
    }
}

/// Whether a whole-file source's head is scrambled; some files are stored plain.
///
/// Decided once per file from its first eight bytes and remembered for ten minutes.
pub fn whole_file_scrambled(url: &str) -> Result<bool, String> {
    let now = Instant::now();
    {
        let files = SCRAMBLED_FILES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&(checked_at, scrambled)) = files.get(url) {
            if now.duration_since(checked_at) < SCRAMBLE_CACHE_TTL {
                return Ok(scrambled);
            }
        }
    }
    let mut head = Vec::with_capacity(8);
    open_whole_file_range(url, 0, 7)?
        .into_reader()
        .take(8)
        .read_to_end(&mut head)
        .map_err(|e| format!("UPSTREAM_DOWN: Đọc tệp phim HDX lỗi: {e}"))?;
    let scrambled = !looks_like_mp4(&head);
    let mut files = SCRAMBLED_FILES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    files.retain(|_, (checked_at, _)| now.duration_since(*checked_at) < SCRAMBLE_CACHE_TTL);
    while files.len() >= SCRAMBLE_CACHE_CAP && !files.contains_key(url) {
        let Some(oldest) = files
            .iter()
            .min_by_key(|(_, (checked_at, _))| *checked_at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        files.remove(&oldest);
    }
    files.insert(url.to_string(), (now, scrambled));
    Ok(scrambled)
}

/// Read the `<a class="btn3dsv" …>` buttons of the site's server picker.
pub fn parse_server_buttons(html: &str) -> Vec<ServerButton> {
    let mut buttons = Vec::new();
    for chunk in html.split("<a ").skip(1) {
        let Some(tag_end) = chunk.find('>') else {
            continue;
        };
        let tag = &chunk[..tag_end];
        let rest = &chunk[tag_end + 1..];
        let name = rest
            .split('<')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        let (Some(id), Some(play), Some(href)) = (
            scraper::extract_attr(tag, "data-id"),
            scraper::extract_attr(tag, "data-play"),
            scraper::extract_attr(tag, "data-href"),
        ) else {
            continue;
        };
        buttons.push(ServerButton {
            id: id.to_string(),
            play: play.to_string(),
            href: href.to_string(),
            name,
        });
    }
    buttons
}

/// Read the `const datas = "…"` payload of an embed page.
///
/// Its base64 holds bytes, not text: the page's own player reads them one byte per character,
/// so each byte becomes the character of the same value before the JSON is parsed.
pub fn decode_embed_payload(html: &str) -> Result<Value, String> {
    let encoded = scraper::extract_between(html, "const datas = \"", "\"")
        .ok_or("NO_SOURCE: Trang phát HDX không có dữ liệu phim")?;
    let padded = match encoded.len() % 4 {
        0 => encoded.to_string(),
        remainder => format!("{encoded}{}", "=".repeat(4 - remainder)),
    };
    let bytes = B64_STD
        .decode(padded.as_bytes())
        .map_err(|e| format!("Dữ liệu HDX không phải base64: {e}"))?;
    let text: String = bytes.iter().map(|byte| *byte as char).collect();
    serde_json::from_str(&text).map_err(|e| format!("Dữ liệu HDX không phải JSON: {e}"))
}

/// The bytes of a JSON string that carries one byte per character.
fn latin1_bytes(value: &str) -> Result<Vec<u8>, String> {
    value
        .chars()
        .map(|c| u8::try_from(c as u32).map_err(|_| "Chuỗi HDX chứa ký tự ngoài một byte".into()))
        .collect()
}

/// A number that may be written as a number or as a string.
fn scalar_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Decrypt the embed payload's `media` field into the file description it hides.
pub fn decode_media(payload: &Value) -> Result<Value, String> {
    let (Some(user_id), Some(slug), Some(md5_id)) = (
        scalar_text(payload.get("user_id")),
        payload.get("slug").and_then(Value::as_str),
        scalar_text(payload.get("md5_id")),
    ) else {
        return Err("NO_SOURCE: Trang phát HDX thiếu thông tin phim".into());
    };
    let media = payload
        .get("media")
        .and_then(Value::as_str)
        .ok_or("NO_SOURCE: Trang phát HDX thiếu danh sách file")?;
    let mut bytes = latin1_bytes(media)?;
    decrypt_with_hex_key(&md5_hex(&format!("{user_id}:{slug}:{md5_id}")), &mut bytes)?;
    let text = String::from_utf8(bytes).map_err(|_| "Giải mã HDX hỏng (không phải UTF-8)")?;
    serde_json::from_str(&text).map_err(|e| format!("Danh sách file HDX không phải JSON: {e}"))
}

/// The leading digits of a label such as `1080p`; files are offered from best to worst.
fn height_of(label: &str) -> u64 {
    let digits: String = label.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

/// The parts a path-addressed file is cut into, in bytes; the player uses this size too.
const SORA_CHUNK: u64 = 2_097_152;

/// Turn the decrypted file description into this engine's own source list.
///
/// The backup server stores a film in one of two ways. The older way names a whole file by
/// URL whose first bytes are scrambled. The newer way gives only a storage host and ids, and
/// the file is read part by part from a `/sora/` path whose token this engine signs for the
/// browser (the browser has no MD5 to sign it itself). Both end up as one source per quality.
pub fn shape_sources(media: &Value, md5_id: &str) -> Vec<Value> {
    let mut sources: Vec<(u64, Value)> = Vec::new();
    let mp4 = media.get("mp4");
    let entries = mp4
        .and_then(|mp4| mp4.get("sources"))
        .and_then(Value::as_array);
    let domains = mp4
        .and_then(|mp4| mp4.get("domains"))
        .and_then(Value::as_array);
    for entry in entries.into_iter().flatten() {
        if entry.get("status").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(size) = entry.get("size").and_then(Value::as_u64).filter(|s| *s > 0) else {
            continue;
        };
        let label = entry
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let height = height_of(&label);
        let codec = entry.get("codec").and_then(Value::as_str).unwrap_or("h264");
        if let (Some(base), Some(path)) = (
            entry.get("url").and_then(Value::as_str),
            entry.get("path").and_then(Value::as_str),
        ) {
            if !base.starts_with("https://") {
                continue;
            }
            let url = format!(
                "{}/{}",
                base.trim_end_matches('/'),
                path.trim_start_matches('/')
            );
            let Some(file_name) = url.rsplit('/').next().filter(|name| !name.is_empty()) else {
                continue;
            };
            // A part size of zero means the file is whole.
            let part_size = match entry.get("partSize").and_then(Value::as_u64) {
                Some(value) if value > 0 && value < size => value,
                _ => size,
            };
            sources.push((
                height,
                json!({
                    "label": label, "height": height, "codec": codec, "size": size,
                    "part_size": part_size,
                    "url": url, "key": md5_hex(file_name), "encrypted_head": ENCRYPTED_HEAD,
                }),
            ));
        } else if let (Some(sub), Some(res_id), Some(domains)) = (
            entry.get("sub").and_then(Value::as_str),
            entry.get("res_id").and_then(Value::as_u64),
            domains.filter(|list| !list.is_empty()),
        ) {
            let host = domains
                .iter()
                .filter_map(Value::as_str)
                .find(|domain| domain.contains(sub))
                .or_else(|| domains[size as usize % domains.len()].as_str());
            let Some(host) = host else {
                continue;
            };
            // The storage host only serves /sora/ to its own player's origin, which a browser
            // on this site cannot present. So the file is read back through the engine, which
            // signs each part's token and asks the host without a browser's Origin header.
            let origin = format!("https://{host}");
            let path = format!("/mp4/{md5_id}/{res_id}/{size}/{SORA_CHUNK}");
            let proxy = format!(
                "/api/hdx?o={}&pa={}&s={size}&p={SORA_CHUNK}",
                url_encode(&origin),
                url_encode(&path),
            );
            sources.push((
                height,
                json!({
                    "label": label, "height": height, "codec": codec, "size": size,
                    "proxy": proxy,
                }),
            ));
        }
    }
    sources.sort_by(|left, right| right.0.cmp(&left.0));
    sources.into_iter().map(|(_, source)| source).collect()
}

fn ajax_player(form: &str) -> Result<Map<String, Value>, String> {
    let url = format!("https://{}/ajax/player", parent_host());
    let body = scraper::fetch_avs_html(&url, Some(form))?;
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|e| format!("UPSTREAM_DOWN: Trả lời /ajax/player không phải JSON: {e}"))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("UPSTREAM_DOWN: Trả lời /ajax/player không phải đối tượng JSON".into()),
    }
}

/// The hosts that serve one embed link, best first.
fn embed_candidates(link: &str) -> Result<Vec<String>, String> {
    let rest = link
        .strip_prefix("https://")
        .ok_or("NO_SOURCE: Liên kết HDX không dùng https")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.split('@').next_back().unwrap_or(host);
    if host != "abyssplayer.com" && !host.ends_with(".abyssplayer.com") {
        return Err("NO_SOURCE: Liên kết HDX trỏ tới một dịch vụ lạ".into());
    }
    let slug = path.split(['?', '#']).next().unwrap_or(path);
    let mut candidates = vec![format!("https://{EMBED_HOST}/{slug}")];
    if host != EMBED_HOST {
        candidates.push(format!("https://{host}/{slug}"));
    }
    Ok(candidates)
}

static EMBED_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .user_agent(DEFAULT_UA)
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(10))
        .max_idle_connections(32)
        .max_idle_connections_per_host(16)
        .build()
});

fn fetch_embed_page(link: &str) -> Result<String, String> {
    let referer = format!("https://{}/", parent_host());
    let mut last = String::from("NO_SOURCE: Không mở được trang phát HDX");
    for candidate in embed_candidates(link)? {
        match EMBED_AGENT.get(&candidate).set("Referer", &referer).call() {
            Ok(response) => {
                return response
                    .into_string()
                    .map_err(|e| format!("UPSTREAM_DOWN: Không đọc được trang phát HDX: {e}"))
            }
            Err(ureq::Error::Status(404, _)) => {
                last = "NO_SOURCE: Trang phát HDX không còn".into();
            }
            Err(error) => {
                last = format!("UPSTREAM_DOWN: Không mở được trang phát HDX: {error}");
            }
        }
    }
    Err(last)
}

fn fetch_embed_buttons(episode_id: &str) -> Result<Vec<ServerButton>, String> {
    let servers = ajax_player(&format!("episodeId={}&backup=1", url_encode(episode_id)))?;
    let server_html = servers
        .get("html")
        .and_then(Value::as_str)
        .ok_or_else(|| "NO_SOURCE: Tập phim không có máy chủ phát nào".to_string())?;
    let embeds: Vec<ServerButton> = parse_server_buttons(server_html)
        .into_iter()
        .filter(|button| button.play == "embed" && !button.href.is_empty())
        .collect();
    if embeds.is_empty() {
        return Err("NO_SOURCE: Tập phim không có máy chủ dự phòng".into());
    }
    Ok(embeds)
}

/// Every video file HDX offers for one episode link, ready for the browser.
pub fn hdx_sources(input: &str) -> Result<Value, String> {
    let page = watch_page_on(parent_host(), input)?;
    let embeds = match &page.episode_id {
        Some(id) => match fetch_embed_buttons(id) {
            Ok(embeds) => embeds,
            Err(ajax_err) => {
                let html = scraper::fetch_avs_html(&page.url, None)?;
                if !html.contains(&format!("/phim/{}/", page.slug)) {
                    return Err(format!("NOT_FOUND: Phim '{}' không tồn tại", page.slug));
                }
                if !html.contains(&format!("data-id=\"{id}\"")) {
                    return Err(format!(
                        "NOT_FOUND: Tập phim ID '{id}' không tồn tại trong phim '{}'",
                        page.slug
                    ));
                }
                return Err(ajax_err);
            }
        },
        None => {
            let html = scraper::fetch_avs_html(&page.url, None)?;
            if !html.contains(&format!("/phim/{}/", page.slug)) {
                return Err(format!("NOT_FOUND: Phim '{}' không tồn tại", page.slug));
            }
            let episode_id = scraper::extract_between(&html, "\"episode_id\":\"", "\"")
                .ok_or("NO_SOURCE: Trang phim không cho biết tập nào đang phát")?;
            fetch_embed_buttons(episode_id)?
        }
    };
    let mut last = String::from("NO_SOURCE: Máy chủ dự phòng không trả về nguồn phát");
    for button in embeds {
        let form = format!(
            "link={}&play=embed&id={}&backuplinks=1",
            url_encode(&button.href),
            url_encode(&button.id)
        );
        let answer = match ajax_player(&form) {
            Ok(value) => value,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let Some(link) = answer.get("link").and_then(Value::as_str) else {
            continue;
        };
        let html = match fetch_embed_page(link) {
            Ok(value) => value,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let payload = match decode_embed_payload(&html) {
            Ok(value) => value,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let media = match decode_media(&payload) {
            Ok(value) => value,
            Err(error) => {
                last = error;
                continue;
            }
        };
        // The path-addressed form signs its tokens with a key derived from the film id.
        let md5_id = scalar_text(payload.get("md5_id")).unwrap_or_default();
        let sources = shape_sources(&media, &md5_id);
        if sources.is_empty() {
            continue;
        }
        return Ok(json!({
            "success": true,
            "type": "mp4",
            "server": button.name,
            "sources": sources,
        }));
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUTTONS: &str = r##"<h3>Chọn Server:</h3> <a class="btn3dsv active" href="#" data-id="0" data-play="api" data-href="bsaqMmxT">DU</a><a class="btn3dsv" href="#" data-id="3" data-play="embed" data-href="IdXN1dHR4">HDX(ADS)</a>"##;

    #[test]
    fn the_embed_button_is_read_with_its_token() {
        let buttons = parse_server_buttons(BUTTONS);
        assert_eq!(buttons.len(), 2);
        assert_eq!(
            buttons[1],
            ServerButton {
                id: "3".into(),
                play: "embed".into(),
                href: "IdXN1dHR4".into(),
                name: "HDX(ADS)".into(),
            }
        );
    }

    #[test]
    fn known_keys_match_the_players_own() {
        assert_eq!(
            md5_hex("1058:nJ2aZEsPe:31853281"),
            "ce5cf60ed77848f5ad4e7d3fe3817a86"
        );
        assert_eq!(
            md5_hex("ad14fc01f0c8fc4439df1fad8afae.131941583.3"),
            "eae413ce2b802e76c2bc2aeb599626aa"
        );
    }

    #[test]
    fn a_recorded_payload_decrypts_to_its_file_list() {
        let mut bytes = [
            0x1d, 0x81, 0xed, 0xc4, 0xeb, 0x97, 0x3f, 0x34, 0x4d, 0x4d, 0x12, 0x0b, 0x8e, 0xa6,
            0xb3, 0x30, 0x0c, 0x4b, 0x2a, 0x1f, 0x89, 0x27, 0x70, 0x03,
        ];
        decrypt_with_hex_key("ce5cf60ed77848f5ad4e7d3fe3817a86", &mut bytes).unwrap();
        assert_eq!(&bytes, br#"{"mp4":{"sources":[{"lab"#);
    }

    #[test]
    fn the_payload_is_read_one_byte_per_character() {
        // How the page writes a byte above 127 and a control byte: the first raw, the second
        // as a JSON escape.
        let raw = b"{\"media\":\"\xff\\u0001\",\"slug\":\"s\",\"user_id\":1,\"md5_id\":\"2\"}";
        let html = format!(
            "const datas = \"{}\";",
            B64_STD.encode(raw).replace('=', "")
        );
        let payload = decode_embed_payload(&html).unwrap();
        assert_eq!(payload["slug"], "s");
        assert_eq!(
            latin1_bytes(payload["media"].as_str().unwrap()).unwrap(),
            vec![0xff, 0x01]
        );
        assert!(latin1_bytes("Ā").is_err());
    }

    #[test]
    fn the_token_matches_the_one_the_storage_host_accepts() {
        // Captured from the real player and verified to return 200 from the storage host.
        assert_eq!(
            size_token_key(253594379),
            "b4b056630031d54e7abb3c9606292557"
        );
        assert_eq!(
            sora_token("/mp4/27621160/2/253594379/2097152", 40, 253594379),
            "MTE5QzhLcnUzQXVqYWtwcm5KVk53c3h6SmRuc3RET3orVzY3MFpvRU9hKzBxUjFB"
        );
    }

    #[test]
    fn a_path_addressed_source_becomes_a_proxied_source() {
        // The newer form carries only sub/res_id/size; it is read back through the engine.
        let media = json!({"mp4": {"sources": [
            {"label": "360p", "res_id": 2, "size": 253594379, "codec": "h264", "status": true, "sub": "gi7owxbf32"}
        ], "domains": ["other.sssrr.org", "gi7owxbf32.sssrr.org"]}});
        let sources = shape_sources(&media, "27621160");
        assert_eq!(sources.len(), 1);
        let proxy = sources[0]["proxy"].as_str().unwrap();
        assert!(proxy.starts_with("/api/hdx?o=https%3A%2F%2Fgi7owxbf32.sssrr.org"));
        assert!(proxy.contains("pa=%2Fmp4%2F27621160%2F2%2F253594379%2F2097152"));
        assert!(proxy.contains("s=253594379"));
        assert!(proxy.contains("p=2097152"));
        assert!(sources[0].get("url").is_none());
    }

    #[test]
    fn files_are_offered_best_first_with_the_key_that_opens_them() {
        let media = json!({"mp4": {"sources": [
            {"label": "480p", "size": 131941583, "status": true, "partSize": 0, "codec": "h264",
             "path": "d/9/9/ad14fc01f0c8fc4439df1fad8afae.131941583.3", "url": "https://a.example/"},
            {"label": "1080p", "size": 647632531, "status": true, "partSize": 324009984, "codec": "h264",
             "path": "f/0/0/file.647632531.5", "url": "https://b.example"},
            {"label": "720p", "size": 10, "status": false, "partSize": 0, "codec": "h264",
             "path": "c/720.ts", "url": "https://c.example"}
        ]}});
        let sources = shape_sources(&media, "x");
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0]["label"], "1080p");
        assert_eq!(sources[0]["height"], 1080);
        assert_eq!(sources[0]["part_size"], 324009984u64);
        assert_eq!(
            sources[0]["url"],
            "https://b.example/f/0/0/file.647632531.5"
        );
        assert_eq!(
            sources[1]["url"],
            "https://a.example/d/9/9/ad14fc01f0c8fc4439df1fad8afae.131941583.3"
        );
        // A whole file is one part as long as itself.
        assert_eq!(sources[1]["part_size"], 131941583u64);
        assert_eq!(sources[1]["key"], "eae413ce2b802e76c2bc2aeb599626aa");
    }

    #[test]
    fn the_embed_page_is_asked_of_the_host_that_answers_vietnamese_networks() {
        assert_eq!(
            embed_candidates("https://abyssplayer.com/nJ2aZEsPe").unwrap(),
            vec![
                "https://player.abyssplayer.com/nJ2aZEsPe".to_string(),
                "https://abyssplayer.com/nJ2aZEsPe".to_string(),
            ]
        );
        assert_eq!(
            embed_candidates("https://player.abyssplayer.com/x?a=1").unwrap(),
            vec!["https://player.abyssplayer.com/x".to_string()]
        );
        assert!(embed_candidates("https://evil.example/abyssplayer.com/x").is_err());
        assert!(embed_candidates("http://abyssplayer.com/x").is_err());
    }

    #[test]
    fn part_cache_evicts_lru_entries_within_byte_cap() {
        let cache = HdxPartCache::new(6, Duration::from_secs(600));
        let payload = |value| vec![value; 3];
        cache
            .get_or_fetch_with("a", || Ok(payload(1)))
            .expect("cache a");
        thread::sleep(Duration::from_millis(1));
        cache
            .get_or_fetch_with("b", || Ok(payload(2)))
            .expect("cache b");
        thread::sleep(Duration::from_millis(1));
        let _ = cache.get_or_fetch_with("a", || panic!("a should be cached"));
        thread::sleep(Duration::from_millis(1));
        cache
            .get_or_fetch_with("c", || Ok(payload(3)))
            .expect("cache c");
        assert_eq!(cache.stats(), (2, 6));
        assert_eq!(
            &*cache
                .get_or_fetch_with("a", || panic!("a should remain"))
                .unwrap(),
            &[1, 1, 1]
        );
        assert_eq!(
            &*cache
                .get_or_fetch_with("c", || panic!("c should remain"))
                .unwrap(),
            &[3, 3, 3]
        );
        assert_eq!(
            cache
                .get_or_fetch_with("b", || Ok(payload(4)))
                .unwrap()
                .as_slice(),
            &[4, 4, 4]
        );
    }

    #[test]
    fn part_cache_single_flight_fetches_once() {
        let cache = Arc::new(HdxPartCache::new(1024, Duration::from_secs(600)));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            let fetches = Arc::clone(&fetches);
            workers.push(thread::spawn(move || {
                barrier.wait();
                cache
                    .get_or_fetch_with("same", || {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(40));
                        Ok(vec![7, 8, 9])
                    })
                    .unwrap()
            }));
        }
        for worker in workers {
            assert_eq!(&*worker.join().unwrap(), &[7, 8, 9]);
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn streaming_part_delivers_early_bytes_and_propagates_pre_first_byte_errors() {
        use std::sync::mpsc;

        struct ChannelWriter(mpsc::Sender<Vec<u8>>);
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .send(buf.to_vec())
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"))?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let cache = Arc::new(HdxPartCache::new(1024, Duration::from_secs(600)));
        let (allow_tail_tx, allow_tail_rx) = mpsc::channel::<()>();
        let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<u8>>();

        let handle = cache.start_with("progressive", move |sp| {
            sp.push_bytes(&[10, 20, 30, 40]);
            // Sleep / wait until the reader confirms it already received the early bytes.
            allow_tail_rx.recv().unwrap();
            thread::sleep(Duration::from_millis(15));
            sp.push_bytes(&[50, 60, 70, 80]);
            Ok(())
        });

        let reader = thread::spawn(move || {
            handle.wait_first_byte()?;
            let mut out = ChannelWriter(chunk_tx);
            handle.write_slice(0, 8, &mut out)
        });

        // Early bytes arrive while the producer is still blocked before sending the tail.
        let early = chunk_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should receive head bytes before producer finishes");
        assert_eq!(early, vec![10, 20, 30, 40]);
        assert!(
            chunk_rx.try_recv().is_err(),
            "tail must not be present yet while producer is still waiting"
        );

        allow_tail_tx.send(()).unwrap();
        let tail = chunk_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should receive tail bytes once producer resumes");
        assert_eq!(tail, vec![50, 60, 70, 80]);
        reader.join().unwrap().expect("write_slice succeeds");

        // Completed part is now served directly from `entries` as `PartHandle::Ready`.
        let cached = cache.start_with("progressive", |_| panic!("must hit cache"));
        assert!(matches!(cached, PartHandle::Ready(_)));
        let mut full = Vec::new();
        cached.write_slice(1, 7, &mut full).unwrap();
        assert_eq!(full, vec![20, 30, 40, 50, 60, 70]);

        // Pre-first-byte error wakes waiters cleanly and does not poison the cache key.
        let failing = cache.start_with("broken", |_| {
            thread::sleep(Duration::from_millis(10));
            Err("UPSTREAM_DOWN: simulated cold timeout".into())
        });
        let err = failing.wait_first_byte().unwrap_err();
        assert_eq!(err, "UPSTREAM_DOWN: simulated cold timeout");
        let mut sink = Vec::new();
        assert_eq!(
            failing.write_slice(0, 4, &mut sink).unwrap_err(),
            "UPSTREAM_DOWN: simulated cold timeout"
        );
        assert!(sink.is_empty());

        // Wait briefly for the detached thread to remove `broken` from `in_flight`, then retry.
        for _ in 0..20 {
            if cache.stats().0 == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(5));
        let recovered = cache.start_with("broken", |sp| {
            sp.push_bytes(&[99, 100]);
            Ok(())
        });
        recovered.wait_first_byte().unwrap();
        let mut recovered_bytes = Vec::new();
        recovered.write_slice(0, 2, &mut recovered_bytes).unwrap();
        assert_eq!(recovered_bytes, vec![99, 100]);
    }

    #[test]
    fn stream_sora_part_keeps_resuming_mid_body_drops_with_http_range() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let read_headers = |stream: &mut std::net::TcpStream| -> String {
                let mut buf = Vec::new();
                let mut byte = [0_u8; 1];
                while stream.read(&mut byte).unwrap_or(0) == 1 {
                    buf.push(byte[0]);
                    if buf.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&buf).into_owned()
            };

            // First connection drops after 4 of 8 bytes.
            let (mut first, _) = listener.accept().unwrap();
            let req1 = read_headers(&mut first);
            assert!(!req1.to_ascii_lowercase().contains("range:"));
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nABCD")
                .unwrap();
            first.flush().unwrap();
            drop(first);

            // Second connection must ask for `Range: bytes=4-`; it drops again after 2 bytes.
            let (mut second, _) = listener.accept().unwrap();
            let req2 = read_headers(&mut second);
            assert!(
                req2.to_ascii_lowercase().contains("range: bytes=4-"),
                "expected Range: bytes=4-, got:\n{req2}"
            );
            second
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\nConnection: close\r\n\r\nEF",
                )
                .unwrap();
            second.flush().unwrap();
            drop(second);

            // Third connection resumes from byte 6 and finishes the part.
            let (mut third, _) = listener.accept().unwrap();
            let req3 = read_headers(&mut third);
            assert!(
                req3.to_ascii_lowercase().contains("range: bytes=6-"),
                "expected Range: bytes=6-, got:\n{req3}"
            );
            third
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 6-7/8\r\nContent-Length: 2\r\nConnection: close\r\n\r\nGH",
                )
                .unwrap();
            third.flush().unwrap();
        });

        let origin = format!("http://{addr}");
        let cache = Arc::new(HdxPartCache::new(1024, Duration::from_secs(600)));
        let handle = cache.get_or_start(&origin, "/mp4/test/1/8/2097152", 8, 0);
        handle.wait_first_byte().unwrap();
        let mut received = Vec::new();
        handle.write_slice(0, 8, &mut received).unwrap();
        assert_eq!(received, b"ABCDEFGH");
        server.join().unwrap();
    }

    const WHOLE_FILE: &str =
        "https://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5";

    #[test]
    fn only_storage_host_whole_files_are_read_for_the_browser() {
        let size = 647_632_531;
        assert!(whole_file_source_ok(WHOLE_FILE, size, size));
        assert!(whole_file_source_ok(WHOLE_FILE, size, 2_097_152));
        assert!(!whole_file_source_ok(WHOLE_FILE, size - 1, size - 1));
        assert!(!whole_file_source_ok(WHOLE_FILE, size, 0));
        assert!(!whole_file_source_ok(WHOLE_FILE, size, size + 1));
        assert!(!whole_file_source_ok(WHOLE_FILE, 0, 0));
        for url in [
            "http://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://evil.example/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org.evil.example/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://a-b.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://x@pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org:8443/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org/f/../792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5?x=1",
            "https://pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5#x",
            "https://pxqg0b5k1i0.sssrr.org/f/0/0/647632531.5/name.mp4",
            "https://pxqg0b5k1i0.sssrr.org",
        ] {
            assert!(!whole_file_source_ok(url, size, size), "{url}");
        }
        assert!(!whole_file_source_ok(
            "https://pxqg0b5k1i0.sssrr.org/f/0/0/a.1.5",
            8_000_000_001,
            8_000_000_001
        ));
    }

    #[test]
    fn a_request_is_answered_from_the_part_holding_its_first_byte() {
        assert_eq!(
            plan_whole_file_span(3_990, 4_100, 10_000, 4_000),
            WholeFileSpan { part: 0, start: 3_990, end: 3_999, upstream_start: 3_990, upstream_end: 3_999 }
        );
        assert_eq!(
            plan_whole_file_span(4_000, 4_100, 10_000, 4_000),
            WholeFileSpan { part: 1, start: 4_000, end: 4_100, upstream_start: 0, upstream_end: 100 }
        );
        assert_eq!(
            plan_whole_file_span(9_000, 20_000, 10_000, 4_000),
            WholeFileSpan { part: 2, start: 9_000, end: 9_999, upstream_start: 1_000, upstream_end: 1_999 }
        );
        assert_eq!(
            plan_whole_file_span(0, 9_999, 10_000, 10_000),
            WholeFileSpan { part: 0, start: 0, end: 9_999, upstream_start: 0, upstream_end: 9_999 }
        );
        assert_eq!(whole_file_part_url(WHOLE_FILE, 0), WHOLE_FILE);
        assert_eq!(whole_file_part_url(WHOLE_FILE, 2), format!("{WHOLE_FILE}2"));
        assert_eq!(
            whole_file_key(WHOLE_FILE),
            md5_hex("792074bbfdcc6117d941d20f34aa4.647632531.5")
        );
    }

    #[test]
    fn the_head_unscrambles_from_any_offset() {
        let key = whole_file_key(WHOLE_FILE);
        let original: Vec<u8> = (0..80_000_u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut whole = original.clone();
        decrypt_with_hex_key(&key, &mut whole).unwrap();
        for offset in [0_usize, 13, 65_530, 70_000] {
            let mut chunk = original[offset..offset + 1_000].to_vec();
            unscramble_head_at(&key, offset as u64, &mut chunk).unwrap();
            let expected: Vec<u8> = (offset..offset + 1_000)
                .map(|at| if (at as u64) < ENCRYPTED_HEAD { whole[at] } else { original[at] })
                .collect();
            assert_eq!(chunk, expected, "offset {offset}");
        }
        assert!(looks_like_mp4(b"\0\0\0\x20ftypisom"));
        assert!(!looks_like_mp4(b"\0\0\0\x20ftu"));
    }
}
