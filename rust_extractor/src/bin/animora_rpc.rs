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

const DEFAULT_SERVER: &str = "https://phim.lvn123.site";
const DEFAULT_CONFIG_FILENAME: &str = "animora-rpc.json";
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

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string());

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                parsed.help = true;
            }
            "--init" => {
                parsed.init = true;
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
                        "Tham số không hợp lệ: {other} (chạy --help để xem hướng dẫn)"
                    ));
                }
            }
        }
    }

    Ok(parsed)
}

fn default_config_path() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .map(|dir| dir.join(DEFAULT_CONFIG_FILENAME))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILENAME))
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
    fs::write(path, content)
        .map_err(|err| format!("Không thể ghi tệp cấu hình {}: {err}", path.display()))
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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

fn print_help() {
    println!(
        "\
animora_rpc — Discord Rich Presence Bridge cho Animora (Watching Activity)

CÁCH DÙNG / USAGE:
  animora_rpc [OPTIONS]

TÙY CHỌN / OPTIONS:
  --server <url>         URL máy chủ Animora (mặc định: {DEFAULT_SERVER})
                         Animora server URL (default: {DEFAULT_SERVER})
  --token <avs_rpc_...>  Token RPC cá nhân lấy tại /tai-khoan (hoặc biến môi trường ANIMORA_RPC_TOKEN)
                         Personal RPC token from /tai-khoan (or env ANIMORA_RPC_TOKEN)
  --client-id <app_id>   Discord Application Client ID (tùy chọn; tự lấy từ máy chủ hoặc DISCORD_CLIENT_ID)
                         Discord Application Client ID (optional; auto-fetched from server or DISCORD_CLIENT_ID)
  --interval <seconds>   Chu kỳ kiểm tra trạng thái, từ {MIN_INTERVAL_SECS} đến {MAX_INTERVAL_SECS} giây (mặc định: {DEFAULT_INTERVAL_SECS})
                         Polling interval in seconds, {MIN_INTERVAL_SECS}..={MAX_INTERVAL_SECS} (default: {DEFAULT_INTERVAL_SECS})
  --config <path>        Đường dẫn tệp cấu hình JSON (mặc định: {DEFAULT_CONFIG_FILENAME} cùng thư mục thực thi)
                         Path to JSON config file (default: {DEFAULT_CONFIG_FILENAME} next to executable)
  --init                 Lưu cấu hình hiện tại ra {DEFAULT_CONFIG_FILENAME} để lần sau chỉ cần mở trực tiếp
                         Write current settings to {DEFAULT_CONFIG_FILENAME} so you can double-click next time
  -h, --help             Hiển thị hướng dẫn này / Show this help message

VÍ DỤ / EXAMPLES:
  1) Lưu cấu hình 1 lần (sau đó chỉ cần double-click animora_rpc.exe):
     animora_rpc --init --token avs_rpc_xxx --server {DEFAULT_SERVER}

  2) Chạy trực tiếp bằng dòng lệnh:
     animora_rpc --token avs_rpc_xxx

  3) Chạy với biến môi trường:
     ANIMORA_RPC_TOKEN=avs_rpc_xxx animora_rpc"
    );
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

fn run() -> Result<(), String> {
    let cli = parse_args(env::args().skip(1))?;
    if cli.help {
        print_help();
        return Ok(());
    }

    let explicit_config = cli.config.is_some();
    let config_path = cli.config.clone().unwrap_or_else(default_config_path);
    let file_cfg = load_config(&config_path, explicit_config && !cli.init)?;

    let env_token = env::var("ANIMORA_RPC_TOKEN").ok();
    let env_client_id = env::var("DISCORD_CLIENT_ID").ok();

    let server = non_empty_trimmed(cli.server.as_deref())
        .or_else(|| non_empty_trimmed(file_cfg.server.as_deref()))
        .unwrap_or_else(|| DEFAULT_SERVER.to_string())
        .trim_end_matches('/')
        .to_string();

    let token = non_empty_trimmed(cli.token.as_deref())
        .or_else(|| non_empty_trimmed(env_token.as_deref()))
        .or_else(|| non_empty_trimmed(file_cfg.token.as_deref()));

    let mut client_id = non_empty_trimmed(cli.client_id.as_deref())
        .or_else(|| non_empty_trimmed(env_client_id.as_deref()))
        .or_else(|| non_empty_trimmed(file_cfg.client_id.as_deref()));

    if cli.init {
        let out_cfg = ConfigFile {
            server: Some(server),
            token: token.clone(),
            client_id: client_id.clone(),
        };
        save_config(&config_path, &out_cfg)?;
        println!("[OK] Đã lưu cấu hình tại: {}", config_path.display());
        if token.is_none() {
            println!(
                "[WARN] Chưa có RPC token. Hãy chạy lại với --init --token <avs_rpc_...> hoặc điền \"token\" vào tệp cấu hình."
            );
        } else {
            println!("[OK] Lần sau bạn chỉ cần mở trực tiếp animora_rpc (double-click) để chạy.");
        }
        return Ok(());
    }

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

    let agent = ureq::AgentBuilder::new()
        .user_agent("animora-rpc/1.0")
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();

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
                    if let Some(user) = payload.user.as_ref() {
                        let name = if !user.display_name.trim().is_empty() {
                            user.display_name.trim()
                        } else {
                            user.username.trim()
                        };
                        if !name.is_empty() {
                            println!("[OK] Tài khoản Animora: {name}");
                        }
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

fn main() {
    if let Err(err) = run() {
        eprintln!("[ERR] {err}");
        process::exit(1);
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
}
