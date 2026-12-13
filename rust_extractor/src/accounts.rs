use crate::http::{self, Request};
use crate::store::{AccountStore, DiscordProfile, Episode, StoreError, User, WatchingPresence};
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2, Params, Version,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use getrandom::getrandom;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SESSION_MAX_AGE: i64 = 30 * 24 * 60 * 60;
const OAUTH_STATE_TTL: Duration = Duration::from_secs(600);
const OAUTH_STATE_CAP: usize = 512;
const PRESENCE_STALE_AFTER_SECONDS: i64 = 120;
const RPC_TOKEN_PREFIX: &str = "avs_rpc_";
/// Prefix of the session token the Discord Activity sends as a bearer header, because its
/// iframe cannot keep the `avs_session` cookie.
const SESSION_TOKEN_PREFIX: &str = "avs_sess_";
const DISCORD_ACTIVITY_PATH: &str = "/api/auth/discord/activity";
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

static PASSWORD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static ARGON2: LazyLock<Option<Argon2<'static>>> = LazyLock::new(|| {
    Params::new(19 * 1024, 2, 1, Some(32))
        .ok()
        .map(|params| Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
});

use argon2::Algorithm;

#[derive(Clone, Debug)]
struct DiscordConfig {
    client_id: String,
    client_secret: String,
    redirect_uri: Option<String>,
}

impl DiscordConfig {
    fn from_env() -> Option<Self> {
        let client_id = std::env::var("DISCORD_CLIENT_ID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())?;
        let client_secret = std::env::var("DISCORD_CLIENT_SECRET")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())?;
        let redirect_uri = std::env::var("DISCORD_REDIRECT_URI")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Some(Self {
            client_id,
            client_secret,
            redirect_uri,
        })
    }
}

struct OAuthState {
    created_at: std::time::Instant,
    link_user_id: Option<i64>,
    return_to: String,
}

#[derive(Clone)]
pub struct AccountState {
    pub store: Option<Arc<AccountStore>>,
    limits: Arc<Mutex<RateLimits>>,
    discord: Option<DiscordConfig>,
    oauth_states: Arc<Mutex<HashMap<String, OAuthState>>>,
}

pub fn discord_oauth_enabled() -> bool {
    DiscordConfig::from_env().is_some()
}

#[derive(Default)]
struct RateLimits {
    clients: HashMap<String, VecDeque<std::time::Instant>>,
    failed_users: HashMap<String, FailedUser>,
}

struct FailedUser {
    count: u32,
    last_failed: std::time::Instant,
}

struct Authenticated {
    user: User,
    token_hash: Vec<u8>,
}

#[derive(Debug)]
struct ApiError {
    status: &'static str,
    code: &'static str,
    message: &'static str,
    field: Option<&'static str>,
    retry_after: Option<u64>,
}

impl AccountState {
    pub fn new(store: Option<Arc<AccountStore>>) -> Self {
        Self {
            store,
            limits: Arc::new(Mutex::new(RateLimits::default())),
            discord: DiscordConfig::from_env(),
            oauth_states: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

pub fn handle_request(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> bool {
    if !is_account_path(&request.path) {
        return false;
    }
    if request.method == "OPTIONS" {
        http::send_response(
            stream,
            "204 No Content",
            "text/plain",
            b"",
            false,
            Some("no-store"),
            false,
            &[],
        );
        return true;
    }
    // Checked for every state-changing request, with or without a body (sign-out and the
    // DELETE routes have none). A session bearer is not an ambient credential a foreign page
    // could ride, and the Activity's sign-in carries none yet, so neither needs the check.
    let origin_exempt = session_bearer(request).is_some()
        || (request.method == "POST" && request.path == DISCORD_ACTIVITY_PATH);
    let discord_client_id = state.discord.as_ref().map(|config| config.client_id.as_str());
    if !origin_exempt
        && !origin_allowed(request, discord_client_id)
        && matches!(request.method.as_str(), "POST" | "PUT" | "DELETE")
    {
        send_error(
            stream,
            head_only,
            ApiError {
                status: "403 Forbidden",
                code: "forbidden_origin",
                message: "Origin does not match Host",
                field: None,
                retry_after: None,
            },
        );
        return true;
    }
    if matches!(request.method.as_str(), "POST" | "PUT" | "DELETE")
        && !request.body.is_empty()
        && request
            .header("content-type")
            .is_none_or(|value| !value.to_ascii_lowercase().starts_with("application/json"))
    {
        send_error(
            stream,
            head_only,
            ApiError {
                status: "400 Bad Request",
                code: "invalid_input",
                message: "Content-Type must be application/json",
                field: Some("content-type"),
                retry_after: None,
            },
        );
        return true;
    }

    if state.store.is_none() {
        send_error(
            stream,
            head_only,
            ApiError {
                status: "503 Service Unavailable",
                code: "unavailable",
                message: "Account store is unavailable",
                field: None,
                retry_after: None,
            },
        );
        return true;
    }

    let result = dispatch(stream, request, state, head_only);
    if let Err(error) = result {
        if let Some((stream, error)) = error {
            send_error(stream, head_only, error);
        }
    }
    true
}

fn dispatch(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/auth/register") => register(stream, request, state, head_only),
        ("POST", "/api/auth/login") => login(stream, request, state, head_only),
        ("POST", "/api/auth/logout") => logout(stream, request, state, head_only),
        ("GET", "/api/auth/me") => me(stream, request, state, head_only),
        ("POST", "/api/auth/profile") => profile(stream, request, state, head_only),
        ("POST", "/api/auth/password") => password(stream, request, state, head_only),
        ("GET", "/api/auth/discord/status") => discord_status(stream, state, head_only),
        ("GET", "/api/auth/discord") => discord_start(stream, request, state, head_only),
        ("GET", "/api/auth/discord/callback") => discord_callback(stream, request, state, head_only),
        ("POST", "/api/auth/discord/unlink") => discord_unlink(stream, request, state, head_only),
        ("POST", DISCORD_ACTIVITY_PATH) => discord_activity(stream, request, state, head_only),
        ("GET", "/api/me/favorites") => favorites_list(stream, request, state, head_only),
        ("PUT", "/api/me/favorites") => favorite_save(stream, request, state, head_only),
        ("DELETE", "/api/me/favorites") => favorite_remove(stream, request, state, head_only),
        ("GET", "/api/me/progress") => progress_list(stream, request, state, head_only),
        ("PUT", "/api/me/progress") => progress_save(stream, request, state, head_only),
        ("DELETE", "/api/me/progress") => progress_remove(stream, request, state, head_only),
        ("GET", "/api/me/presence") => presence_get(stream, request, state, head_only),
        ("PUT", "/api/me/presence") => presence_put(stream, request, state, head_only),
        ("DELETE", "/api/me/presence") => presence_delete(stream, request, state, head_only),
        ("POST", "/api/me/rpc-token") => rpc_token_create(stream, request, state, head_only),
        ("DELETE", "/api/me/rpc-token") => rpc_token_delete(stream, request, state, head_only),
        _ => {
            send_error(
                stream,
                head_only,
                ApiError {
                    status: "404 Not Found",
                    code: "not_found",
                    message: "Not found",
                    field: None,
                    retry_after: None,
                },
            );
            Ok(())
        }
    }
}

fn register(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let client = client_key(request);
    if let Some(retry_after) = take_attempt(&state.limits, &client) {
        send_error(stream, head_only, rate_error(retry_after));
        return Ok(());
    }
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let username = match string_field(&value, "username", 32) {
        Ok(value) if valid_username(&value) => value,
        _ => return Err(Some((stream, invalid("username")))),
    };
    let password = match value.get("password").and_then(Value::as_str) {
        Some(value) if (8..=128).contains(&value.chars().count()) => value,
        _ => return Err(Some((stream, invalid("password")))),
    };
    let display_name = match value.get("display_name") {
        None => username.clone(),
        Some(Value::String(value)) if (1..=40).contains(&value.chars().count()) => value.clone(),
        _ => return Err(Some((stream, invalid("display_name")))),
    };
    let password_phc = match hash_password(password) {
        Some(value) => value,
        None => return Err(Some((stream, unavailable_error()))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let user = match store.create_user(&username, &password_phc, &display_name, now()) {
        Ok(user) => user,
        Err(StoreError::Conflict) => {
            return Err(Some((
                stream,
                ApiError {
                    status: "409 Conflict",
                    code: "username_taken",
                    message: "Username is already taken",
                    field: Some("username"),
                    retry_after: None,
                },
            )))
        }
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    let Some((token, hash)) = new_session() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store
        .create_session(&hash, user.id, now() + SESSION_MAX_AGE)
        .is_err()
    {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "201 Created",
        json!({"success": true, "user": user}),
        Some(cookie_header(&token, request)),
        false,
    );
    Ok(())
}

fn login(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let client = client_key(request);
    if let Some(retry_after) = take_attempt(&state.limits, &client) {
        send_error(stream, head_only, rate_error(retry_after));
        return Ok(());
    }
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let username = match value.get("username").and_then(Value::as_str) {
        Some(value) => value.to_string(),
        None => return Err(Some((stream, invalid("username")))),
    };
    let password = match value.get("password").and_then(Value::as_str) {
        Some(value) => value,
        None => return Err(Some((stream, invalid("password")))),
    };
    // A name that could never have been registered is refused before it reaches the limiter
    // maps, whose keys would otherwise be attacker-sized strings.
    if !valid_username(&username) {
        return Err(Some((
            stream,
            ApiError {
                status: "401 Unauthorized",
                code: "invalid_credentials",
                message: "Invalid username or password",
                field: None,
                retry_after: None,
            },
        )));
    }
    let key = username.to_ascii_lowercase();
    if let Some(retry_after) = failed_user_limited(&state.limits, &key) {
        send_error(stream, head_only, rate_error(retry_after));
        return Ok(());
    }
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let record = match store.find_user(&username) {
        Ok(record) => record,
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    let has_usable_password = record
        .as_ref()
        .is_some_and(|value| value.user.has_password && !value.password_phc.is_empty());
    let candidate = if has_usable_password {
        record
            .as_ref()
            .map_or(DUMMY_HASH, |value| value.password_phc.as_str())
    } else {
        DUMMY_HASH
    };
    let valid = verify_password(password, candidate) && has_usable_password;
    let Some(record) = record else {
        record_failed_user(&state.limits, &key);
        return Err(Some((
            stream,
            ApiError {
                status: "401 Unauthorized",
                code: "invalid_credentials",
                message: "Invalid username or password",
                field: None,
                retry_after: None,
            },
        )));
    };
    if !valid {
        record_failed_user(&state.limits, &key);
        return Err(Some((
            stream,
            ApiError {
                status: "401 Unauthorized",
                code: "invalid_credentials",
                message: "Invalid username or password",
                field: None,
                retry_after: None,
            },
        )));
    }
    clear_failed_user(&state.limits, &key);
    let user = record.user;
    let Some((token, hash)) = new_session() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store
        .create_session(&hash, user.id, now() + SESSION_MAX_AGE)
        .is_err()
    {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "user": user}),
        Some(cookie_header(&token, request)),
        false,
    );
    Ok(())
}

fn logout(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    if let Some(hash) = presented_session_hash(request) {
        if let Some(store) = state.store.as_ref() {
            let _ = store.delete_session(&hash);
        }
    }
    let secure = secure_cookie(request);
    let cookie = format!(
        "avs_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    );
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        Some(cookie),
        false,
    );
    Ok(())
}

fn me(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "user": auth.user}),
        None,
        false,
    );
    Ok(())
}

fn profile(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let display_name = match value.get("display_name").and_then(Value::as_str) {
        Some(value) if (1..=40).contains(&value.chars().count()) => value,
        _ => return Err(Some((stream, invalid("display_name")))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let user = match store.set_display_name(auth.user.id, display_name) {
        Ok(Some(user)) => user,
        Ok(None) => return Err(Some((stream, unauthenticated()))),
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "user": user}),
        None,
        false,
    );
    Ok(())
}

fn password(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let new_password = match value.get("new_password").and_then(Value::as_str) {
        Some(value) if (8..=128).contains(&value.chars().count()) => value,
        _ => return Err(Some((stream, invalid("new_password")))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let record = match store.find_user(&auth.user.username) {
        Ok(Some(record)) => record,
        _ => return Err(Some((stream, unavailable_error()))),
    };
    if record.user.has_password {
        let current = match value.get("current_password").and_then(Value::as_str) {
            Some(value) => value,
            None => return Err(Some((stream, invalid("current_password")))),
        };
        if !verify_password(current, &record.password_phc) {
            return Err(Some((
                stream,
                ApiError {
                    status: "401 Unauthorized",
                    code: "invalid_credentials",
                    message: "Invalid password",
                    field: None,
                    retry_after: None,
                },
            )));
        }
    }
    let Some(password_phc) = hash_password(new_password) else {
        return Err(Some((stream, unavailable_error())));
    };
    if store
        .update_password(auth.user.id, &auth.token_hash, &password_phc)
        .is_err()
    {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn discord_status(
    stream: std::net::TcpStream,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let client_id = state.discord.as_ref().map(|config| config.client_id.as_str());
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({
            "success": true,
            "enabled": client_id.is_some(),
            "client_id": client_id,
        }),
        None,
        false,
    );
    Ok(())
}

fn discord_start(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let Some(config) = state.discord.as_ref() else {
        send_redirect(stream, head_only, "/tai-khoan?discord_error=not_configured", &[]);
        return Ok(());
    };
    let is_link = query_param(&request.query, "mode").as_deref() == Some("link");
    let link_user_id = if is_link {
        match require_auth(request, state) {
            Ok(auth) => Some(auth.user.id),
            Err(_) => {
                send_redirect(stream, head_only, "/tai-khoan?discord_error=unauthenticated", &[]);
                return Ok(());
            }
        }
    } else {
        None
    };
    let return_to = safe_return_to(
        query_param(&request.query, "return_to").as_deref(),
        if is_link { "/tai-khoan" } else { "/" },
    );
    let Some(redirect_uri) = discord_redirect_uri(config, request) else {
        send_redirect(stream, head_only, "/tai-khoan?discord_error=not_configured", &[]);
        return Ok(());
    };
    let mut state_bytes = [0_u8; 24];
    if getrandom(&mut state_bytes).is_err() {
        send_redirect(stream, head_only, "/tai-khoan?discord_error=server_error", &[]);
        return Ok(());
    }
    let state_token = URL_SAFE_NO_PAD.encode(state_bytes);
    {
        let Ok(mut states) = state.oauth_states.lock() else {
            send_redirect(stream, head_only, "/tai-khoan?discord_error=server_error", &[]);
            return Ok(());
        };
        states.retain(|_, entry| entry.created_at.elapsed() < OAUTH_STATE_TTL);
        while states.len() >= OAUTH_STATE_CAP {
            let Some(oldest_key) = states
                .iter()
                .min_by_key(|(_, entry)| entry.created_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            states.remove(&oldest_key);
        }
        states.insert(
            state_token.clone(),
            OAuthState {
                created_at: std::time::Instant::now(),
                link_user_id,
                return_to,
            },
        );
    }
    let authorize_url = format!(
        "https://discord.com/oauth2/authorize?client_id={}&response_type=code&redirect_uri={}&scope=identify&state={}",
        avs_direct_m3u8::url_encode(&config.client_id),
        avs_direct_m3u8::url_encode(&redirect_uri),
        avs_direct_m3u8::url_encode(&state_token),
    );
    let cookie = discord_state_cookie(&state_token, request);
    send_redirect(stream, head_only, &authorize_url, &[cookie]);
    Ok(())
}

fn discord_callback(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let clear_cookie = clear_discord_state_cookie(request);
    let Some(config) = state.discord.as_ref() else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=not_configured",
            &[clear_cookie],
        );
        return Ok(());
    };
    if query_param(&request.query, "error").is_some() {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=denied",
            &[clear_cookie],
        );
        return Ok(());
    }
    let state_param = query_param(&request.query, "state");
    let cookie_state = named_cookie(request, "avs_discord_state");
    let oauth_state = match (state_param, cookie_state) {
        (Some(param), Some(cookie)) if !param.is_empty() && param == cookie => state
            .oauth_states
            .lock()
            .ok()
            .and_then(|mut states| states.remove(&param))
            .filter(|entry| entry.created_at.elapsed() < OAUTH_STATE_TTL),
        _ => None,
    };
    let Some(oauth_state) = oauth_state else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=invalid_state",
            &[clear_cookie],
        );
        return Ok(());
    };
    let Some(code) = query_param(&request.query, "code").filter(|value| !value.is_empty()) else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=invalid_state",
            &[clear_cookie],
        );
        return Ok(());
    };
    let Some(redirect_uri) = discord_redirect_uri(config, request) else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=not_configured",
            &[clear_cookie],
        );
        return Ok(());
    };
    let grant = match exchange_discord_code(config, &code, Some(&redirect_uri)) {
        Ok(grant) => grant,
        Err(error) => {
            send_redirect(
                stream,
                head_only,
                &format!("/tai-khoan?discord_error={}", error.callback_code()),
                &[clear_cookie],
            );
            return Ok(());
        }
    };
    let profile = grant.profile;
    let Some(store) = state.store.as_ref() else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=server_error",
            &[clear_cookie],
        );
        return Ok(());
    };
    if let Some(uid) = oauth_state.link_user_id {
        let target = match store.link_discord(uid, &profile) {
            Ok(Some(_)) => "/tai-khoan?discord=linked",
            Err(StoreError::Conflict) => "/tai-khoan?discord_error=already_linked",
            Ok(None) => "/tai-khoan?discord_error=unauthenticated",
            Err(_) => "/tai-khoan?discord_error=server_error",
        };
        send_redirect(stream, head_only, target, &[clear_cookie]);
        return Ok(());
    }

    let user = match discord_login_user(store, &profile, &grant.display_name) {
        Ok(user) => user,
        Err(_) => {
            send_redirect(
                stream,
                head_only,
                "/tai-khoan?discord_error=server_error",
                &[clear_cookie],
            );
            return Ok(());
        }
    };
    let Some((token, hash)) = new_session() else {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=server_error",
            &[clear_cookie],
        );
        return Ok(());
    };
    if store
        .create_session(&hash, user.id, now() + SESSION_MAX_AGE)
        .is_err()
    {
        send_redirect(
            stream,
            head_only,
            "/tai-khoan?discord_error=server_error",
            &[clear_cookie],
        );
        return Ok(());
    }
    let location = append_query_param(&oauth_state.return_to, "discord=login");
    let session_cookie = cookie_header(&token, request);
    send_redirect(stream, head_only, &location, &[clear_cookie, session_cookie]);
    Ok(())
}

/// The account a Discord sign-in lands on: the one already linked to that Discord user, with
/// its stored Discord name and avatar refreshed, or a new one made from the profile.
fn discord_login_user(
    store: &AccountStore,
    profile: &DiscordProfile,
    display_name: &str,
) -> Result<User, StoreError> {
    match store.find_user_by_discord_id(&profile.id)? {
        Some(existing) => match store.link_discord(existing.id, profile) {
            Ok(Some(refreshed)) => Ok(refreshed),
            _ => Ok(existing),
        },
        None => store.create_discord_user(&profile.username, display_name, profile, now()),
    }
}

/// Sign in from inside the Discord Activity.
///
/// The Activity's `authorize()` code is exchanged here, and since its iframe cannot keep this
/// site's cookie the session comes back as a bearer token, together with the Discord access
/// token the SDK's `authenticate()` needs. No cookie is set.
fn discord_activity(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let Some(config) = state.discord.as_ref() else {
        return Err(Some((
            stream,
            ApiError {
                status: "503 Service Unavailable",
                code: "discord_not_configured",
                message: "Discord sign-in is not configured",
                field: None,
                retry_after: None,
            },
        )));
    };
    let client = client_key(request);
    if let Some(retry_after) = take_attempt(&state.limits, &client) {
        send_error(stream, head_only, rate_error(retry_after));
        return Ok(());
    }
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let code = match string_field(&value, "code", 512) {
        Ok(code) => code,
        Err(_) => return Err(Some((stream, invalid("code")))),
    };
    let grant = match exchange_discord_code(config, &code, None) {
        Ok(grant) => grant,
        Err(DiscordExchangeError::Rejected) => {
            return Err(Some((
                stream,
                ApiError {
                    status: "401 Unauthorized",
                    code: "invalid_code",
                    message: "Discord rejected the authorization code",
                    field: None,
                    retry_after: None,
                },
            )))
        }
        Err(DiscordExchangeError::TokenFailed | DiscordExchangeError::ProfileFailed) => {
            return Err(Some((
                stream,
                ApiError {
                    status: "502 Bad Gateway",
                    code: "discord_unreachable",
                    message: "Discord could not be reached",
                    field: None,
                    retry_after: None,
                },
            )))
        }
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let user = match discord_login_user(store, &grant.profile, &grant.display_name) {
        Ok(user) => user,
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    let Some((token, hash)) = new_session() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store
        .create_session(&hash, user.id, now() + SESSION_MAX_AGE)
        .is_err()
    {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({
            "success": true,
            "access_token": grant.access_token,
            "session_token": format!("{SESSION_TOKEN_PREFIX}{token}"),
            "user": user,
        }),
        None,
        false,
    );
    Ok(())
}

fn discord_unlink(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    if !auth.user.has_password {
        return Err(Some((
            stream,
            ApiError {
                status: "400 Bad Request",
                code: "password_required",
                message: "Set a password before unlinking Discord",
                field: None,
                retry_after: None,
            },
        )));
    }
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let user = match store.unlink_discord(auth.user.id) {
        Ok(Some(user)) => user,
        Ok(None) => return Err(Some((stream, unauthenticated()))),
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "user": user}),
        None,
        false,
    );
    Ok(())
}

/// What a Discord sign-in yields: the profile, the display name a new account starts with,
/// and the user's Discord access token (the Activity hands it to the SDK's `authenticate`).
struct DiscordGrant {
    profile: DiscordProfile,
    display_name: String,
    access_token: String,
}

/// Why a Discord authorization code did not become a profile.
#[derive(Debug, PartialEq)]
enum DiscordExchangeError {
    /// Discord refused the code itself: expired, already used, or issued for another app.
    Rejected,
    /// The token step failed any other way: network, a Discord outage, an unreadable answer.
    TokenFailed,
    /// The code was accepted but the profile could not be read.
    ProfileFailed,
}

impl DiscordExchangeError {
    /// The `discord_error` the account page shows after a failed browser sign-in.
    fn callback_code(&self) -> &'static str {
        match self {
            Self::Rejected | Self::TokenFailed => "token_exchange_failed",
            Self::ProfileFailed => "profile_fetch_failed",
        }
    }
}

/// Exchange an authorization code and read the Discord profile it grants.
///
/// The browser sign-in passes the redirect URI its authorization used; the Activity's
/// `authorize()` codes are issued without one, and Discord refuses an exchange whose
/// redirect URI the authorization did not carry, so the Activity passes `None`.
fn exchange_discord_code(
    config: &DiscordConfig,
    code: &str,
    redirect_uri: Option<&str>,
) -> Result<DiscordGrant, DiscordExchangeError> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();
    let mut form_body = format!(
        "grant_type=authorization_code&client_id={}&client_secret={}&code={}",
        avs_direct_m3u8::url_encode(&config.client_id),
        avs_direct_m3u8::url_encode(&config.client_secret),
        avs_direct_m3u8::url_encode(code),
    );
    if let Some(uri) = redirect_uri {
        form_body.push_str("&redirect_uri=");
        form_body.push_str(&avs_direct_m3u8::url_encode(uri));
    }
    let token_text = match agent
        .post("https://discord.com/api/v10/oauth2/token")
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("Accept", "application/json")
        .send_string(&form_body)
    {
        Ok(response) => response
            .into_string()
            .map_err(|_| DiscordExchangeError::TokenFailed)?,
        Err(ureq::Error::Status(status, _)) if (400..500).contains(&status) && status != 429 => {
            return Err(DiscordExchangeError::Rejected)
        }
        Err(_) => return Err(DiscordExchangeError::TokenFailed),
    };
    let token_json: Value =
        serde_json::from_str(&token_text).map_err(|_| DiscordExchangeError::TokenFailed)?;
    let access_token = token_json
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(DiscordExchangeError::TokenFailed)?
        .to_string();

    let user_text = agent
        .get("https://discord.com/api/v10/users/@me")
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("Accept", "application/json")
        .call()
        .map_err(|_| DiscordExchangeError::ProfileFailed)?
        .into_string()
        .map_err(|_| DiscordExchangeError::ProfileFailed)?;
    let user_json: Value =
        serde_json::from_str(&user_text).map_err(|_| DiscordExchangeError::ProfileFailed)?;
    let id = user_json
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty() && value.len() <= 32 && value.bytes().all(|b| b.is_ascii_digit())
        })
        .ok_or(DiscordExchangeError::ProfileFailed)?
        .to_string();
    let username: String = user_json
        .get("username")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(DiscordExchangeError::ProfileFailed)?
        .chars()
        .take(64)
        .collect();
    let display_name: String = user_json
        .get("global_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&username)
        .chars()
        .take(40)
        .collect();
    let avatar = user_json
        .get("avatar")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(|hash| format!("https://cdn.discordapp.com/avatars/{id}/{hash}.png?size=128"));
    Ok(DiscordGrant {
        profile: DiscordProfile {
            id,
            username,
            avatar,
        },
        display_name,
        access_token,
    })
}

fn favorites_list(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let items = match store.list_favorites(auth.user.id) {
        Ok(items) => items,
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "items": items}),
        None,
        false,
    );
    Ok(())
}

fn favorite_save(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let film = match value.get("film") {
        Some(value) => value,
        None => return Err(Some((stream, invalid("film")))),
    };
    let film_id = match validate_film(film) {
        Ok(value) => value,
        Err(field) => return Err(Some((stream, invalid(field)))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    match store.save_favorite(auth.user.id, &film_id, &film.to_string(), now()) {
        Ok(()) => send_json(
            stream,
            head_only,
            "200 OK",
            json!({"success": true}),
            None,
            false,
        ),
        Err(StoreError::Conflict) => return Err(Some((stream, invalid("film")))),
        Err(_) => return Err(Some((stream, unavailable_error()))),
    }
    Ok(())
}

fn favorite_remove(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let film_id = query_param(&request.query, "id").filter(|value| valid_film_id(value));
    let Some(film_id) = film_id else {
        return Err(Some((stream, invalid("id"))));
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store.remove_favorite(auth.user.id, &film_id).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn progress_list(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let film_id = query_param(&request.query, "id");
    if film_id.as_ref().is_some_and(|value| !valid_film_id(value)) {
        return Err(Some((stream, invalid("id"))));
    }
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let items = match store.list_progress(auth.user.id, film_id.as_deref()) {
        Ok(items) => items,
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "items": items}),
        None,
        false,
    );
    Ok(())
}

fn progress_save(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let film = match value.get("film") {
        Some(value) => value,
        None => return Err(Some((stream, invalid("film")))),
    };
    let film_id = match validate_film(film) {
        Ok(value) => value,
        Err(field) => return Err(Some((stream, invalid(field)))),
    };
    let episode_value = value.get("episode").and_then(Value::as_object);
    let Some(episode_value) = episode_value else {
        return Err(Some((stream, invalid("episode"))));
    };
    let slug = episode_value
        .get("slug")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= 200)
        .map(str::to_string);
    let name = episode_value
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= 300)
        .map(str::to_string);
    let (Some(slug), Some(name)) = (slug, name) else {
        return Err(Some((stream, invalid("episode"))));
    };
    let position = value
        .get("position")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0);
    let duration = value
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0);
    let (Some(position), Some(duration)) = (position, duration) else {
        return Err(Some((stream, invalid("position"))));
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store
        .upsert_progress(
            auth.user.id,
            &film_id,
            &film.to_string(),
            &Episode { slug, name },
            position,
            duration,
            now(),
        )
        .is_err()
    {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn progress_remove(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    // Clearing everything has to be asked for by name: a request that merely lost its `id`
    // must not empty the history.
    let removed = if query_param(&request.query, "all").as_deref() == Some("1") {
        store.clear_progress(auth.user.id)
    } else {
        let film_id = query_param(&request.query, "id").filter(|value| valid_film_id(value));
        let Some(film_id) = film_id else {
            return Err(Some((stream, invalid("id"))));
        };
        store.delete_progress(auth.user.id, &film_id)
    };
    if removed.is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn presence_put(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let value = match body_json(request) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let film_id = match string_field(&value, "film_id", 160) {
        Ok(value) => value,
        Err(_) => return Err(Some((stream, invalid("film_id")))),
    };
    let film_title = match string_field(&value, "film_title", 200) {
        Ok(value) => value,
        Err(_) => return Err(Some((stream, invalid("film_title")))),
    };
    let film_poster = match value.get("film_poster") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) if text.chars().count() <= 512 => text.clone(),
        _ => return Err(Some((stream, invalid("film_poster")))),
    };
    let episode_slug = match string_field(&value, "episode_slug", 160) {
        Ok(value) => value,
        Err(_) => return Err(Some((stream, invalid("episode_slug")))),
    };
    let episode_name = match string_field(&value, "episode_name", 120) {
        Ok(value) => value,
        Err(_) => return Err(Some((stream, invalid("episode_name")))),
    };
    let position = match value
        .get("position")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        Some(value) => value,
        None => return Err(Some((stream, invalid("position")))),
    };
    let duration = match value
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        Some(value) => value,
        None => return Err(Some((stream, invalid("duration")))),
    };
    let playing = match value.get("playing").and_then(Value::as_bool) {
        Some(value) => value,
        None => return Err(Some((stream, invalid("playing")))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let presence = WatchingPresence {
        film_id,
        film_title,
        film_poster,
        episode_slug,
        episode_name,
        position,
        duration,
        playing,
        updated_at: now(),
    };
    if store.upsert_presence(auth.user.id, &presence).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "presence": presence}),
        None,
        false,
    );
    Ok(())
}

fn presence_delete(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store.clear_presence(auth.user.id).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn presence_get(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    // An `avs_rpc_` token is the desktop presence client's read-only credential; a session
    // (cookie, or the Activity's `avs_sess_` bearer) reads the same answer.
    let user = if request.header("authorization").is_some() && session_bearer(request).is_none() {
        let Some(hash) = bearer_rpc_token_hash(request) else {
            return Err(Some((stream, unauthenticated())));
        };
        match store.find_user_by_rpc_token(&hash) {
            Ok(Some(user)) => user,
            Ok(None) => return Err(Some((stream, unauthenticated()))),
            Err(_) => return Err(Some((stream, unavailable_error()))),
        }
    } else {
        match require_auth(request, state) {
            Ok(auth) => auth.user,
            Err(error) => return Err(Some((stream, error))),
        }
    };
    let current_now = now();
    let presence = match store.get_presence(user.id) {
        Ok(value) => value.filter(|entry| {
            current_now.saturating_sub(entry.updated_at) <= PRESENCE_STALE_AFTER_SECONDS
        }),
        Err(_) => return Err(Some((stream, unavailable_error()))),
    };
    let client_id = state.discord.as_ref().map(|config| config.client_id.as_str());
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({
            "success": true,
            "user": {
                "id": user.id,
                "username": user.username,
                "display_name": user.display_name,
                "discord": user.discord,
            },
            "presence": presence,
            "stale_after_seconds": PRESENCE_STALE_AFTER_SECONDS,
            "discord_client_id": client_id,
        }),
        None,
        false,
    );
    Ok(())
}

fn rpc_token_create(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    let mut bytes = [0_u8; 32];
    if getrandom(&mut bytes).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    let token = format!("{RPC_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    let hash = token_hash(&bytes);
    if store.set_rpc_token_hash(auth.user.id, Some(&hash)).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true, "token": token}),
        None,
        false,
    );
    Ok(())
}

fn rpc_token_delete(
    stream: std::net::TcpStream,
    request: &Request,
    state: &AccountState,
    head_only: bool,
) -> Result<(), Option<(std::net::TcpStream, ApiError)>> {
    let auth = match require_auth(request, state) {
        Ok(value) => value,
        Err(error) => return Err(Some((stream, error))),
    };
    let Some(store) = state.store.as_ref() else {
        return Err(Some((stream, unavailable_error())));
    };
    if store.set_rpc_token_hash(auth.user.id, None).is_err() {
        return Err(Some((stream, unavailable_error())));
    }
    send_json(
        stream,
        head_only,
        "200 OK",
        json!({"success": true}),
        None,
        false,
    );
    Ok(())
}

fn require_auth(request: &Request, state: &AccountState) -> Result<Authenticated, ApiError> {
    let Some(hash) = presented_session_hash(request) else {
        return Err(unauthenticated());
    };
    let store = state.store.as_ref().ok_or_else(unavailable_error)?;
    let user = store
        .session_user(&hash, now())
        .map_err(|_| unavailable_error())?;
    let Some(user) = user else {
        return Err(unauthenticated());
    };
    Ok(Authenticated {
        user,
        token_hash: hash,
    })
}

fn send_json(
    stream: std::net::TcpStream,
    head_only: bool,
    status: &'static str,
    value: Value,
    cookie: Option<String>,
    _unused: bool,
) {
    let extra = cookie
        .map(|value| vec![("Set-Cookie", value)])
        .unwrap_or_default();
    http::send_response(
        stream,
        status,
        "application/json; charset=utf-8",
        value.to_string().as_bytes(),
        head_only,
        Some("no-store"),
        false,
        &extra,
    );
}

fn send_redirect(
    stream: std::net::TcpStream,
    head_only: bool,
    location: &str,
    set_cookies: &[String],
) {
    let mut extra = Vec::with_capacity(1 + set_cookies.len());
    extra.push(("Location", location.to_string()));
    for cookie in set_cookies {
        extra.push(("Set-Cookie", cookie.clone()));
    }
    http::send_response(
        stream,
        "302 Found",
        "text/plain; charset=utf-8",
        b"",
        head_only,
        Some("no-store"),
        false,
        &extra,
    );
}

fn safe_return_to(raw: Option<&str>, fallback: &str) -> String {
    let Some(value) = raw else {
        return fallback.to_string();
    };
    let trimmed = value.trim();
    if trimmed.starts_with('/')
        && !trimmed.starts_with("//")
        && !trimmed.starts_with("/\\")
        && trimmed.len() <= 512
        && !trimmed.bytes().any(|byte| byte.is_ascii_control())
    {
        trimmed.to_string()
    } else {
        fallback.to_string()
    }
}

fn append_query_param(url: &str, param: &str) -> String {
    let (base, fragment) = match url.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (url, None),
    };
    let sep = if base.contains('?') { '&' } else { '?' };
    match fragment {
        Some(after) => format!("{base}{sep}{param}#{after}"),
        None => format!("{base}{sep}{param}"),
    }
}

fn discord_redirect_uri(config: &DiscordConfig, request: &Request) -> Option<String> {
    if let Some(uri) = config.redirect_uri.as_ref() {
        return Some(uri.clone());
    }
    let host = request.header("host")?.trim();
    if host.is_empty()
        || host
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return None;
    }
    let proto = if secure_cookie(request) {
        "https"
    } else {
        "http"
    };
    Some(format!("{proto}://{host}/api/auth/discord/callback"))
}

fn discord_state_cookie(state_value: &str, request: &Request) -> String {
    format!(
        "avs_discord_state={state_value}; HttpOnly; SameSite=Lax; Path=/api/auth/discord; Max-Age=600{}",
        if secure_cookie(request) {
            "; Secure"
        } else {
            ""
        }
    )
}

fn clear_discord_state_cookie(request: &Request) -> String {
    format!(
        "avs_discord_state=; HttpOnly; SameSite=Lax; Path=/api/auth/discord; Max-Age=0{}",
        if secure_cookie(request) {
            "; Secure"
        } else {
            ""
        }
    )
}

fn parse_rpc_token_hash(token: &str) -> Option<Vec<u8>> {
    let encoded = token.strip_prefix(RPC_TOKEN_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(token_hash(&bytes))
}

fn bearer_rpc_token_hash(request: &Request) -> Option<Vec<u8>> {
    let auth = request.header("authorization")?.trim();
    let (scheme, token) = auth.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    parse_rpc_token_hash(token.trim())
}

/// The token of an `avs_sess_` bearer header, when the request carries one.
fn session_bearer(request: &Request) -> Option<&str> {
    let auth = request.header("authorization")?.trim();
    let (scheme, token) = auth.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    token.starts_with(SESSION_TOKEN_PREFIX).then_some(token)
}

fn parse_session_token_hash(token: &str) -> Option<Vec<u8>> {
    let encoded = token.strip_prefix(SESSION_TOKEN_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(token_hash(&bytes))
}

/// The hash of the session a request presents.
///
/// An `avs_sess_` bearer header decides alone: a malformed one yields nothing rather than
/// falling back to the cookie, since bearer requests skip the Origin check and a forged one
/// must never ride the browser's ambient cookie.
fn presented_session_hash(request: &Request) -> Option<Vec<u8>> {
    if let Some(token) = session_bearer(request) {
        return parse_session_token_hash(token);
    }
    let bytes = URL_SAFE_NO_PAD.decode(session_cookie(request)?).ok()?;
    (bytes.len() == 32).then(|| token_hash(&bytes))
}

fn send_error(stream: std::net::TcpStream, head_only: bool, error: ApiError) {
    let mut value = json!({"success": false, "code": error.code, "error": error.message});
    if let Some(field) = error.field {
        value["field"] = Value::String(field.to_string());
    }
    if let Some(retry_after) = error.retry_after {
        value["retry_after"] = json!(retry_after);
    }
    http::send_response(
        stream,
        error.status,
        "application/json; charset=utf-8",
        value.to_string().as_bytes(),
        head_only,
        Some("no-store"),
        false,
        &[],
    );
}

fn body_json(request: &Request) -> Result<Value, ApiError> {
    if request.body.is_empty() {
        return Err(invalid("body"));
    }
    serde_json::from_slice(&request.body).map_err(|_| invalid("body"))
}

fn string_field(value: &Value, field: &'static str, max: usize) -> Result<String, ()> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= max)
        .map(str::to_string)
        .ok_or(())
}

fn validate_film(value: &Value) -> Result<String, &'static str> {
    let object = value.as_object().ok_or("film")?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| valid_film_id(value))
        .ok_or("film")?;
    let source = object.get("source").and_then(Value::as_str).ok_or("film")?;
    if !matches!(source, "avs" | "kk" | "mc") {
        return Err("film");
    }
    if !bounded_string(object.get("title"), 300, false)
        || !bounded_url(object.get("poster"))
        || !bounded_url(object.get("banner"))
    {
        return Err("film");
    }
    let genres = object
        .get("genres")
        .and_then(Value::as_array)
        .ok_or("film")?;
    if genres.len() > 10 {
        return Err("film");
    }
    for genre in genres {
        let genre = genre.as_object().ok_or("film")?;
        if !bounded_string(genre.get("slug"), 200, false)
            || !bounded_string(genre.get("name"), 300, false)
        {
            return Err("film");
        }
    }
    Ok(id.to_string())
}

fn bounded_string(value: Option<&Value>, max: usize, allow_empty: bool) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| (allow_empty || !value.is_empty()) && value.chars().count() <= max)
}

fn bounded_url(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|value| {
        value.is_empty()
            || (value.len() <= 500
                && value.strip_prefix("https://").is_some_and(|rest| {
                    !rest.is_empty()
                        && !rest
                            .bytes()
                            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
                }))
    })
}

fn valid_film_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 200
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn valid_username(value: &str) -> bool {
    (3..=32).contains(&value.chars().count())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn query_param(query: &str, wanted: &str) -> Option<String> {
    query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == wanted).then(|| percent_decode(value))
    })
}

fn percent_decode(value: &str) -> String {
    let mut output = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                output.push(hex);
                index += 3;
                continue;
            }
        }
        output.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn named_cookie<'a>(request: &'a Request, wanted: &str) -> Option<&'a str> {
    request.header("cookie")?.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == wanted && !value.is_empty()).then_some(value)
    })
}

fn session_cookie(request: &Request) -> Option<&str> {
    named_cookie(request, "avs_session")
}

fn cookie_header(token: &str, request: &Request) -> String {
    format!(
        "avs_session={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_MAX_AGE}{}",
        if secure_cookie(request) {
            "; Secure"
        } else {
            ""
        }
    )
}

fn secure_cookie(request: &Request) -> bool {
    request
        .header("x-forwarded-proto")
        .is_some_and(|value| value.eq_ignore_ascii_case("https"))
}

/// Whether a state-changing request comes from this site itself, or from the Discord
/// Activity's own origin (`https://<client id>.discordsays.com`) when Discord is configured.
fn origin_allowed(request: &Request, discord_client_id: Option<&str>) -> bool {
    let Some(origin) = request.header("origin") else {
        return true;
    };
    let Some((scheme, origin_rest)) = origin.split_once("://") else {
        return false;
    };
    let Some(authority) = origin_rest.split('/').next() else {
        return false;
    };
    if authority.is_empty() {
        return false;
    }
    if let Some(client_id) = discord_client_id {
        if scheme.eq_ignore_ascii_case("https")
            && authority
                .strip_suffix(".discordsays.com")
                .is_some_and(|label| label.eq_ignore_ascii_case(client_id))
        {
            return true;
        }
    }
    let Some(host) = request.header("host") else {
        return false;
    };
    authority.eq_ignore_ascii_case(host.trim())
}

fn new_session() -> Option<(String, Vec<u8>)> {
    let mut bytes = [0_u8; 32];
    getrandom(&mut bytes).ok()?;
    let token = URL_SAFE_NO_PAD.encode(bytes);
    Some((token, token_hash(&bytes)))
}

fn token_hash(token: &[u8]) -> Vec<u8> {
    Sha256::digest(token).to_vec()
}

fn hash_password(password: &str) -> Option<String> {
    let _guard = PASSWORD_LOCK.lock().ok()?;
    let argon2_holder = ARGON2.as_ref();
    let argon2 = argon2_holder.as_ref()?;
    let mut salt = [0_u8; 16];
    getrandom(&mut salt).ok()?;
    let salt = SaltString::encode_b64(&salt).ok()?;
    argon2
        .hash_password(password.as_bytes(), &salt)
        .ok()
        .map(|hash| hash.to_string())
}

fn verify_password(password: &str, encoded: &str) -> bool {
    let Ok(_guard) = PASSWORD_LOCK.lock() else {
        return false;
    };
    let argon2_holder = ARGON2.as_ref();
    let Some(argon2) = argon2_holder.as_ref() else {
        return false;
    };
    let Ok(hash) = PasswordHash::new(encoded) else {
        return false;
    };
    argon2.verify_password(password.as_bytes(), &hash).is_ok()
}

fn client_key(request: &Request) -> String {
    if is_private(request.peer_addr.ip()) {
        if let Some(value) = request.header("x-forwarded-for").and_then(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .next_back()
        }) {
            return value.to_string();
        }
    }
    request.peer_addr.ip().to_string()
}

fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(value) => value.is_loopback() || value.is_private() || value.is_link_local(),
        IpAddr::V6(value) => {
            value.is_loopback() || value.is_unique_local() || value.is_unicast_link_local()
        }
    }
}

fn take_attempt(limits: &Arc<Mutex<RateLimits>>, client: &str) -> Option<u64> {
    let mut limits = limits.lock().ok()?;
    let now = std::time::Instant::now();
    let entries = limits.clients.entry(client.to_string()).or_default();
    while entries
        .front()
        .is_some_and(|time| now.duration_since(*time) >= Duration::from_secs(3600))
    {
        entries.pop_front();
    }
    let minute_count = entries
        .iter()
        .filter(|time| now.duration_since(**time) < Duration::from_secs(60))
        .count();
    if minute_count >= 10 {
        return Some(60 - now.duration_since(*entries.front()?).as_secs());
    }
    if entries.len() >= 60 {
        return Some(3600 - now.duration_since(*entries.front()?).as_secs());
    }
    entries.push_back(now);
    if limits.clients.len() > 4096 {
        limits.clients.retain(|_, values| {
            values
                .back()
                .is_some_and(|time| now.duration_since(*time) < Duration::from_secs(3600))
        });
        while limits.clients.len() > 4096 {
            let Some(key) = limits.clients.keys().next().cloned() else {
                break;
            };
            limits.clients.remove(&key);
        }
    }
    None
}

fn failed_user_limited(limits: &Arc<Mutex<RateLimits>>, username: &str) -> Option<u64> {
    let limits = limits.lock().ok()?;
    let entry = limits.failed_users.get(username)?;
    let elapsed = entry.last_failed.elapsed();
    if entry.count >= 5 && elapsed < Duration::from_secs(300) {
        Some(300 - elapsed.as_secs())
    } else {
        None
    }
}

fn record_failed_user(limits: &Arc<Mutex<RateLimits>>, username: &str) {
    if let Ok(mut limits) = limits.lock() {
        let entry = limits
            .failed_users
            .entry(username.to_string())
            .or_insert(FailedUser {
                count: 0,
                last_failed: std::time::Instant::now(),
            });
        // A lock that has run out starts a fresh count instead of re-locking on the next slip.
        if entry.last_failed.elapsed() >= Duration::from_secs(300) {
            entry.count = 0;
        }
        entry.count = entry.count.saturating_add(1);
        entry.last_failed = std::time::Instant::now();
        if limits.failed_users.len() > 4096 {
            limits
                .failed_users
                .retain(|_, value| value.last_failed.elapsed() < Duration::from_secs(300));
            while limits.failed_users.len() > 4096 {
                let Some(key) = limits.failed_users.keys().next().cloned() else {
                    break;
                };
                limits.failed_users.remove(&key);
            }
        }
    }
}

fn clear_failed_user(limits: &Arc<Mutex<RateLimits>>, username: &str) {
    if let Ok(mut limits) = limits.lock() {
        limits.failed_users.remove(username);
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_secs() as i64)
}
fn is_account_path(path: &str) -> bool {
    path.starts_with("/api/auth/") || path.starts_with("/api/me/")
}
fn invalid(field: &'static str) -> ApiError {
    ApiError {
        status: "400 Bad Request",
        code: "invalid_input",
        message: "Invalid input",
        field: Some(field),
        retry_after: None,
    }
}
fn unauthenticated() -> ApiError {
    ApiError {
        status: "401 Unauthorized",
        code: "unauthenticated",
        message: "Authentication required",
        field: None,
        retry_after: None,
    }
}
fn unavailable_error() -> ApiError {
    ApiError {
        status: "503 Service Unavailable",
        code: "unavailable",
        message: "Account store is unavailable",
        field: None,
        retry_after: None,
    }
}
fn rate_error(seconds: u64) -> ApiError {
    ApiError {
        status: "429 Too Many Requests",
        code: "rate_limited",
        message: "Too many attempts",
        field: None,
        retry_after: Some(seconds.max(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_limits_and_cookies() {
        assert!(valid_username("abc-_.9"));
        assert!(!valid_username("ab"));
        assert!(valid_film_id("kk_title.1"));
        assert!(!valid_film_id("bad id"));
        let request = Request {
            method: "GET".to_string(),
            path: "/".to_string(),
            query: String::new(),
            headers: HashMap::from([(
                "cookie".to_string(),
                "x=1; avs_session=abc; y=2".to_string(),
            )]),
            body: Vec::new(),
            peer_addr: "127.0.0.1:1".parse().expect("address"),
        };
        assert_eq!(session_cookie(&request), Some("abc"));
    }

    #[test]
    fn safe_return_to_blocks_open_redirects_and_crlf() {
        assert_eq!(safe_return_to(Some("/tai-khoan"), "/"), "/tai-khoan");
        assert_eq!(safe_return_to(Some("/xem/slug?ep=1"), "/"), "/xem/slug?ep=1");
        assert_eq!(safe_return_to(Some("//evil.com/path"), "/"), "/");
        assert_eq!(safe_return_to(Some("/\\evil.com"), "/"), "/");
        assert_eq!(safe_return_to(Some("https://evil.com"), "/"), "/");
        assert_eq!(safe_return_to(Some("/ok\r\nX-Injected: 1"), "/"), "/");
        assert_eq!(safe_return_to(Some("/ok\nfoo"), "/"), "/");
        assert_eq!(safe_return_to(None, "/tai-khoan"), "/tai-khoan");
    }

    #[test]
    fn parses_and_validates_bearer_rpc_tokens() {
        let raw_bytes = [0xAB_u8; 32];
        let valid_token = format!("{RPC_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw_bytes));
        let expected_hash = token_hash(&raw_bytes);
        assert_eq!(parse_rpc_token_hash(&valid_token), Some(expected_hash.clone()));
        assert_eq!(parse_rpc_token_hash("wrong_prefix"), None);
        assert_eq!(
            parse_rpc_token_hash(&format!("{RPC_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode([1_u8; 16]))),
            None
        );

        let request = Request {
            method: "GET".to_string(),
            path: "/api/me/presence".to_string(),
            query: String::new(),
            headers: HashMap::from([(
                "authorization".to_string(),
                format!("Bearer {valid_token}"),
            )]),
            body: Vec::new(),
            peer_addr: "127.0.0.1:1".parse().expect("address"),
        };
        assert_eq!(bearer_rpc_token_hash(&request), Some(expected_hash));

        let bad_scheme = Request {
            headers: HashMap::from([(
                "authorization".to_string(),
                format!("Basic {valid_token}"),
            )]),
            ..request
        };
        assert_eq!(bearer_rpc_token_hash(&bad_scheme), None);
    }

    fn request_with(headers: &[(&str, String)]) -> Request {
        Request {
            method: "POST".to_string(),
            path: "/api/auth/logout".to_string(),
            query: String::new(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
            body: Vec::new(),
            peer_addr: "127.0.0.1:1".parse().expect("address"),
        }
    }

    #[test]
    fn parses_bearer_session_tokens() {
        let raw_bytes = [0x5A_u8; 32];
        let token = format!("{SESSION_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw_bytes));
        assert_eq!(parse_session_token_hash(&token), Some(token_hash(&raw_bytes)));
        // Wrong prefix, wrong length and broken base64 all fail.
        assert_eq!(
            parse_session_token_hash(&format!("{RPC_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw_bytes))),
            None
        );
        assert_eq!(
            parse_session_token_hash(&format!("{SESSION_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode([1_u8; 31]))),
            None
        );
        assert_eq!(parse_session_token_hash(&format!("{SESSION_TOKEN_PREFIX}!!!")), None);
        assert_eq!(parse_session_token_hash(SESSION_TOKEN_PREFIX), None);

        let bearer = request_with(&[("authorization", format!("bearer  {token} "))]);
        assert_eq!(session_bearer(&bearer), Some(token.as_str()));
        assert_eq!(presented_session_hash(&bearer), Some(token_hash(&raw_bytes)));
        // An RPC token or another scheme is not a session bearer.
        let rpc = request_with(&[(
            "authorization",
            format!("Bearer {RPC_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw_bytes)),
        )]);
        assert_eq!(session_bearer(&rpc), None);
        let basic = request_with(&[("authorization", format!("Basic {token}"))]);
        assert_eq!(session_bearer(&basic), None);
    }

    #[test]
    fn a_session_bearer_ignores_the_cookie() {
        let cookie_bytes = [0x11_u8; 32];
        let bearer_bytes = [0x22_u8; 32];
        let cookie = format!("avs_session={}", URL_SAFE_NO_PAD.encode(cookie_bytes));
        let bearer = format!("Bearer {SESSION_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(bearer_bytes));

        let cookie_only = request_with(&[("cookie", cookie.clone())]);
        assert_eq!(presented_session_hash(&cookie_only), Some(token_hash(&cookie_bytes)));

        let both = request_with(&[("cookie", cookie.clone()), ("authorization", bearer)]);
        assert_eq!(presented_session_hash(&both), Some(token_hash(&bearer_bytes)));

        // A malformed session bearer never falls back to the cookie.
        let malformed = request_with(&[
            ("cookie", cookie.clone()),
            ("authorization", format!("Bearer {SESSION_TOKEN_PREFIX}short")),
        ]);
        assert_eq!(presented_session_hash(&malformed), None);

        // Any other Authorization value leaves the cookie in charge, as before.
        let rpc = request_with(&[
            ("cookie", cookie),
            ("authorization", format!("Bearer {RPC_TOKEN_PREFIX}abc")),
        ]);
        assert_eq!(presented_session_hash(&rpc), Some(token_hash(&cookie_bytes)));
    }

    #[test]
    fn the_activity_origin_is_allowed_only_for_the_configured_app() {
        let host = ("host", "phim.lvn123.site".to_string());
        let activity = request_with(&[
            host.clone(),
            ("origin", "https://1234567890.discordsays.com".to_string()),
        ]);
        assert!(origin_allowed(&activity, Some("1234567890")));
        assert!(!origin_allowed(&activity, Some("999")));
        assert!(!origin_allowed(&activity, None));

        let plain_http = request_with(&[
            host.clone(),
            ("origin", "http://1234567890.discordsays.com".to_string()),
        ]);
        assert!(!origin_allowed(&plain_http, Some("1234567890")));
        let lookalike = request_with(&[
            host.clone(),
            ("origin", "https://1234567890.discordsays.com.evil.example".to_string()),
        ]);
        assert!(!origin_allowed(&lookalike, Some("1234567890")));
        let nested = request_with(&[
            host.clone(),
            ("origin", "https://x.1234567890.discordsays.com".to_string()),
        ]);
        assert!(!origin_allowed(&nested, Some("1234567890")));

        let same_site = request_with(&[host.clone(), ("origin", "https://phim.lvn123.site".to_string())]);
        assert!(origin_allowed(&same_site, Some("1234567890")));
        let foreign = request_with(&[host, ("origin", "https://evil.example".to_string())]);
        assert!(!origin_allowed(&foreign, Some("1234567890")));
    }
}
