#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
// Desktop-only helpers (setup links, tray text, log trimming) are pure so they stay testable on
// every platform, but only the Windows agent calls them.
#![cfg_attr(not(windows), allow(dead_code))]

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

const APP_TITLE: &str = "Animora RPC";
const DEFAULT_SERVER: &str = "https://phim.lvn123.site";
const DEFAULT_CONFIG_FILENAME: &str = "animora-rpc.json";
const CONFIG_DIR_NAME: &str = "Animora";
const LOG_FILENAME: &str = "animora-rpc.log";
const ACCOUNT_SECTION_PATH: &str = "/tai-khoan#discord-desktop";
const SETUP_URL_PREFIX: &str = "animora-rpc:";
const RPC_TOKEN_PREFIX: &str = "avs_rpc_";
const RPC_TOKEN_BODY_LEN: usize = 43;
const TOOLTIP_MAX_UNITS: usize = 127;
const LOG_MAX_BYTES: u64 = 1024 * 1024;
const LOG_KEEP_BYTES: usize = 256 * 1024;
const DEFAULT_INTERVAL_SECS: u64 = 5;
const MIN_INTERVAL_SECS: u64 = 3;
const MAX_INTERVAL_SECS: u64 = 60;
const AUTH_ERROR_BACKOFF_SECS: u64 = 30;
const HEARTBEAT_SECS: i64 = 45;
const DRIFT_THRESHOLD_SECS: f64 = 4.0;
const MAX_PROJECTION_AGE_SECS: i64 = 120;
const MAX_FRAME_LEN: usize = 1_048_576;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

#[cfg(windows)]
type IpcStream = fs::File;

#[cfg(unix)]
type IpcStream = UnixStream;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CliArgs {
    server: Option<String>,
    token: Option<String>,
    client_id: Option<String>,
    interval: Option<u64>,
    config: Option<PathBuf>,
    init: bool,
    help: bool,
    background: bool,
    install: bool,
    uninstall: bool,
    quit: bool,
    setup_url: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
}

/// Effective settings after merging CLI flags, environment variables and the config file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    server: String,
    token: Option<String>,
    client_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PresenceUser {
    #[serde(default)]
    username: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct WatchingPresence {
    film_id: String,
    film_title: String,
    #[serde(default)]
    film_poster: String,
    episode_slug: String,
    episode_name: String,
    #[serde(default)]
    position: f64,
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    playing: bool,
    #[serde(default)]
    updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct PresencePayload {
    #[serde(default)]
    presence: Option<WatchingPresence>,
    #[serde(default)]
    discord_client_id: Option<String>,
    #[serde(default)]
    user: Option<PresenceUser>,
}

#[derive(Debug, Clone, PartialEq)]
struct RenderedState {
    film_id: String,
    film_title: String,
    film_poster: String,
    episode_slug: String,
    episode_name: String,
    playing: bool,
    position: f64,
    duration: f64,
    sent_at_sec: i64,
}

impl RenderedState {
    fn from_presence(p: &WatchingPresence, now_sec: i64) -> Self {
        let duration = if p.duration.is_finite() && p.duration > 0.0 {
            p.duration
        } else {
            0.0
        };
        let position = if p.position.is_finite() && p.position > 0.0 {
            if duration > 0.0 {
                p.position.min(duration)
            } else {
                p.position
            }
        } else {
            0.0
        };

        Self {
            film_id: p.film_id.clone(),
            film_title: p.film_title.clone(),
            film_poster: p.film_poster.clone(),
            episode_slug: p.episode_slug.clone(),
            episode_name: p.episode_name.clone(),
            playing: p.playing,
            position,
            duration,
            sent_at_sec: now_sec,
        }
    }
}

enum FetchResult {
    Ok(PresencePayload),
    Unauthorized,
    Error(String),
}

struct DiscordIpc {
    stream: IpcStream,
    nonce: u64,
}

fn encode_frame(opcode: u32, payload: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn decode_frame_header(header: [u8; 8]) -> (u32, usize) {
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    (opcode, length)
}

impl DiscordIpc {
    #[cfg(windows)]
    fn connect(client_id: &str) -> io::Result<Self> {
        let mut last_err = io::Error::new(
            io::ErrorKind::NotFound,
            "Discord IPC pipe not found (discord-ipc-0..9)",
        );
        for index in 0..10 {
            let pipe_path = format!(r"\\.\pipe\discord-ipc-{index}");
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe_path)
            {
                Ok(stream) => match Self::handshake(stream, client_id) {
                    Ok(ipc) => return Ok(ipc),
                    Err(err) => last_err = err,
                },
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    #[cfg(unix)]
    fn connect(client_id: &str) -> io::Result<Self> {
        let mut last_err = io::Error::new(
            io::ErrorKind::NotFound,
            "Discord IPC socket not found (discord-ipc-0..9)",
        );

        let mut dirs: Vec<PathBuf> = Vec::new();
        for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            if let Some(val) = env::var_os(key) {
                if !val.is_empty() {
                    let path = PathBuf::from(val);
                    if !dirs.contains(&path) {
                        dirs.push(path);
                    }
                }
            }
        }
        let fallback = PathBuf::from(OsString::from("/tmp"));
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }

        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        for dir in dirs {
            candidate_dirs.push(dir.clone());
            candidate_dirs.push(dir.join("app").join("com.discordapp.Discord"));
            candidate_dirs.push(dir.join("snap.discord"));
        }

        for dir in candidate_dirs {
            for index in 0..10 {
                let sock_path = dir.join(format!("discord-ipc-{index}"));
                if !sock_path.exists() {
                    continue;
                }
                match UnixStream::connect(&sock_path) {
                    Ok(stream) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        match Self::handshake(stream, client_id) {
                            Ok(ipc) => return Ok(ipc),
                            Err(err) => last_err = err,
                        }
                    }
                    Err(err) => last_err = err,
                }
            }
        }

        Err(last_err)
    }

    #[cfg(not(any(windows, unix)))]
    fn connect(_client_id: &str) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Discord IPC is only supported on Windows and Unix",
        ))
    }

    #[cfg(any(windows, unix))]
    fn handshake(stream: IpcStream, client_id: &str) -> io::Result<Self> {
        let mut ipc = Self { stream, nonce: 0 };
        let payload = json!({
            "v": 1,
            "client_id": client_id,
        });
        ipc.write_frame(OP_HANDSHAKE, &payload)?;

        for _ in 0..8 {
            let (opcode, value) = ipc.read_frame()?;
            match opcode {
                OP_PING => {
                    ipc.write_frame(OP_PONG, &value)?;
                }
                OP_FRAME => {
                    if value.get("evt").and_then(Value::as_str) == Some("ERROR") {
                        let msg = value
                            .get("data")
                            .and_then(|d| d.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("Discord IPC handshake error");
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
                    }
                    return Ok(ipc);
                }
                OP_CLOSE => {
                    let msg = value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Discord closed IPC during handshake");
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, msg));
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected Discord IPC opcode {other} during handshake"),
                    ));
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Discord IPC did not return READY after handshake",
        ))
    }

    fn write_frame(&mut self, opcode: u32, payload: &Value) -> io::Result<()> {
        let frame = encode_frame(opcode, payload);
        if frame.len().saturating_sub(8) > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Discord IPC payload exceeds 1 MiB limit",
            ));
        }
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn read_frame(&mut self) -> io::Result<(u32, Value)> {
        let mut header = [0u8; 8];
        self.stream.read_exact(&mut header)?;
        let (opcode, length) = decode_frame_header(header);
        if length > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Discord IPC frame length {length} exceeds {MAX_FRAME_LEN} bytes"),
            ));
        }
        let mut buf = vec![0u8; length];
        self.stream.read_exact(&mut buf)?;
        let value = if buf.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&buf).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid JSON in Discord IPC frame: {err}"),
                )
            })?
        };
        Ok((opcode, value))
    }

    fn set_activity(&mut self, activity: Option<&Value>) -> io::Result<()> {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce_str = self.nonce.to_string();
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": process::id(),
                "activity": activity,
            },
            "nonce": nonce_str,
        });
        self.write_frame(OP_FRAME, &payload)?;

        for _ in 0..16 {
            let (opcode, value) = self.read_frame()?;
            match opcode {
                OP_PING => {
                    self.write_frame(OP_PONG, &value)?;
                }
                OP_CLOSE => {
                    let msg = value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Discord closed IPC connection");
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, msg));
                }
                OP_FRAME => {
                    if value.get("evt").and_then(Value::as_str) == Some("ERROR") {
                        let msg = value
                            .get("data")
                            .and_then(|d| d.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("Discord rejected SET_ACTIVITY");
                        return Err(io::Error::other(msg));
                    }
                    let matching_nonce =
                        value.get("nonce").and_then(Value::as_str) == Some(nonce_str.as_str());
                    let matching_cmd =
                        value.get("cmd").and_then(Value::as_str) == Some("SET_ACTIVITY");
                    if matching_nonce || matching_cmd {
                        return Ok(());
                    }
                }
                OP_PONG => {}
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected Discord IPC opcode {other}"),
                    ));
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for SET_ACTIVITY response from Discord IPC",
        ))
    }
}

fn format_clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "00:00".to_string();
    }
    let total = seconds.floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn truncate_utf8(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = input.chars().count();
    if count <= max_chars {
        return input.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = input.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Truncates to at most `max_units` UTF-16 code units (ellipsis included) without ever splitting
/// a surrogate pair.
fn truncate_utf16(input: &str, max_units: usize) -> String {
    if input.encode_utf16().count() <= max_units {
        return input.to_string();
    }
    if max_units == 0 {
        return String::new();
    }
    let budget = max_units - 1;
    let mut used = 0;
    let mut out = String::new();
    for ch in input.chars() {
        let width = ch.len_utf16();
        if used + width > budget {
            break;
        }
        used += width;
        out.push(ch);
    }
    out.push('…');
    out
}

fn tray_tooltip(status: &str) -> String {
    truncate_utf16(&format!("{APP_TITLE} – {status}"), TOOLTIP_MAX_UNITS)
}

fn resolve_poster_url(server: &str, poster: &str) -> Option<String> {
    let trimmed = poster.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with('/') {
        let base = server.trim().trim_end_matches('/');
        if base.starts_with("https://") || base.starts_with("http://") {
            return Some(format!("{base}{trimmed}"));
        }
    }
    None
}

fn build_activity(server: &str, p: &WatchingPresence, now_ms: i64) -> Value {
    let duration = if p.duration.is_finite() && p.duration > 0.0 {
        p.duration
    } else {
        0.0
    };
    let position = if p.position.is_finite() && p.position > 0.0 {
        if duration > 0.0 {
            p.position.min(duration)
        } else {
            p.position
        }
    } else {
        0.0
    };

    let title_src = p.film_title.trim();
    let details = truncate_utf8(if title_src.is_empty() { "Animora" } else { title_src }, 128);

    let ep_src = p.episode_name.trim();
    let ep_label = if ep_src.is_empty() { "Đang phát" } else { ep_src };
    let state_raw = if p.playing {
        if duration > 0.0 {
            format!("{ep_label} • {} / {}", format_clock(position), format_clock(duration))
        } else {
            format!("{ep_label} • Đang xem")
        }
    } else if duration > 0.0 {
        format!(
            "{ep_label} • Tạm dừng ({} / {})",
            format_clock(position),
            format_clock(duration)
        )
    } else {
        format!("{ep_label} • Tạm dừng")
    };
    let state = truncate_utf8(&state_raw, 128);

    let mut activity = Map::new();
    activity.insert("type".to_string(), json!(3));
    activity.insert("details".to_string(), json!(details));
    activity.insert("state".to_string(), json!(state));

    if p.playing && duration > 0.0 {
        let now_sec = now_ms / 1000;
        let pos_sec = position.round() as i64;
        let dur_sec = duration.round() as i64;
        let start = (now_sec - pos_sec).max(0);
        let end = start + dur_sec;
        activity.insert("timestamps".to_string(), json!({ "start": start, "end": end }));
    }

    if let Some(url) = resolve_poster_url(server, &p.film_poster) {
        activity.insert(
            "assets".to_string(),
            json!({
                "large_image": url,
                "large_text": details,
            }),
        );
    }

    let base = server.trim().trim_end_matches('/');
    let film_id = p.film_id.trim();
    let episode_slug = p.episode_slug.trim();
    if !film_id.is_empty() && !episode_slug.is_empty() {
        let watch_url = format!("{base}/phim/{film_id}/{episode_slug}");
        if (watch_url.starts_with("https://") || watch_url.starts_with("http://"))
            && watch_url.len() <= 512
        {
            activity.insert(
                "buttons".to_string(),
                json!([{
                    "label": "Xem trên Animora",
                    "url": watch_url,
                }]),
            );
        }
    }

    Value::Object(activity)
}

fn should_update(
    prev: Option<&RenderedState>,
    next: Option<&RenderedState>,
    now_sec: i64,
) -> bool {
    match (prev, next) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(a), Some(b)) => {
            if a.film_id != b.film_id
                || a.episode_slug != b.episode_slug
                || a.film_title != b.film_title
                || a.film_poster != b.film_poster
                || a.episode_name != b.episode_name
                || a.playing != b.playing
            {
                return true;
            }
            if (a.duration - b.duration).abs() >= 1.0 {
                return true;
            }
            let elapsed = (now_sec - a.sent_at_sec).max(0);
            if elapsed >= HEARTBEAT_SECS {
                return true;
            }
            let expected_pos = if b.playing {
                a.position + elapsed as f64
            } else {
                a.position
            };
            (b.position - expected_pos).abs() >= DRIFT_THRESHOLD_SECS
        }
    }
}

fn effective_presence(p: &WatchingPresence, now_sec: i64) -> WatchingPresence {
    let mut projected = p.clone();
    if projected.playing && projected.updated_at > 0 && projected.position.is_finite() {
        let age = (now_sec - projected.updated_at).clamp(0, MAX_PROJECTION_AGE_SECS) as f64;
        let next_pos = (projected.position.max(0.0)) + age;
        projected.position = if projected.duration.is_finite() && projected.duration > 0.0 {
            next_pos.min(projected.duration)
        } else {
            next_pos
        };
    }
    projected
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn account_display_name(user: Option<&PresenceUser>) -> Option<String> {
    let user = user?;
    non_empty_trimmed(Some(user.display_name.as_str()))
        .or_else(|| non_empty_trimmed(Some(user.username.as_str())))
}

fn is_setup_url_arg(arg: &str) -> bool {
    arg.get(..SETUP_URL_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SETUP_URL_PREFIX))
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();

    if let Some(first) = args.first() {
        if is_setup_url_arg(first) {
            if args.len() > 1 {
                return Err("Liên kết animora-rpc: phải là tham số duy nhất".to_string());
            }
            parsed.setup_url = Some(first.clone());
            return Ok(parsed);
        }
    }

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                parsed.help = true;
            }
            "--init" => {
                parsed.init = true;
            }
            "--background" => {
                parsed.background = true;
            }
            "--install" => {
                parsed.install = true;
            }
            "--uninstall" => {
                parsed.uninstall = true;
            }
            "--quit" => {
                parsed.quit = true;
            }
            "--server" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Thiếu giá trị cho --server".to_string())?;
                parsed.server = Some(val);
            }
            "--token" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Thiếu giá trị cho --token".to_string())?;
                parsed.token = Some(val);
            }
            "--client-id" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Thiếu giá trị cho --client-id".to_string())?;
                parsed.client_id = Some(val);
            }
            "--interval" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Thiếu giá trị cho --interval".to_string())?;
                let secs: u64 = val
                    .parse()
                    .map_err(|_| format!("Giá trị --interval không hợp lệ: {val}"))?;
                parsed.interval = Some(secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS));
            }
            "--config" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Thiếu giá trị cho --config".to_string())?;
                parsed.config = Some(PathBuf::from(val));
            }
            other => {
                if let Some(val) = other.strip_prefix("--server=") {
                    parsed.server = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--token=") {
                    parsed.token = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--client-id=") {
                    parsed.client_id = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--interval=") {
                    let secs: u64 = val
                        .parse()
                        .map_err(|_| format!("Giá trị --interval không hợp lệ: {val}"))?;
                    parsed.interval = Some(secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS));
                } else if let Some(val) = other.strip_prefix("--config=") {
                    parsed.config = Some(PathBuf::from(val));
                } else {
                    return Err(format!(
                        "Tham số không hợp lệ: {} (chạy --help để xem hướng dẫn)",
                        redact_tokens(other)
                    ));
                }
            }
        }
    }

    let exclusive = [parsed.init, parsed.install, parsed.uninstall, parsed.quit]
        .iter()
        .filter(|flag| **flag)
        .count();
    if exclusive > 1 {
        return Err("Chỉ dùng một trong các tùy chọn --init, --install, --uninstall, --quit".to_string());
    }

    Ok(parsed)
}

// ---------------------------------------------------------------------------------------------
// Setup link: animora-rpc://setup?server=<https origin>&token=<avs_rpc_…>
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SetupRequest {
    /// Normalised origin without trailing slash, e.g. `https://phim.lvn123.site`.
    server: String,
    /// Host (with explicit port, if any) for display.
    host: String,
    token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupUrlError {
    Scheme,
    Target,
    Encoding,
    DuplicateParam,
    MissingServer,
    MissingToken,
    ServerNotHttps,
    ServerUserinfo,
    ServerPath,
    ServerQueryOrFragment,
    ServerHost,
    Token,
}

impl SetupUrlError {
    fn message(self) -> &'static str {
        match self {
            Self::Scheme => "liên kết không dùng giao thức animora-rpc:",
            Self::Target => "liên kết không phải animora-rpc://setup",
            Self::Encoding => "liên kết chứa ký tự mã hóa sai",
            Self::DuplicateParam => "tham số server hoặc token bị lặp lại",
            Self::MissingServer => "thiếu địa chỉ máy chủ",
            Self::MissingToken => "thiếu mã kết nối",
            Self::ServerNotHttps => "máy chủ phải dùng https://",
            Self::ServerUserinfo => "địa chỉ máy chủ không được chứa thông tin đăng nhập",
            Self::ServerPath => "địa chỉ máy chủ không được chứa đường dẫn",
            Self::ServerQueryOrFragment => "địa chỉ máy chủ không được chứa truy vấn hoặc phân đoạn",
            Self::ServerHost => "tên máy chủ không hợp lệ",
            Self::Token => "mã kết nối sai định dạng",
        }
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_value(*bytes.get(i + 1)?)?;
            let lo = hex_value(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Accepts only `https://host[:port]` optionally followed by a single `/`.
/// Returns `(origin, display_host)`.
fn parse_https_origin(input: &str) -> Result<(String, String), SetupUrlError> {
    const SCHEME: &str = "https://";
    let rest = match input.get(..SCHEME.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(SCHEME) => &input[SCHEME.len()..],
        _ => return Err(SetupUrlError::ServerNotHttps),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err(SetupUrlError::ServerUserinfo);
    }
    match tail {
        "" | "/" => {}
        t if t.starts_with('?')
            || t.starts_with('#')
            || t.starts_with("/?")
            || t.starts_with("/#") =>
        {
            return Err(SetupUrlError::ServerQueryOrFragment)
        }
        _ => return Err(SetupUrlError::ServerPath),
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if !is_valid_hostname(host) {
        return Err(SetupUrlError::ServerHost);
    }
    let host = host.to_ascii_lowercase();
    let display = match port {
        Some(port) => {
            if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SetupUrlError::ServerHost);
            }
            let number: u32 = port.parse().map_err(|_| SetupUrlError::ServerHost)?;
            if number == 0 || number > 65_535 {
                return Err(SetupUrlError::ServerHost);
            }
            format!("{host}:{number}")
        }
        None => host,
    };
    Ok((format!("https://{display}"), display))
}

fn is_valid_rpc_token(token: &str) -> bool {
    token.strip_prefix(RPC_TOKEN_PREFIX).is_some_and(|body| {
        body.len() == RPC_TOKEN_BODY_LEN
            && body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn parse_setup_url(raw: &str) -> Result<SetupRequest, SetupUrlError> {
    let raw = raw.trim();
    let rest = if is_setup_url_arg(raw) {
        &raw[SETUP_URL_PREFIX.len()..]
    } else {
        return Err(SetupUrlError::Scheme);
    };
    // A fragment on the setup link itself carries nothing; the server value is percent-encoded.
    let rest = rest.split('#').next().unwrap_or_default();
    let rest = rest.strip_prefix("//").ok_or(SetupUrlError::Target)?;
    let (target, query) = rest.split_once('?').unwrap_or((rest, ""));
    if !(target.eq_ignore_ascii_case("setup") || target.eq_ignore_ascii_case("setup/")) {
        return Err(SetupUrlError::Target);
    }

    let mut server: Option<String> = None;
    let mut token: Option<String> = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key).ok_or(SetupUrlError::Encoding)?;
        let value = percent_decode(value).ok_or(SetupUrlError::Encoding)?;
        let slot = match key.as_str() {
            "server" => &mut server,
            "token" => &mut token,
            _ => continue,
        };
        if slot.is_some() {
            return Err(SetupUrlError::DuplicateParam);
        }
        *slot = Some(value);
    }

    let server = server.ok_or(SetupUrlError::MissingServer)?;
    let token = token.ok_or(SetupUrlError::MissingToken)?;
    let (server, host) = parse_https_origin(&server)?;
    if !is_valid_rpc_token(&token) {
        return Err(SetupUrlError::Token);
    }
    Ok(SetupRequest {
        server,
        host,
        token,
    })
}

/// Replaces anything that looks like an RPC token so it never reaches logs or dialogs.
fn redact_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(RPC_TOKEN_PREFIX) {
        out.push_str(&rest[..idx]);
        out.push_str(RPC_TOKEN_PREFIX);
        out.push_str("***");
        let after = &rest[idx + RPC_TOKEN_PREFIX.len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------------------------
// Registry command lines, log trimming, tray status
// ---------------------------------------------------------------------------------------------

fn url_handler_command(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

fn autostart_command(exe: &str) -> String {
    format!("\"{exe}\" --background")
}

fn log_needs_trim(len: u64) -> bool {
    len > LOG_MAX_BYTES
}

/// Newest `LOG_KEEP_BYTES` of the log, starting at a line boundary when one exists.
fn log_keep_tail(data: &[u8]) -> &[u8] {
    if data.len() <= LOG_KEEP_BYTES {
        return data;
    }
    let tail = &data[data.len() - LOG_KEEP_BYTES..];
    match tail.iter().position(|&b| b == b'\n') {
        Some(idx) => &tail[idx + 1..],
        None => tail,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentStatus {
    Starting,
    Watching { title: String, episode: String },
    Paused { title: String },
    Idle,
    DiscordClosed,
    NotConnected,
    InvalidToken,
    ServerUnreachable,
    Hidden,
}

impl AgentStatus {
    fn text(&self) -> String {
        match self {
            Self::Starting => "Đang khởi động".to_string(),
            Self::Watching { title, episode } if episode.is_empty() => format!("Đang xem: {title}"),
            Self::Watching { title, episode } => format!("Đang xem: {title} • {episode}"),
            Self::Paused { title } => format!("Tạm dừng: {title}"),
            Self::Idle => "Chờ bạn mở phim".to_string(),
            Self::DiscordClosed => "Discord chưa mở".to_string(),
            Self::NotConnected => "Chưa kết nối tài khoản".to_string(),
            Self::InvalidToken => "Mã kết nối không hợp lệ".to_string(),
            Self::ServerUnreachable => "Mất kết nối máy chủ".to_string(),
            Self::Hidden => "Đã ẩn trạng thái".to_string(),
        }
    }

    fn for_presence(presence: Option<&WatchingPresence>) -> Self {
        match presence {
            None => Self::Idle,
            Some(p) => {
                let title = non_empty_trimmed(Some(p.film_title.as_str()))
                    .unwrap_or_else(|| "Animora".to_string());
                if p.playing {
                    Self::Watching {
                        title,
                        episode: p.episode_name.trim().to_string(),
                    }
                } else {
                    Self::Paused { title }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Config files
// ---------------------------------------------------------------------------------------------

fn env_dir(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn exe_dir() -> Option<PathBuf> {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

fn primary_config_path(appdata: Option<&Path>) -> Option<PathBuf> {
    appdata.map(|dir| dir.join(CONFIG_DIR_NAME).join(DEFAULT_CONFIG_FILENAME))
}

/// Where the config is read from: `--config` > `%APPDATA%\Animora\animora-rpc.json` (if present)
/// > legacy `animora-rpc.json` next to the exe (if present) > the `%APPDATA%` path.
fn choose_config_path(
    cli: Option<&Path>,
    appdata: Option<&Path>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(path) = cli {
        return path.to_path_buf();
    }
    let primary = primary_config_path(appdata);
    if let Some(path) = primary.as_deref() {
        if exists(path) {
            return path.to_path_buf();
        }
    }
    let legacy = exe_dir.map(|dir| dir.join(DEFAULT_CONFIG_FILENAME));
    if let Some(path) = legacy.as_deref() {
        if exists(path) {
            return path.to_path_buf();
        }
    }
    primary
        .or(legacy)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILENAME))
}

/// Where new config is written: `--config` > `%APPDATA%` path > exe dir (no `%APPDATA%`).
fn choose_config_write_path(
    cli: Option<&Path>,
    appdata: Option<&Path>,
    exe_dir: Option<&Path>,
) -> PathBuf {
    if let Some(path) = cli {
        return path.to_path_buf();
    }
    primary_config_path(appdata)
        .or_else(|| exe_dir.map(|dir| dir.join(DEFAULT_CONFIG_FILENAME)))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILENAME))
}

fn resolve_config_path(cli: Option<&Path>) -> PathBuf {
    choose_config_path(
        cli,
        env_dir("APPDATA").as_deref(),
        exe_dir().as_deref(),
        Path::exists,
    )
}

fn resolve_config_write_path(cli: Option<&Path>) -> PathBuf {
    choose_config_write_path(cli, env_dir("APPDATA").as_deref(), exe_dir().as_deref())
}

fn load_config(path: &Path, explicit: bool) -> Result<ConfigFile, String> {
    if !path.exists() {
        if explicit {
            return Err(format!("Không tìm thấy tệp cấu hình: {}", path.display()));
        }
        return Ok(ConfigFile::default());
    }
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("Không thể đọc tệp cấu hình {}: {err}", path.display()))?;
    serde_json::from_str::<ConfigFile>(&raw)
        .map_err(|err| format!("Tệp cấu hình {} sai định dạng JSON: {err}", path.display()))
}

/// Writes the config atomically (temp file in the same directory, then rename).
fn save_config(path: &Path, cfg: &ConfigFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                format!("Không thể tạo thư mục {}: {err}", parent.display())
            })?;
        }
    }
    let mut content = serde_json::to_string_pretty(cfg)
        .map_err(|err| format!("Không thể mã hóa JSON cấu hình: {err}"))?;
    content.push('\n');

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_CONFIG_FILENAME.to_string());
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));
    fs::write(&tmp_path, content)
        .map_err(|err| format!("Không thể ghi tệp cấu hình {}: {err}", tmp_path.display()))?;
    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Không thể ghi tệp cấu hình {}: {err}", path.display())
    })
}

fn resolve_settings(
    cli: &CliArgs,
    file: &ConfigFile,
    env_token: Option<&str>,
    env_client_id: Option<&str>,
) -> Settings {
    let server = non_empty_trimmed(cli.server.as_deref())
        .or_else(|| non_empty_trimmed(file.server.as_deref()))
        .unwrap_or_else(|| DEFAULT_SERVER.to_string())
        .trim_end_matches('/')
        .to_string();
    let token = non_empty_trimmed(cli.token.as_deref())
        .or_else(|| non_empty_trimmed(env_token))
        .or_else(|| non_empty_trimmed(file.token.as_deref()));
    let client_id = non_empty_trimmed(cli.client_id.as_deref())
        .or_else(|| non_empty_trimmed(env_client_id))
        .or_else(|| non_empty_trimmed(file.client_id.as_deref()));
    Settings {
        server,
        token,
        client_id,
    }
}

/// `--init`: merge current settings and write them to the (new) config path.
/// Returns the written path and whether a token was saved.
fn init_config(cli: &CliArgs) -> Result<(PathBuf, bool), String> {
    let read_path = resolve_config_path(cli.config.as_deref());
    let file_cfg = load_config(&read_path, false)?;
    let env_token = env::var("ANIMORA_RPC_TOKEN").ok();
    let env_client_id = env::var("DISCORD_CLIENT_ID").ok();
    let settings = resolve_settings(cli, &file_cfg, env_token.as_deref(), env_client_id.as_deref());
    let has_token = settings.token.is_some();
    let write_path = resolve_config_write_path(cli.config.as_deref());
    save_config(
        &write_path,
        &ConfigFile {
            server: Some(settings.server),
            token: settings.token,
            client_id: settings.client_id,
        },
    )?;
    Ok((write_path, has_token))
}

fn init_report(path: &Path, has_token: bool) -> String {
    let mut out = format!("[OK] Đã lưu cấu hình tại: {}", path.display());
    if has_token {
        out.push_str("\n[OK] Lần sau bạn chỉ cần mở trực tiếp animora_rpc (double-click) để chạy.");
    } else {
        out.push_str(
            "\n[WARN] Chưa có RPC token. Hãy chạy lại với --init --token <avs_rpc_...> hoặc điền \"token\" vào tệp cấu hình.",
        );
    }
    out
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent("animora-rpc/1.0")
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
}

fn fetch_presence(agent: &ureq::Agent, server: &str, token: &str) -> FetchResult {
    let url = format!("{}/api/me/presence", server.trim_end_matches('/'));
    let response = agent
        .get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/json")
        .call();

    match response {
        Ok(resp) => match resp.into_string() {
            Ok(body) => match serde_json::from_str::<PresencePayload>(&body) {
                Ok(payload) => FetchResult::Ok(payload),
                Err(err) => FetchResult::Error(format!("invalid JSON response: {err}")),
            },
            Err(err) => FetchResult::Error(format!("failed to read response body: {err}")),
        },
        Err(ureq::Error::Status(401, _)) => FetchResult::Unauthorized,
        Err(ureq::Error::Status(code, _)) => FetchResult::Error(format!("HTTP {code}")),
        Err(ureq::Error::Transport(err)) => FetchResult::Error(err.to_string()),
    }
}

fn help_text() -> String {
    format!(
        "\
animora_rpc — Discord Rich Presence Bridge cho Animora (Watching Activity)

CÁCH DÙNG / USAGE:
  animora_rpc [OPTIONS]
  animora_rpc animora-rpc://setup?server=...&token=...   (Windows: mở từ nút trên trang tài khoản)

CHẾ ĐỘ WINDOWS / WINDOWS MODES:
  (không tham số), --background
                         Chạy nền ở khay hệ thống / Run in the system tray
  --install              Đăng ký liên kết animora-rpc://, khởi động cùng Windows và chạy nền
                         Register the URL scheme + autostart, then start the tray agent
  --uninstall            Gỡ khởi động cùng Windows, gỡ liên kết animora-rpc:// và thoát bản đang chạy
                         Remove autostart + URL scheme and stop the running agent
  --quit                 Thoát bản đang chạy / Stop the running agent

TÙY CHỌN / OPTIONS:
  --server <url>         URL máy chủ Animora (mặc định: {DEFAULT_SERVER})
                         Animora server URL (default: {DEFAULT_SERVER})
  --token <avs_rpc_...>  Token RPC cá nhân lấy tại /tai-khoan (hoặc biến môi trường ANIMORA_RPC_TOKEN)
                         Personal RPC token from /tai-khoan (or env ANIMORA_RPC_TOKEN)
  --client-id <app_id>   Discord Application Client ID (tùy chọn; tự lấy từ máy chủ hoặc DISCORD_CLIENT_ID)
                         Discord Application Client ID (optional; auto-fetched from server or DISCORD_CLIENT_ID)
  --interval <seconds>   Chu kỳ kiểm tra trạng thái, từ {MIN_INTERVAL_SECS} đến {MAX_INTERVAL_SECS} giây (mặc định: {DEFAULT_INTERVAL_SECS})
                         Polling interval in seconds, {MIN_INTERVAL_SECS}..={MAX_INTERVAL_SECS} (default: {DEFAULT_INTERVAL_SECS})
  --config <path>        Đường dẫn tệp cấu hình JSON (mặc định: %APPDATA%\\{CONFIG_DIR_NAME}\\{DEFAULT_CONFIG_FILENAME};
                         vẫn đọc {DEFAULT_CONFIG_FILENAME} cùng thư mục thực thi nếu có)
                         Path to JSON config file (default: %APPDATA%\\{CONFIG_DIR_NAME}\\{DEFAULT_CONFIG_FILENAME};
                         a legacy {DEFAULT_CONFIG_FILENAME} next to the executable is still read)
  --init                 Lưu cấu hình hiện tại để lần sau chỉ cần mở trực tiếp
                         Write current settings to the config file so you can double-click next time
  -h, --help             Hiển thị hướng dẫn này / Show this help message

VÍ DỤ / EXAMPLES:
  1) Lưu cấu hình 1 lần (sau đó chỉ cần double-click animora_rpc.exe):
     animora_rpc --init --token avs_rpc_xxx --server {DEFAULT_SERVER}

  2) Chạy trực tiếp bằng dòng lệnh:
     animora_rpc --token avs_rpc_xxx

  3) Chạy với biến môi trường:
     ANIMORA_RPC_TOKEN=avs_rpc_xxx animora_rpc"
    )
}

fn print_help() {
    println!("{}", help_text());
}

fn format_watch_log(p: &WatchingPresence) -> String {
    let ep = p.episode_name.trim();
    let title = p.film_title.trim();
    let has_dur = p.duration.is_finite() && p.duration > 0.0;
    if p.playing {
        if has_dur {
            format!(
                "[WATCHING] {title} — {ep} ({} / {})",
                format_clock(p.position),
                format_clock(p.duration)
            )
        } else {
            format!("[WATCHING] {title} — {ep}")
        }
    } else if has_dur {
        format!(
            "[WATCHING] {title} — {ep} (Tạm dừng {} / {})",
            format_clock(p.position),
            format_clock(p.duration)
        )
    } else {
        format!("[WATCHING] {title} — {ep} (Tạm dừng)")
    }
}

#[cfg(not(windows))]
fn run() -> Result<(), String> {
    let cli = parse_args(env::args().skip(1))?;
    if cli.help {
        print_help();
        return Ok(());
    }
    if cli.setup_url.is_some() || cli.install || cli.uninstall || cli.quit {
        return Err(
            "Liên kết animora-rpc:// và các chế độ --install/--uninstall/--quit chỉ hỗ trợ trên Windows."
                .to_string(),
        );
    }

    if cli.init {
        let (path, has_token) = init_config(&cli)?;
        println!("{}", init_report(&path, has_token));
        return Ok(());
    }

    let config_path = resolve_config_path(cli.config.as_deref());
    let file_cfg = load_config(&config_path, cli.config.is_some())?;

    let env_token = env::var("ANIMORA_RPC_TOKEN").ok();
    let env_client_id = env::var("DISCORD_CLIENT_ID").ok();
    let Settings {
        server,
        token,
        client_id: mut client_id,
    } = resolve_settings(&cli, &file_cfg, env_token.as_deref(), env_client_id.as_deref());

    let Some(token) = token else {
        return Err(format!(
            "Thiếu RPC token. Hãy tạo token tại {server}/tai-khoan rồi chạy:\n  \
             animora_rpc --init --token avs_rpc_...\n\
             Hoặc đặt biến môi trường ANIMORA_RPC_TOKEN (xem thêm --help)."
        ));
    };

    let interval = cli
        .interval
        .unwrap_or(DEFAULT_INTERVAL_SECS)
        .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS);

    println!("[INFO] Animora Discord RPC đang chạy");
    println!("[INFO] Server: {server} | Poll interval: {interval}s");

    let agent = build_http_agent();

    let mut ipc: Option<DiscordIpc> = None;
    let mut last_rendered: Option<RenderedState> = None;
    let mut warned_missing_client_id = false;
    let mut warned_discord_offline = false;
    let mut warned_auth = false;
    let mut warned_fetch_err = false;
    let mut logged_user = false;

    loop {
        match fetch_presence(&agent, &server, &token) {
            FetchResult::Unauthorized => {
                if !warned_auth {
                    eprintln!(
                        "[ERR] Token RPC không hợp lệ hoặc đã bị thu hồi. Hãy tạo token mới tại {server}/tai-khoan và cập nhật cấu hình (thử lại sau {AUTH_ERROR_BACKOFF_SECS}s)."
                    );
                    warned_auth = true;
                }
                if last_rendered.is_some() {
                    if let Some(conn) = ipc.as_mut() {
                        if conn.set_activity(None).is_ok() {
                            println!("[IDLE] Cleared Discord activity");
                        } else {
                            ipc = None;
                        }
                    }
                    last_rendered = None;
                }
                thread::sleep(Duration::from_secs(AUTH_ERROR_BACKOFF_SECS));
                continue;
            }
            FetchResult::Error(err) => {
                if !warned_fetch_err {
                    eprintln!("[WARN] Không thể lấy trạng thái từ máy chủ ({err}), đang thử lại...");
                    warned_fetch_err = true;
                }
                thread::sleep(Duration::from_secs(interval));
                continue;
            }
            FetchResult::Ok(payload) => {
                if warned_auth || warned_fetch_err {
                    println!("[OK] Đã kết nối lại với máy chủ Animora");
                    warned_auth = false;
                    warned_fetch_err = false;
                }

                if !logged_user {
                    if let Some(name) = account_display_name(payload.user.as_ref()) {
                        println!("[OK] Tài khoản Animora: {name}");
                    }
                    logged_user = true;
                }

                if client_id.is_none() {
                    if let Some(server_cid) =
                        non_empty_trimmed(payload.discord_client_id.as_deref())
                    {
                        client_id = Some(server_cid);
                        warned_missing_client_id = false;
                    }
                }

                let Some(cid) = client_id.as_deref() else {
                    if !warned_missing_client_id {
                        eprintln!(
                            "[WARN] Chưa có Discord Client ID. Hãy cấu hình DISCORD_CLIENT_ID trên máy chủ hoặc truyền --client-id <discord_app_id>."
                        );
                        warned_missing_client_id = true;
                    }
                    thread::sleep(Duration::from_secs(interval));
                    continue;
                };

                if ipc.is_none() {
                    match DiscordIpc::connect(cid) {
                        Ok(conn) => {
                            println!("[OK] Connected to Discord IPC");
                            ipc = Some(conn);
                            last_rendered = None;
                            warned_discord_offline = false;
                        }
                        Err(_) => {
                            if !warned_discord_offline {
                                println!("[WARN] Discord not running, retrying...");
                                warned_discord_offline = true;
                            }
                            thread::sleep(Duration::from_secs(interval));
                            continue;
                        }
                    }
                }

                let now_ms = unix_now_ms();
                let now_sec = now_ms / 1000;
                let effective = payload
                    .presence
                    .as_ref()
                    .map(|p| effective_presence(p, now_sec));
                let next_state = effective
                    .as_ref()
                    .map(|p| RenderedState::from_presence(p, now_sec));

                if should_update(last_rendered.as_ref(), next_state.as_ref(), now_sec) {
                    let activity_payload = effective
                        .as_ref()
                        .map(|p| build_activity(&server, p, now_ms));

                    let send_result = if let Some(conn) = ipc.as_mut() {
                        conn.set_activity(activity_payload.as_ref())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::NotConnected,
                            "Discord IPC not connected",
                        ))
                    };

                    let final_result = match send_result {
                        Ok(()) => Ok(()),
                        Err(_) => match DiscordIpc::connect(cid) {
                            Ok(mut new_conn) => {
                                println!("[OK] Connected to Discord IPC");
                                let retry = new_conn.set_activity(activity_payload.as_ref());
                                if retry.is_ok() {
                                    ipc = Some(new_conn);
                                    warned_discord_offline = false;
                                } else {
                                    ipc = None;
                                }
                                retry
                            }
                            Err(err) => {
                                ipc = None;
                                Err(err)
                            }
                        },
                    };

                    match final_result {
                        Ok(()) => {
                            match (&effective, &last_rendered, &next_state) {
                                (Some(p), prev, Some(next)) => {
                                    let changed = match prev {
                                        Some(a) => {
                                            a.film_id != next.film_id
                                                || a.episode_slug != next.episode_slug
                                                || a.playing != next.playing
                                        }
                                        None => true,
                                    };
                                    if changed {
                                        println!("{}", format_watch_log(p));
                                    }
                                }
                                (None, Some(_), None) => {
                                    println!("[IDLE] Cleared Discord activity");
                                }
                                _ => {}
                            }
                            last_rendered = next_state;
                        }
                        Err(_) => {
                            last_rendered = None;
                            if !warned_discord_offline {
                                println!("[WARN] Discord not running, retrying...");
                                warned_discord_offline = true;
                            }
                        }
                    }
                }
            }
        }

        thread::sleep(Duration::from_secs(interval));
    }
}

#[cfg(not(windows))]
fn main() {
    if let Err(err) = run() {
        eprintln!("[ERR] {err}");
        process::exit(1);
    }
}

#[cfg(windows)]
fn main() {
    process::exit(win::main());
}

// ---------------------------------------------------------------------------------------------
// Windows desktop agent: tray icon, URL scheme setup, autostart, file log
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::IntoRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
        HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ,
    };
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_MESSAGE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
        DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
        LoadIconW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
        RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON,
        HMENU, IDI_APPLICATION, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK,
        MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MENU_ITEM_FLAGS, MESSAGEBOX_STYLE, MF_CHECKED,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_DESTROY,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
    };

    const AGENT_MUTEX_NAME: &str = "Local\\AnimoraRpcAgent";
    const AGENT_WINDOW_CLASS: &str = "AnimoraRpcAgentWindow";
    const URL_SCHEME_KEY: &str = "Software\\Classes\\animora-rpc";
    const URL_COMMAND_KEY: &str = "Software\\Classes\\animora-rpc\\shell\\open\\command";
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE_NAME: &str = "AnimoraRPC";

    const WM_TRAY: u32 = WM_APP + 1;
    const WM_STATUS: u32 = WM_APP + 2;
    const TRAY_ICON_ID: u32 = 1;

    const ID_STATUS: usize = 1;
    const ID_OPEN: usize = 2;
    const ID_ACCOUNT: usize = 3;
    const ID_PAUSE: usize = 4;
    const ID_AUTOSTART: usize = 5;
    const ID_EXIT: usize = 6;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    const SHUTDOWN_CLEAR_TIMEOUT: Duration = Duration::from_secs(3);
    const AGENT_EXIT_WAIT: Duration = Duration::from_secs(5);

    const ICON_SIZE: usize = 32;
    /// Animora accent, the site's `--primary` (RGB).
    const ICON_ACCENT: (u32, u32, u32) = (0xFF, 0xD8, 0x75);
    /// Play glyph on the accent, like the site's dark text on primary buttons (RGB).
    const ICON_GLYPH: (u32, u32, u32) = (0x11, 0x13, 0x1A);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- log ----------------------------------------------------------------------------

    static LOG_LOCK: Mutex<()> = Mutex::new(());

    fn log_path() -> Option<PathBuf> {
        env_dir("LOCALAPPDATA").map(|dir| dir.join(CONFIG_DIR_NAME).join(LOG_FILENAME))
    }

    fn format_utc(secs: i64) -> String {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        )
    }

    pub(super) fn log(message: &str) {
        let Some(path) = log_path() else {
            return;
        };
        let _guard = lock(&LOG_LOCK);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&path) {
            if log_needs_trim(meta.len()) {
                if let Ok(data) = fs::read(&path) {
                    let _ = fs::write(&path, log_keep_tail(&data));
                }
            }
        }
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(
                file,
                "{} [{}] {}",
                format_utc(unix_now_ms() / 1000),
                process::id(),
                redact_tokens(message)
            );
        }
    }

    // ---- user-facing output ---------------------------------------------------------------

    /// Attaches to the console of the launching terminal (if any) and makes sure stdout/stderr
    /// point at it.
    fn attach_parent_console() -> bool {
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return false;
            }
            for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let handle = GetStdHandle(id);
                if handle == 0 || handle == INVALID_HANDLE_VALUE {
                    if let Ok(conout) = fs::OpenOptions::new().write(true).open("CONOUT$") {
                        SetStdHandle(id, conout.into_raw_handle() as HANDLE);
                    }
                }
            }
        }
        // The shell prompt was already printed when a GUI-subsystem process starts.
        println!();
        true
    }

    fn message_box(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
        let text = wide(text);
        let caption = wide(APP_TITLE);
        unsafe {
            MessageBoxW(
                0,
                text.as_ptr(),
                caption.as_ptr(),
                style | MB_SETFOREGROUND | MB_TOPMOST,
            )
        }
    }

    struct Reporter {
        console: bool,
    }

    impl Reporter {
        fn console() -> Self {
            Self {
                console: attach_parent_console(),
            }
        }

        fn gui() -> Self {
            Self { console: false }
        }

        fn info(&self, message: &str) {
            log(message);
            if self.console {
                println!("{message}");
            } else {
                message_box(message, MB_ICONINFORMATION | MB_OK);
            }
        }

        /// Printed only when a console is attached; otherwise just logged.
        fn note(&self, message: &str) {
            log(message);
            if self.console {
                println!("{message}");
            }
        }

        fn error(&self, message: &str) {
            log(&format!("[ERR] {message}"));
            if self.console {
                eprintln!("[ERR] {message}");
            } else {
                message_box(message, MB_ICONERROR | MB_OK);
            }
        }
    }

    // ---- registry -------------------------------------------------------------------------

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn reg_create(path: &str) -> Result<RegKey, String> {
        let path_w = wide(path);
        let mut key: HKEY = 0;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path_w.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
                null(),
                &mut key,
                null_mut(),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(RegKey(key))
        } else {
            Err(format!("Không thể mở khóa registry HKCU\\{path} (lỗi {status})"))
        }
    }

    fn reg_open(path: &str, access: REG_SAM_FLAGS) -> Option<RegKey> {
        let path_w = wide(path);
        let mut key: HKEY = 0;
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path_w.as_ptr(), 0, access, &mut key) };
        (status == ERROR_SUCCESS).then(|| RegKey(key))
    }

    fn reg_set_sz(key: &RegKey, name: Option<&str>, value: &str) -> Result<(), String> {
        let name_w = name.map(wide);
        let value_w = wide(value);
        let status = unsafe {
            RegSetValueExW(
                key.0,
                name_w.as_ref().map_or(null(), |n| n.as_ptr()),
                0,
                REG_SZ,
                value_w.as_ptr().cast(),
                (value_w.len() * 2) as u32,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("Không thể ghi registry (lỗi {status})"))
        }
    }

    fn reg_value_exists(key: &RegKey, name: &str) -> bool {
        let name_w = wide(name);
        let mut size = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                null(),
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        status == ERROR_SUCCESS
    }

    fn register_url_scheme(exe: &str) -> Result<(), String> {
        let root = reg_create(URL_SCHEME_KEY)?;
        reg_set_sz(&root, None, "URL:Animora RPC")?;
        reg_set_sz(&root, Some("URL Protocol"), "")?;
        let command = reg_create(URL_COMMAND_KEY)?;
        reg_set_sz(&command, None, &url_handler_command(exe))
    }

    fn unregister_url_scheme() -> Result<(), String> {
        let path_w = wide(URL_SCHEME_KEY);
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path_w.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("Không thể gỡ liên kết animora-rpc:// (lỗi {status})"))
        }
    }

    fn autostart_enabled() -> bool {
        reg_open(RUN_KEY, KEY_QUERY_VALUE).is_some_and(|key| reg_value_exists(&key, RUN_VALUE_NAME))
    }

    fn set_autostart(exe: &str, enabled: bool) -> Result<(), String> {
        if enabled {
            let key = reg_create(RUN_KEY)?;
            return reg_set_sz(&key, Some(RUN_VALUE_NAME), &autostart_command(exe));
        }
        let Some(key) = reg_open(RUN_KEY, KEY_SET_VALUE) else {
            return Ok(());
        };
        let name_w = wide(RUN_VALUE_NAME);
        let status = unsafe { RegDeleteValueW(key.0, name_w.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("Không thể tắt khởi động cùng Windows (lỗi {status})"))
        }
    }

    // ---- processes ------------------------------------------------------------------------

    fn current_exe_string() -> Result<String, String> {
        env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|err| format!("Không xác định được đường dẫn animora_rpc.exe: {err}"))
    }

    fn agent_running() -> bool {
        let name = wide(AGENT_MUTEX_NAME);
        let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if handle == 0 {
            return false;
        }
        unsafe {
            CloseHandle(handle);
        }
        true
    }

    /// Starts `<exe> --background` detached unless an agent already runs.
    /// Returns whether a new agent was started.
    fn ensure_agent_running(exe: &str) -> Result<bool, String> {
        if agent_running() {
            return Ok(false);
        }
        Command::new(exe)
            .arg("--background")
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| true)
            .map_err(|err| format!("Không thể khởi động Animora RPC: {err}"))
    }

    /// Posts WM_CLOSE to the running agent's window and waits briefly for it to exit.
    fn request_agent_quit() -> bool {
        let class = wide(AGENT_WINDOW_CLASS);
        let hwnd = unsafe { FindWindowW(class.as_ptr(), null()) };
        if hwnd == 0 {
            return false;
        }
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        let deadline = Instant::now() + AGENT_EXIT_WAIT;
        while agent_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        true
    }

    fn open_url(url: &str) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            log(&format!("Bỏ qua URL không hợp lệ: {url}"));
            return;
        }
        let verb = wide("open");
        let target = wide(url);
        let result = unsafe {
            ShellExecuteW(0, verb.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL)
        };
        if result <= 32 {
            log(&format!("Không mở được trình duyệt (mã {result}) cho {url}"));
        }
    }

    // ---- entry ----------------------------------------------------------------------------

    pub(super) fn main() -> i32 {
        let cli = match parse_args(env::args().skip(1)) {
            Ok(cli) => cli,
            Err(err) => {
                Reporter::console().error(&err);
                return 1;
            }
        };

        if cli.help {
            if attach_parent_console() {
                print_help();
            } else {
                message_box(&help_text(), MB_ICONINFORMATION | MB_OK);
            }
            return 0;
        }
        if let Some(url) = cli.setup_url.as_deref() {
            return run_setup(url);
        }
        if cli.init {
            return run_init(&cli);
        }
        if cli.install {
            return run_install();
        }
        if cli.uninstall {
            return run_uninstall();
        }
        if cli.quit {
            return run_quit();
        }
        run_agent(cli)
    }

    fn run_init(cli: &CliArgs) -> i32 {
        let reporter = Reporter::console();
        match init_config(cli) {
            Ok((path, has_token)) => {
                reporter.info(&init_report(&path, has_token));
                0
            }
            Err(err) => {
                reporter.error(&err);
                1
            }
        }
    }

    fn run_install() -> i32 {
        let reporter = Reporter::console();
        let exe = match current_exe_string() {
            Ok(exe) => exe,
            Err(err) => {
                reporter.error(&err);
                return 1;
            }
        };
        if let Err(err) = register_url_scheme(&exe).and_then(|()| set_autostart(&exe, true)) {
            reporter.error(&err);
            return 1;
        }
        if let Err(err) = ensure_agent_running(&exe) {
            reporter.error(&err);
            return 1;
        }
        reporter.info(
            "Đã cài đặt Animora RPC: liên kết animora-rpc:// đã được đăng ký, ứng dụng sẽ khởi động cùng Windows và đang chạy ở khay hệ thống.",
        );
        0
    }

    fn run_uninstall() -> i32 {
        let reporter = Reporter::console();
        let mut failed = false;
        for result in [set_autostart("", false), unregister_url_scheme()] {
            if let Err(err) = result {
                reporter.error(&err);
                failed = true;
            }
        }
        request_agent_quit();
        if failed {
            return 1;
        }
        reporter.info(
            "Đã gỡ Animora RPC khỏi khởi động cùng Windows và gỡ liên kết animora-rpc://. Bạn có thể xóa animora_rpc.exe.",
        );
        0
    }

    fn run_quit() -> i32 {
        let reporter = Reporter::console();
        if request_agent_quit() {
            reporter.note("Đã yêu cầu Animora RPC thoát.");
        } else {
            reporter.note("Không có Animora RPC nào đang chạy.");
        }
        0
    }

    fn run_setup(raw: &str) -> i32 {
        let reporter = Reporter::gui();
        log("Nhận liên kết kết nối animora-rpc://setup");

        let request = match parse_setup_url(raw) {
            Ok(request) => request,
            Err(err) => {
                reporter.error(&format!("Liên kết kết nối không hợp lệ: {}.", err.message()));
                return 1;
            }
        };

        let http = build_http_agent();
        let payload = match fetch_presence(&http, &request.server, &request.token) {
            FetchResult::Ok(payload) => payload,
            FetchResult::Unauthorized => {
                reporter.error("Mã kết nối không hợp lệ hoặc đã bị thu hồi.");
                return 1;
            }
            FetchResult::Error(err) => {
                reporter.error(&format!(
                    "Không thể kết nối tới máy chủ {} ({err}). Hãy thử lại sau.",
                    request.host
                ));
                return 1;
            }
        };

        let name = account_display_name(payload.user.as_ref())
            .unwrap_or_else(|| "(không tên)".to_string());
        let question = format!(
            "Kết nối Discord trên máy này với tài khoản Animora “{name}” ({})?",
            request.host
        );
        if message_box(&question, MB_YESNO | MB_ICONQUESTION) != IDYES {
            log("Người dùng đã hủy kết nối tài khoản");
            return 0;
        }

        let path = resolve_config_write_path(None);
        let config = ConfigFile {
            server: Some(request.server.clone()),
            token: Some(request.token.clone()),
            client_id: non_empty_trimmed(payload.discord_client_id.as_deref()),
        };
        if let Err(err) = save_config(&path, &config) {
            reporter.error(&err);
            return 1;
        }
        log(&format!(
            "Đã lưu cấu hình cho tài khoản “{name}” ({}) tại {}",
            request.host,
            path.display()
        ));

        let exe = match current_exe_string() {
            Ok(exe) => exe,
            Err(err) => {
                reporter.error(&err);
                return 1;
            }
        };
        if let Err(err) = register_url_scheme(&exe) {
            log(&format!("[WARN] {err}"));
        }
        if let Err(err) = set_autostart(&exe, true) {
            log(&format!("[WARN] {err}"));
        }
        match ensure_agent_running(&exe) {
            Ok(true) => log("Đã khởi động Animora RPC chạy nền"),
            Ok(false) => log("Animora RPC đang chạy sẽ tự nạp cấu hình mới"),
            Err(err) => {
                reporter.error(&err);
                return 1;
            }
        }

        reporter.info(&format!(
            "Đã kết nối Discord với tài khoản Animora “{name}” ({}).\nAnimora RPC chạy ở khay hệ thống và tự khởi động cùng Windows.",
            request.host
        ));
        0
    }

    // ---- agent state ----------------------------------------------------------------------

    struct Shared {
        status: Mutex<AgentStatus>,
        server: Mutex<String>,
        paused: AtomicBool,
        hwnd: AtomicIsize,
    }

    impl Shared {
        fn status_text(&self) -> String {
            lock(&self.status).text()
        }

        fn server(&self) -> String {
            lock(&self.server).clone()
        }
    }

    enum WorkerCmd {
        Wake,
        Quit,
    }

    struct Ui {
        shared: Arc<Shared>,
        tx: Sender<WorkerCmd>,
        done: Mutex<Option<Receiver<()>>>,
        icon: HICON,
        taskbar_created: u32,
        exe: String,
        quitting: AtomicBool,
    }

    static UI: OnceLock<Ui> = OnceLock::new();

    /// Re-reads the config when the chosen path, its existence or its mtime changes.
    struct ConfigWatch {
        cli_path: Option<PathBuf>,
        path: Option<PathBuf>,
        mtime: Option<SystemTime>,
        exists: bool,
        file: Result<ConfigFile, String>,
    }

    impl ConfigWatch {
        fn new(cli_path: Option<PathBuf>) -> Self {
            Self {
                cli_path,
                path: None,
                mtime: None,
                exists: false,
                file: Ok(ConfigFile::default()),
            }
        }

        fn refresh(&mut self) -> bool {
            let path = resolve_config_path(self.cli_path.as_deref());
            let meta = fs::metadata(&path).ok();
            let exists = meta.is_some();
            let mtime = meta.and_then(|m| m.modified().ok());
            if self.path.as_ref() == Some(&path) && self.mtime == mtime && self.exists == exists {
                return false;
            }
            self.file = load_config(&path, false);
            self.path = Some(path);
            self.mtime = mtime;
            self.exists = exists;
            true
        }
    }

    struct Worker {
        shared: Arc<Shared>,
        cli: CliArgs,
        env_token: Option<String>,
        env_client_id: Option<String>,
        http: ureq::Agent,
        interval: Duration,
        watch: ConfigWatch,
        settings: Option<Settings>,
        ipc: Option<DiscordIpc>,
        ipc_client_id: Option<String>,
        last_rendered: Option<RenderedState>,
        auth_failed: Option<(String, Instant)>,
        logged_user: bool,
    }

    impl Worker {
        fn new(shared: Arc<Shared>, cli: CliArgs) -> Self {
            let interval = Duration::from_secs(
                cli.interval
                    .unwrap_or(DEFAULT_INTERVAL_SECS)
                    .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS),
            );
            Self {
                shared,
                watch: ConfigWatch::new(cli.config.clone()),
                cli,
                env_token: env::var("ANIMORA_RPC_TOKEN").ok(),
                env_client_id: env::var("DISCORD_CLIENT_ID").ok(),
                http: build_http_agent(),
                interval,
                settings: None,
                ipc: None,
                ipc_client_id: None,
                last_rendered: None,
                auth_failed: None,
                logged_user: false,
            }
        }

        fn status_is(&self, status: &AgentStatus) -> bool {
            *lock(&self.shared.status) == *status
        }

        fn set_status(&self, status: AgentStatus) {
            let changed = {
                let mut current = lock(&self.shared.status);
                if *current == status {
                    false
                } else {
                    *current = status.clone();
                    true
                }
            };
            if changed {
                log(&format!("Trạng thái: {}", status.text()));
                let hwnd = self.shared.hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        PostMessageW(hwnd, WM_STATUS, 0, 0);
                    }
                }
            }
        }

        fn drop_ipc(&mut self) {
            self.ipc = None;
            self.ipc_client_id = None;
        }

        fn clear_activity(&mut self) {
            if self.last_rendered.take().is_none() {
                return;
            }
            if let Some(conn) = self.ipc.as_mut() {
                if conn.set_activity(None).is_ok() {
                    log("Đã xóa trạng thái trên Discord");
                } else {
                    self.drop_ipc();
                }
            }
        }

        fn reload_config(&mut self) {
            if !self.watch.refresh() && self.settings.is_some() {
                return;
            }
            if let Err(err) = &self.watch.file {
                log(&format!("[ERR] {err}"));
            }
            let file = self.watch.file.clone().unwrap_or_default();
            let next = resolve_settings(
                &self.cli,
                &file,
                self.env_token.as_deref(),
                self.env_client_id.as_deref(),
            );
            if self.settings.as_ref() == Some(&next) {
                return;
            }
            if let Some(path) = &self.watch.path {
                log(&format!(
                    "Đã nạp cấu hình {} (máy chủ {})",
                    path.display(),
                    next.server
                ));
            }
            let account_changed = self
                .settings
                .as_ref()
                .map_or(true, |prev| prev.token != next.token || prev.server != next.server);
            if account_changed {
                self.auth_failed = None;
                self.logged_user = false;
            }
            *lock(&self.shared.server) = next.server.clone();
            self.settings = Some(next);
        }

        /// One poll cycle. Returns how long to wait before the next one.
        fn poll(&mut self) -> Duration {
            self.reload_config();
            let Some(settings) = self.settings.clone() else {
                return self.interval;
            };

            if self.shared.paused.load(Ordering::SeqCst) {
                self.clear_activity();
                self.set_status(AgentStatus::Hidden);
                return self.interval;
            }

            let Some(token) = settings.token.clone() else {
                self.clear_activity();
                self.set_status(AgentStatus::NotConnected);
                return self.interval;
            };

            if let Some((bad_token, at)) = &self.auth_failed {
                if *bad_token == token && at.elapsed() < Duration::from_secs(AUTH_ERROR_BACKOFF_SECS) {
                    return self.interval;
                }
            }

            match fetch_presence(&self.http, &settings.server, &token) {
                FetchResult::Unauthorized => {
                    if !self.status_is(&AgentStatus::InvalidToken) {
                        log("[ERR] Mã kết nối không hợp lệ hoặc đã bị thu hồi");
                    }
                    self.auth_failed = Some((token, Instant::now()));
                    self.clear_activity();
                    self.set_status(AgentStatus::InvalidToken);
                }
                FetchResult::Error(err) => {
                    if !self.status_is(&AgentStatus::ServerUnreachable) {
                        log(&format!("[WARN] Không thể lấy trạng thái từ máy chủ: {err}"));
                    }
                    self.set_status(AgentStatus::ServerUnreachable);
                }
                FetchResult::Ok(payload) => {
                    self.auth_failed = None;
                    // The user may have paused while the request was in flight.
                    if self.shared.paused.load(Ordering::SeqCst) {
                        self.clear_activity();
                        self.set_status(AgentStatus::Hidden);
                    } else {
                        self.apply(&settings, payload);
                    }
                }
            }
            self.interval
        }

        fn apply(&mut self, settings: &Settings, payload: PresencePayload) {
            if !self.logged_user {
                if let Some(name) = account_display_name(payload.user.as_ref()) {
                    log(&format!("Tài khoản Animora: {name}"));
                }
                self.logged_user = true;
            }

            let client_id = settings
                .client_id
                .clone()
                .or_else(|| non_empty_trimmed(payload.discord_client_id.as_deref()));
            let Some(client_id) = client_id else {
                if !self.status_is(&AgentStatus::ServerUnreachable) {
                    log("[WARN] Máy chủ chưa cấu hình Discord Client ID");
                }
                self.set_status(AgentStatus::ServerUnreachable);
                return;
            };

            if self.ipc.is_some() && self.ipc_client_id.as_deref() != Some(client_id.as_str()) {
                log("Discord Client ID thay đổi, kết nối lại Discord");
                self.clear_activity();
                self.drop_ipc();
            }

            if self.ipc.is_none() {
                match DiscordIpc::connect(&client_id) {
                    Ok(conn) => {
                        log("Đã kết nối Discord IPC");
                        self.ipc = Some(conn);
                        self.ipc_client_id = Some(client_id.clone());
                        self.last_rendered = None;
                    }
                    Err(err) => {
                        if !self.status_is(&AgentStatus::DiscordClosed) {
                            log(&format!("Discord IPC chưa sẵn sàng: {err}"));
                        }
                        self.last_rendered = None;
                        self.set_status(AgentStatus::DiscordClosed);
                        return;
                    }
                }
            }

            let now_ms = unix_now_ms();
            let now_sec = now_ms / 1000;
            let effective = payload
                .presence
                .as_ref()
                .map(|p| effective_presence(p, now_sec));
            let next_state = effective
                .as_ref()
                .map(|p| RenderedState::from_presence(p, now_sec));

            if should_update(self.last_rendered.as_ref(), next_state.as_ref(), now_sec) {
                let activity = effective
                    .as_ref()
                    .map(|p| build_activity(&settings.server, p, now_ms));
                let mut result = match self.ipc.as_mut() {
                    Some(conn) => conn.set_activity(activity.as_ref()),
                    None => Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Discord IPC not connected",
                    )),
                };
                if result.is_err() {
                    self.drop_ipc();
                    result = match DiscordIpc::connect(&client_id) {
                        Ok(mut conn) => {
                            let retry = conn.set_activity(activity.as_ref());
                            if retry.is_ok() {
                                log("Đã kết nối lại Discord IPC");
                                self.ipc = Some(conn);
                                self.ipc_client_id = Some(client_id.clone());
                            }
                            retry
                        }
                        Err(err) => Err(err),
                    };
                }

                match result {
                    Ok(()) => {
                        if let (Some(p), Some(next)) = (&effective, &next_state) {
                            let changed = self.last_rendered.as_ref().map_or(true, |prev| {
                                prev.film_id != next.film_id
                                    || prev.episode_slug != next.episode_slug
                                    || prev.playing != next.playing
                            });
                            if changed {
                                log(&format_watch_log(p));
                            }
                        } else if self.last_rendered.is_some() {
                            log("[IDLE] Đã xóa trạng thái trên Discord");
                        }
                        self.last_rendered = next_state;
                    }
                    Err(err) => {
                        if !self.status_is(&AgentStatus::DiscordClosed) {
                            log(&format!("Mất kết nối Discord IPC: {err}"));
                        }
                        self.last_rendered = None;
                        self.set_status(AgentStatus::DiscordClosed);
                        return;
                    }
                }
            }

            self.set_status(AgentStatus::for_presence(effective.as_ref()));
        }

        fn run(mut self, rx: Receiver<WorkerCmd>, done: Sender<()>) {
            'outer: loop {
                let wait = self.poll();
                match rx.recv_timeout(wait) {
                    Ok(WorkerCmd::Wake) | Err(RecvTimeoutError::Timeout) => {}
                    Ok(WorkerCmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                }
                // Coalesce queued wake-ups into a single poll.
                loop {
                    match rx.try_recv() {
                        Ok(WorkerCmd::Wake) => {}
                        Ok(WorkerCmd::Quit) | Err(TryRecvError::Disconnected) => break 'outer,
                        Err(TryRecvError::Empty) => break,
                    }
                }
            }
            self.clear_activity();
            let _ = done.send(());
        }
    }

    // ---- tray icon ------------------------------------------------------------------------

    fn point_in_triangle(p: (f32, f32), t: [(f32, f32); 3]) -> bool {
        let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| {
            (a.0 - c.0) * (b.1 - c.1) - (b.0 - c.0) * (a.1 - c.1)
        };
        let d1 = edge(p, t[0], t[1]);
        let d2 = edge(p, t[1], t[2]);
        let d3 = edge(p, t[2], t[0]);
        let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
        let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
        !(has_neg && has_pos)
    }

    /// Accent circle with a dark play triangle, 4x4 supersampled.
    /// Returns (BGRA top-down colour bits, 1-bpp AND mask).
    fn render_icon(size: usize) -> (Vec<u8>, Vec<u8>) {
        const SAMPLES: usize = 4;
        let (ar, ag, ab) = ICON_ACCENT;
        let s = size as f32;
        let center = s / 2.0;
        let radius = s / 2.0 - 0.5;
        let triangle = [(s * 0.39, s * 0.28), (s * 0.39, s * 0.72), (s * 0.75, s * 0.5)];
        let row_bytes = size.div_ceil(32) * 4;
        let mut color = vec![0u8; size * size * 4];
        let mut mask = vec![0u8; row_bytes * size];

        for y in 0..size {
            for x in 0..size {
                let (mut n, mut r, mut g, mut b) = (0u32, 0u32, 0u32, 0u32);
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                        let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                        let (dx, dy) = (px - center, py - center);
                        if dx * dx + dy * dy > radius * radius {
                            continue;
                        }
                        n += 1;
                        if point_in_triangle((px, py), triangle) {
                            r += ICON_GLYPH.0;
                            g += ICON_GLYPH.1;
                            b += ICON_GLYPH.2;
                        } else {
                            r += ar;
                            g += ag;
                            b += ab;
                        }
                    }
                }
                if n == 0 {
                    mask[y * row_bytes + x / 8] |= 0x80 >> (x % 8);
                    continue;
                }
                let i = (y * size + x) * 4;
                color[i] = (b / n) as u8;
                color[i + 1] = (g / n) as u8;
                color[i + 2] = (r / n) as u8;
                color[i + 3] = (n * 255 / (SAMPLES * SAMPLES) as u32) as u8;
            }
        }
        (color, mask)
    }

    /// Returns the tray icon and whether we own (must destroy) it.
    fn create_icon() -> (HICON, bool) {
        let (color, mask) = render_icon(ICON_SIZE);
        let icon = unsafe {
            CreateIcon(
                GetModuleHandleW(null()),
                ICON_SIZE as i32,
                ICON_SIZE as i32,
                1,
                32,
                mask.as_ptr(),
                color.as_ptr(),
            )
        };
        if icon != 0 {
            return (icon, true);
        }
        log("[WARN] Không tạo được biểu tượng, dùng biểu tượng mặc định");
        (unsafe { LoadIconW(0, IDI_APPLICATION) }, false)
    }

    fn tray_notify(ui: &Ui, hwnd: HWND, message: NOTIFY_ICON_MESSAGE) -> bool {
        // SAFETY: NOTIFYICONDATAW is a plain C struct; all-zero is a valid initial value.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ICON_ID;
        if message != NIM_DELETE {
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = WM_TRAY;
            data.hIcon = ui.icon;
            let tip = tray_tooltip(&ui.shared.status_text());
            for (slot, unit) in data
                .szTip
                .iter_mut()
                .zip(tip.encode_utf16().take(TOOLTIP_MAX_UNITS))
            {
                *slot = unit;
            }
        }
        unsafe { Shell_NotifyIconW(message, &data) != 0 }
    }

    fn append_menu(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
        let text = wide(text);
        unsafe {
            AppendMenuW(menu, flags, id, text.as_ptr());
        }
    }

    fn show_menu(ui: &Ui, hwnd: HWND) {
        let menu = unsafe { CreatePopupMenu() };
        if menu == 0 {
            return;
        }
        let paused = ui.shared.paused.load(Ordering::SeqCst);
        let autostart = autostart_enabled();
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };

        append_menu(
            menu,
            MF_STRING | MF_GRAYED,
            ID_STATUS,
            &truncate_utf8(&ui.shared.status_text(), 80).replace('&', "&&"),
        );
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
        append_menu(menu, MF_STRING, ID_OPEN, "Mở Animora");
        append_menu(menu, MF_STRING, ID_ACCOUNT, "Trang tài khoản");
        append_menu(menu, MF_STRING | check(paused), ID_PAUSE, "Ẩn trạng thái trên Discord");
        append_menu(menu, MF_STRING | check(autostart), ID_AUTOSTART, "Khởi động cùng Windows");
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
        append_menu(menu, MF_STRING, ID_EXIT, "Thoát");

        let mut cursor = POINT { x: 0, y: 0 };
        let command = unsafe {
            GetCursorPos(&mut cursor);
            SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                cursor.x,
                cursor.y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            command
        };

        match command as usize {
            ID_OPEN => open_url(&format!("{}/", ui.shared.server())),
            ID_ACCOUNT => open_url(&format!("{}{ACCOUNT_SECTION_PATH}", ui.shared.server())),
            ID_PAUSE => {
                let now_paused = !paused;
                ui.shared.paused.store(now_paused, Ordering::SeqCst);
                log(if now_paused {
                    "Người dùng ẩn trạng thái trên Discord"
                } else {
                    "Người dùng bật lại trạng thái trên Discord"
                });
                let _ = ui.tx.send(WorkerCmd::Wake);
            }
            ID_AUTOSTART => {
                if let Err(err) = set_autostart(&ui.exe, !autostart) {
                    Reporter::gui().error(&err);
                } else {
                    log(if autostart {
                        "Đã tắt khởi động cùng Windows"
                    } else {
                        "Đã bật khởi động cùng Windows"
                    });
                }
            }
            ID_EXIT => unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            },
            _ => {}
        }
    }

    fn shutdown(ui: &Ui, hwnd: HWND) {
        if ui.quitting.swap(true, Ordering::SeqCst) {
            return;
        }
        log("Đang thoát Animora RPC");
        let _ = ui.tx.send(WorkerCmd::Quit);
        if let Some(done) = lock(&ui.done).take() {
            if done.recv_timeout(SHUTDOWN_CLEAR_TIMEOUT).is_err() {
                log("[WARN] Hết thời gian chờ xóa trạng thái Discord");
            }
        }
        tray_notify(ui, hwnd, NIM_DELETE);
        unsafe {
            DestroyWindow(hwnd);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let Some(ui) = UI.get() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        match msg {
            WM_TRAY => {
                match (lparam as u32) & 0xFFFF {
                    WM_LBUTTONUP => open_url(&format!("{}/", ui.shared.server())),
                    WM_RBUTTONUP => show_menu(ui, hwnd),
                    _ => {}
                }
                0
            }
            WM_STATUS => {
                if !ui.quitting.load(Ordering::SeqCst) && !tray_notify(ui, hwnd, NIM_MODIFY) {
                    tray_notify(ui, hwnd, NIM_ADD);
                }
                0
            }
            WM_CLOSE => {
                shutdown(ui, hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ if ui.taskbar_created != 0 && msg == ui.taskbar_created => {
                tray_notify(ui, hwnd, NIM_ADD);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn create_agent_window(icon: HICON) -> Result<HWND, String> {
        let class = wide(AGENT_WINDOW_CLASS);
        let title = wide(APP_TITLE);
        unsafe {
            let instance = GetModuleHandleW(null());
            let window_class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: icon,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: null(),
                lpszClassName: class.as_ptr(),
            };
            if RegisterClassW(&window_class) == 0 {
                return Err(format!(
                    "Không thể đăng ký cửa sổ ẩn (lỗi {})",
                    GetLastError()
                ));
            }
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                0,
                0,
                instance,
                null(),
            );
            if hwnd == 0 {
                return Err(format!("Không thể tạo cửa sổ ẩn (lỗi {})", GetLastError()));
            }
            Ok(hwnd)
        }
    }

    fn run_agent(cli: CliArgs) -> i32 {
        let mutex_name = wide(AGENT_MUTEX_NAME);
        // The handle is intentionally kept open for the whole process lifetime.
        let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
        if mutex != 0 && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return 0;
        }
        if mutex == 0 {
            log("[WARN] Không tạo được mutex đơn phiên bản");
        }

        let reporter = Reporter::gui();
        log(if cli.background {
            "Animora RPC khởi động (--background)"
        } else {
            "Animora RPC khởi động"
        });
        let exe = match current_exe_string() {
            Ok(exe) => exe,
            Err(err) => {
                reporter.error(&err);
                return 1;
            }
        };
        if let Err(err) = register_url_scheme(&exe) {
            log(&format!("[WARN] {err}"));
        }
        // Keep an existing autostart entry pointing at this exe if it was moved.
        if autostart_enabled() {
            if let Err(err) = set_autostart(&exe, true) {
                log(&format!("[WARN] {err}"));
            }
        }

        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        }

        let mut watch = ConfigWatch::new(cli.config.clone());
        watch.refresh();
        let initial = resolve_settings(
            &cli,
            &watch.file.clone().unwrap_or_default(),
            env::var("ANIMORA_RPC_TOKEN").ok().as_deref(),
            env::var("DISCORD_CLIENT_ID").ok().as_deref(),
        );
        let configured = initial.token.is_some();

        let shared = Arc::new(Shared {
            status: Mutex::new(if configured {
                AgentStatus::Starting
            } else {
                AgentStatus::NotConnected
            }),
            server: Mutex::new(initial.server.clone()),
            paused: AtomicBool::new(false),
            hwnd: AtomicIsize::new(0),
        });

        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let (icon, owns_icon) = create_icon();
        let taskbar_created = {
            let name = wide("TaskbarCreated");
            unsafe { RegisterWindowMessageW(name.as_ptr()) }
        };
        let ui = UI.get_or_init(|| Ui {
            shared: Arc::clone(&shared),
            tx,
            done: Mutex::new(Some(done_rx)),
            icon,
            taskbar_created,
            exe,
            quitting: AtomicBool::new(false),
        });

        let hwnd = match create_agent_window(icon) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                reporter.error(&err);
                return 1;
            }
        };
        shared.hwnd.store(hwnd, Ordering::SeqCst);
        if !tray_notify(ui, hwnd, NIM_ADD) {
            log("[WARN] Chưa thêm được biểu tượng khay, sẽ thử lại khi thanh tác vụ sẵn sàng");
        }

        if !configured {
            log("Chưa có cấu hình tài khoản, mở trang tài khoản để kết nối");
            open_url(&format!("{}{ACCOUNT_SECTION_PATH}", initial.server));
        }

        let worker = Worker::new(Arc::clone(&shared), cli);
        if let Err(err) = thread::Builder::new()
            .name("animora-rpc-worker".to_string())
            .spawn(move || worker.run(rx, done_tx))
        {
            reporter.error(&format!("Không thể khởi chạy luồng nền: {err}"));
            tray_notify(ui, hwnd, NIM_DELETE);
            return 1;
        }

        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if owns_icon {
                DestroyIcon(icon);
            }
        }
        log("Animora RPC đã thoát");
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_presence(playing: bool) -> WatchingPresence {
        WatchingPresence {
            film_id: "black-clover-2nd-season-a6073".to_string(),
            film_title: "Black Clover 2nd Season".to_string(),
            film_poster: "/data/poster/black-clover.jpg".to_string(),
            episode_slug: "tap-01-115975".to_string(),
            episode_name: "Tập 01".to_string(),
            position: 312.0,
            duration: 1430.0,
            playing,
            updated_at: 1_764_000_000,
        }
    }

    #[test]
    fn frame_encode_decode_roundtrip() {
        let payload = json!({ "v": 1, "client_id": "123456789012345678" });
        let bytes = encode_frame(OP_HANDSHAKE, &payload);
        assert!(bytes.len() > 8);

        let mut header = [0u8; 8];
        header.copy_from_slice(&bytes[..8]);
        let (opcode, len) = decode_frame_header(header);
        assert_eq!(opcode, OP_HANDSHAKE);
        assert_eq!(len, bytes.len() - 8);

        let decoded: Value = serde_json::from_slice(&bytes[8..]).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn format_clock_handles_common_and_edge_values() {
        assert_eq!(format_clock(0.0), "00:00");
        assert_eq!(format_clock(-12.5), "00:00");
        assert_eq!(format_clock(f64::NAN), "00:00");
        assert_eq!(format_clock(f64::INFINITY), "00:00");
        assert_eq!(format_clock(312.0), "05:12");
        assert_eq!(format_clock(3665.0), "1:01:05");
    }

    #[test]
    fn truncate_utf8_preserves_vietnamese_char_boundaries() {
        let text = "Thanh Gươm Diệt Quỷ: Chuyến Tàu Vô Tận";
        assert_eq!(truncate_utf8(text, 128), text);

        let short = truncate_utf8(text, 12);
        assert_eq!(short.chars().count(), 12);
        assert!(short.ends_with('…'));
        assert_eq!(short, "Thanh Gươm …");

        assert_eq!(truncate_utf8("Ngọc", 1), "…");
        assert_eq!(truncate_utf8("Ngọc", 0), "");
    }

    #[test]
    fn resolve_poster_url_handles_absolute_relative_and_invalid() {
        assert_eq!(
            resolve_poster_url("https://phim.lvn123.site/", "https://cdn.example.com/a.jpg"),
            Some("https://cdn.example.com/a.jpg".to_string())
        );
        assert_eq!(
            resolve_poster_url("https://phim.lvn123.site/", "/data/poster/p1.webp"),
            Some("https://phim.lvn123.site/data/poster/p1.webp".to_string())
        );
        assert_eq!(resolve_poster_url("https://phim.lvn123.site", ""), None);
        assert_eq!(
            resolve_poster_url("https://phim.lvn123.site", "data/poster/no-slash.jpg"),
            None
        );
    }

    #[test]
    fn build_activity_playing_includes_watching_type_timestamps_assets_and_buttons() {
        let p = sample_presence(true);
        let now_ms = 1_764_000_500_000;
        let act = build_activity("https://phim.lvn123.site/", &p, now_ms);

        assert_eq!(act["type"], json!(3));
        assert_eq!(act["details"], json!("Black Clover 2nd Season"));
        assert_eq!(act["state"], json!("Tập 01 • 05:12 / 23:50"));
        assert_eq!(act["timestamps"]["start"], json!(1_764_000_500 - 312));
        assert_eq!(
            act["timestamps"]["end"],
            json!(1_764_000_500 - 312 + 1430)
        );
        assert_eq!(
            act["assets"]["large_image"],
            json!("https://phim.lvn123.site/data/poster/black-clover.jpg")
        );
        assert_eq!(act["assets"]["large_text"], json!("Black Clover 2nd Season"));
        assert_eq!(
            act["buttons"][0]["label"],
            json!("Xem trên Animora")
        );
        assert_eq!(
            act["buttons"][0]["url"],
            json!("https://phim.lvn123.site/phim/black-clover-2nd-season-a6073/tap-01-115975")
        );
    }

    #[test]
    fn build_activity_paused_omits_timestamps_and_marks_paused() {
        let p = sample_presence(false);
        let act = build_activity("https://phim.lvn123.site", &p, 1_764_000_500_000);

        assert_eq!(act["type"], json!(3));
        assert!(act.get("timestamps").is_none());
        let state = act["state"].as_str().unwrap();
        assert!(state.contains("Tạm dừng"));
        assert_eq!(state, "Tập 01 • Tạm dừng (05:12 / 23:50)");
    }

    #[test]
    fn should_update_suppresses_steady_polls_and_fires_on_seek_pause_or_heartbeat() {
        let base = sample_presence(true);
        let prev = RenderedState::from_presence(&base, 1_000);

        // Idle -> Idle does not update
        assert!(!should_update(None, None, 1_005));
        // Idle -> Active and Active -> Idle always update
        assert!(should_update(None, Some(&prev), 1_000));
        assert!(should_update(Some(&prev), None, 1_005));

        // 5s later with natural playback (+5s): suppressed
        let mut steady = base.clone();
        steady.position = 317.0;
        let next_steady = RenderedState::from_presence(&steady, 1_005);
        assert!(!should_update(Some(&prev), Some(&next_steady), 1_005));

        // 5s later with small drift (+1.5s): suppressed
        let mut slight_drift = base.clone();
        slight_drift.position = 318.5;
        let next_slight = RenderedState::from_presence(&slight_drift, 1_005);
        assert!(!should_update(Some(&prev), Some(&next_slight), 1_005));

        // 5s later with seek drift >= 4s: fires
        let mut seeked = base.clone();
        seeked.position = 321.5;
        let next_seeked = RenderedState::from_presence(&seeked, 1_005);
        assert!(should_update(Some(&prev), Some(&next_seeked), 1_005));

        // Pause / resume transition: fires
        let mut paused = base.clone();
        paused.playing = false;
        paused.position = 317.0;
        let next_paused = RenderedState::from_presence(&paused, 1_005);
        assert!(should_update(Some(&prev), Some(&next_paused), 1_005));

        // 45s heartbeat refresh even with exact expected position: fires
        let mut heartbeat = base.clone();
        heartbeat.position = 357.0;
        let next_hb = RenderedState::from_presence(&heartbeat, 1_045);
        assert!(should_update(Some(&prev), Some(&next_hb), 1_045));
    }

    #[test]
    fn effective_presence_projects_playing_position_without_exceeding_duration() {
        let p = sample_presence(true);
        let projected = effective_presence(&p, 1_764_000_010);
        assert!((projected.position - 322.0).abs() < 1e-6);

        let paused = sample_presence(false);
        let projected_paused = effective_presence(&paused, 1_764_000_010);
        assert!((projected_paused.position - 312.0).abs() < 1e-6);
    }

    #[test]
    fn parse_args_clamps_interval_and_handles_flags() {
        let parsed = parse_args([
            "--server",
            "https://example.com",
            "--token=avs_rpc_abc",
            "--client-id",
            "999888777",
            "--interval",
            "1",
            "--init",
        ])
        .unwrap();
        assert_eq!(parsed.server.as_deref(), Some("https://example.com"));
        assert_eq!(parsed.token.as_deref(), Some("avs_rpc_abc"));
        assert_eq!(parsed.client_id.as_deref(), Some("999888777"));
        assert_eq!(parsed.interval, Some(MIN_INTERVAL_SECS));
        assert!(parsed.init);
        assert!(!parsed.help);
    }

    #[test]
    fn parse_args_detects_setup_url_and_desktop_modes() {
        let url = "animora-rpc://setup?server=https%3A%2F%2Fphim.lvn123.site&token=x";
        let parsed = parse_args([url]).unwrap();
        assert_eq!(parsed.setup_url.as_deref(), Some(url));
        assert!(parse_args([url, "--background"]).is_err());

        let parsed = parse_args(["--background"]).unwrap();
        assert!(parsed.background && !parsed.install && parsed.setup_url.is_none());
        assert!(parse_args(["--install"]).unwrap().install);
        assert!(parse_args(["--uninstall"]).unwrap().uninstall);
        assert!(parse_args(["--quit"]).unwrap().quit);
        assert!(parse_args(["--install", "--uninstall"]).is_err());
        assert!(parse_args(["--init", "--quit"]).is_err());
    }

    fn valid_token() -> String {
        format!("avs_rpc_{}xyz", "Ab9_-".repeat(8))
    }

    fn setup_url(server: &str, token: &str) -> String {
        format!("animora-rpc://setup?server={server}&token={token}")
    }

    #[test]
    fn setup_url_accepts_valid_links() {
        let token = valid_token();
        assert_eq!(token.len(), RPC_TOKEN_PREFIX.len() + RPC_TOKEN_BODY_LEN);

        let req = parse_setup_url(&setup_url("https%3A%2F%2Fphim.lvn123.site", &token)).unwrap();
        assert_eq!(
            req,
            SetupRequest {
                server: "https://phim.lvn123.site".to_string(),
                host: "phim.lvn123.site".to_string(),
                token: token.clone(),
            }
        );

        // Trailing slash on the origin, trailing slash on the target, mixed-case scheme/host.
        let req = parse_setup_url(&format!(
            "Animora-RPC://setup/?token={token}&server=HTTPS%3A%2F%2FPhim.LVN123.site%2F"
        ))
        .unwrap();
        assert_eq!(req.server, "https://phim.lvn123.site");

        // Explicit port, unknown params ignored, fragment on the link ignored.
        let req = parse_setup_url(&format!(
            "{}&utm=x#frag",
            setup_url("https%3A%2F%2Flocalhost%3A8443", &token)
        ))
        .unwrap();
        assert_eq!(req.server, "https://localhost:8443");
        assert_eq!(req.host, "localhost:8443");
    }

    #[test]
    fn setup_url_rejects_wrong_scheme_and_target() {
        let token = valid_token();
        let origin = "https%3A%2F%2Fphim.lvn123.site";
        assert_eq!(
            parse_setup_url(&format!("https://setup?server={origin}&token={token}")),
            Err(SetupUrlError::Scheme)
        );
        assert_eq!(
            parse_setup_url(&format!("animora:setup?server={origin}&token={token}")),
            Err(SetupUrlError::Scheme)
        );
        assert_eq!(
            parse_setup_url(&format!("animora-rpc://login?server={origin}&token={token}")),
            Err(SetupUrlError::Target)
        );
        assert_eq!(
            parse_setup_url(&format!("animora-rpc:setup?server={origin}&token={token}")),
            Err(SetupUrlError::Target)
        );
        assert_eq!(
            parse_setup_url(&format!("animora-rpc://setup/x?server={origin}&token={token}")),
            Err(SetupUrlError::Target)
        );
    }

    #[test]
    fn setup_url_rejects_bad_servers() {
        let token = valid_token();
        let cases = [
            ("http%3A%2F%2Fphim.lvn123.site", SetupUrlError::ServerNotHttps),
            ("phim.lvn123.site", SetupUrlError::ServerNotHttps),
            ("javascript%3Aalert(1)", SetupUrlError::ServerNotHttps),
            ("https%3A%2F%2Fuser%40phim.lvn123.site", SetupUrlError::ServerUserinfo),
            ("https%3A%2F%2Fuser%3Apass%40phim.lvn123.site", SetupUrlError::ServerUserinfo),
            ("https%3A%2F%2Fphim.lvn123.site%2Fapi", SetupUrlError::ServerPath),
            ("https%3A%2F%2Fphim.lvn123.site%2F%2F", SetupUrlError::ServerPath),
            ("https%3A%2F%2Fphim.lvn123.site%3Fa%3D1", SetupUrlError::ServerQueryOrFragment),
            ("https%3A%2F%2Fphim.lvn123.site%2F%3Fa", SetupUrlError::ServerQueryOrFragment),
            ("https%3A%2F%2Fphim.lvn123.site%23x", SetupUrlError::ServerQueryOrFragment),
            ("https%3A%2F%2F", SetupUrlError::ServerHost),
            ("https%3A%2F%2Fbad_host.com", SetupUrlError::ServerHost),
            ("https%3A%2F%2Fphim..site", SetupUrlError::ServerHost),
            ("https%3A%2F%2Fphim.site%3A", SetupUrlError::ServerHost),
            ("https%3A%2F%2Fphim.site%3A70000", SetupUrlError::ServerHost),
            ("https%3A%2F%2F%5B%3A%3A1%5D", SetupUrlError::ServerHost),
        ];
        for (server, expected) in cases {
            assert_eq!(
                parse_setup_url(&setup_url(server, &token)),
                Err(expected),
                "server={server}"
            );
        }
    }

    #[test]
    fn setup_url_rejects_bad_tokens() {
        let origin = "https%3A%2F%2Fphim.lvn123.site";
        let valid = valid_token();
        let cases = [
            valid[..valid.len() - 1].to_string(),
            format!("{valid}a"),
            valid.replacen("avs_rpc_", "avs_api_", 1),
            valid.replacen("avs_rpc_", "AVS_RPC_", 1),
            format!("avs_rpc_{}+=", "a".repeat(41)),
            format!("avs_rpc_{}%20", "a".repeat(42)),
            String::new(),
        ];
        for token in cases {
            assert_eq!(
                parse_setup_url(&setup_url(origin, &token)),
                Err(SetupUrlError::Token),
                "token={token}"
            );
        }
    }

    #[test]
    fn setup_url_rejects_missing_duplicate_and_bad_encoding() {
        let origin = "https%3A%2F%2Fphim.lvn123.site";
        let token = valid_token();
        assert_eq!(
            parse_setup_url(&format!("animora-rpc://setup?token={token}")),
            Err(SetupUrlError::MissingServer)
        );
        assert_eq!(
            parse_setup_url(&format!("animora-rpc://setup?server={origin}")),
            Err(SetupUrlError::MissingToken)
        );
        assert_eq!(
            parse_setup_url("animora-rpc://setup"),
            Err(SetupUrlError::MissingServer)
        );
        assert_eq!(
            parse_setup_url(&format!(
                "{}&server={origin}",
                setup_url(origin, &token)
            )),
            Err(SetupUrlError::DuplicateParam)
        );
        assert_eq!(
            parse_setup_url(&setup_url("https%3A%2F%2Fphim%ZZ", &token)),
            Err(SetupUrlError::Encoding)
        );
        assert_eq!(
            parse_setup_url(&setup_url("https%3A%2F%2Fphim%C3", &token)),
            Err(SetupUrlError::Encoding)
        );
    }

    #[test]
    fn config_path_precedence_prefers_cli_then_appdata_then_legacy() {
        let appdata = Path::new("C:/Users/u/AppData/Roaming");
        let exe_dir = Path::new("C:/Tools/Animora");
        let cli = Path::new("D:/custom.json");
        let primary = appdata.join("Animora").join("animora-rpc.json");
        let legacy = exe_dir.join("animora-rpc.json");

        let all = |_: &Path| true;
        let none = |_: &Path| false;
        let only_legacy = |p: &Path| p == legacy.as_path();

        assert_eq!(
            choose_config_path(Some(cli), Some(appdata), Some(exe_dir), all),
            cli
        );
        assert_eq!(
            choose_config_path(None, Some(appdata), Some(exe_dir), all),
            primary
        );
        assert_eq!(
            choose_config_path(None, Some(appdata), Some(exe_dir), only_legacy),
            legacy
        );
        assert_eq!(
            choose_config_path(None, Some(appdata), Some(exe_dir), none),
            primary
        );
        assert_eq!(choose_config_path(None, None, Some(exe_dir), none), legacy);

        assert_eq!(
            choose_config_write_path(Some(cli), Some(appdata), Some(exe_dir)),
            cli
        );
        assert_eq!(
            choose_config_write_path(None, Some(appdata), Some(exe_dir)),
            primary
        );
        assert_eq!(choose_config_write_path(None, None, Some(exe_dir)), legacy);
    }

    #[test]
    fn registry_commands_quote_exe_paths_with_spaces() {
        let exe = "C:\\Program Files\\x\\animora_rpc.exe";
        assert_eq!(
            url_handler_command(exe),
            "\"C:\\Program Files\\x\\animora_rpc.exe\" \"%1\""
        );
        assert_eq!(
            autostart_command(exe),
            "\"C:\\Program Files\\x\\animora_rpc.exe\" --background"
        );
    }

    #[test]
    fn tray_tooltip_truncates_on_utf16_boundary() {
        let short = tray_tooltip(&AgentStatus::Idle.text());
        assert_eq!(short, "Animora RPC – Chờ bạn mở phim");

        let long_status = AgentStatus::Watching {
            title: "Thanh Gươm Diệt Quỷ: Đại Trụ Đặc Huấn – Phần Cuối Cùng Của Những Người Đồng Hành"
                .repeat(2),
            episode: "Tập 12".to_string(),
        }
        .text();
        let tip = tray_tooltip(&long_status);
        assert_eq!(tip.encode_utf16().count(), TOOLTIP_MAX_UNITS);
        assert!(tip.ends_with('…'));
        let full = format!("Animora RPC – {long_status}");
        assert!(full.starts_with(tip.trim_end_matches('…')));

        // "Animora RPC – " is 14 units; 111 more puts a surrogate pair across the 126-unit budget.
        let tricky = format!("{}😀 tail", "a".repeat(111));
        let tip = tray_tooltip(&tricky);
        assert!(!tip.contains('😀'));
        assert_eq!(tip.encode_utf16().count(), 126);
        assert!(tip.ends_with('…'));
        assert!(String::from_utf16(&tip.encode_utf16().collect::<Vec<_>>()).is_ok());
    }

    #[test]
    fn log_trim_keeps_newest_tail_on_line_boundary() {
        assert!(!log_needs_trim(LOG_MAX_BYTES));
        assert!(log_needs_trim(LOG_MAX_BYTES + 1));

        let small = b"line 1\nline 2\n";
        assert_eq!(log_keep_tail(small), small);

        let mut data = Vec::new();
        let mut n = 0;
        while data.len() < (LOG_MAX_BYTES as usize) + 10 {
            data.extend_from_slice(format!("entry {n:08} Trạng thái: Đang xem\n").as_bytes());
            n += 1;
        }
        let tail = log_keep_tail(&data);
        assert!(tail.len() <= LOG_KEEP_BYTES);
        assert!(tail.len() > LOG_KEEP_BYTES - 128);
        assert!(tail.starts_with(b"entry "));
        assert!(data.ends_with(tail));
        assert!(std::str::from_utf8(tail).is_ok());
    }

    #[test]
    fn redact_tokens_hides_rpc_tokens() {
        let token = valid_token();
        let redacted = redact_tokens(&format!("bad arg --token={token} end"));
        assert_eq!(redacted, "bad arg --token=avs_rpc_*** end");
        assert!(!redacted.contains(&token));
    }

    #[test]
    fn agent_status_text_matches_tray_wording() {
        let playing = sample_presence(true);
        assert_eq!(
            AgentStatus::for_presence(Some(&playing)).text(),
            "Đang xem: Black Clover 2nd Season • Tập 01"
        );
        let paused = sample_presence(false);
        assert_eq!(
            AgentStatus::for_presence(Some(&paused)).text(),
            "Tạm dừng: Black Clover 2nd Season"
        );
        assert_eq!(AgentStatus::for_presence(None).text(), "Chờ bạn mở phim");
        assert_eq!(AgentStatus::Hidden.text(), "Đã ẩn trạng thái");
    }
}
