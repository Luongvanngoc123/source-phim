import { originalUrl } from "./discordActivity";

type FilmSource = "avs" | "kk" | "mc";

export interface DiscordProfile {
  id: string;
  username: string;
  avatar: string | null;
}

export interface User {
  id: number;
  username: string;
  display_name: string;
  created_at: number;
  discord: DiscordProfile | null;
  has_password: boolean;
  has_rpc_token: boolean;
}

export interface WatchingPresence {
  film_id: string;
  film_title: string;
  film_poster: string;
  episode_slug: string;
  episode_name: string;
  position: number;
  duration: number;
  playing: boolean;
  updated_at: number;
}

export interface PresenceResponse {
  user: Pick<User, "id" | "username" | "display_name" | "discord">;
  presence: WatchingPresence | null;
  stale_after_seconds: number;
  discord_client_id: string | null;
}

export interface DiscordStatus {
  enabled: boolean;
  client_id: string | null;
}

export interface FilmRef {
  id: string;
  source: FilmSource;
  title: string;
  poster: string;
  banner: string;
  genres: { slug: string; name: string }[];
}

export interface ProgressEntry {
  film: FilmRef;
  episode: { slug: string; name: string };
  position: number;
  duration: number;
  updated_at: number;
}

export class AccountError extends Error {
  readonly status: number;
  readonly code: string;
  readonly field?: string;
  readonly retry_after?: number;

  constructor(status: number, code: string, field?: string, retry_after?: number) {
    super(code);
    this.name = "AccountError";
    this.status = status;
    this.code = code;
    this.field = field;
    this.retry_after = retry_after;
  }
}

const messages: Record<string, string> = {
  invalid_input: "Thông tin chưa hợp lệ.",
  invalid_credentials: "Tên đăng nhập hoặc mật khẩu không đúng.",
  unauthenticated: "Vui lòng đăng nhập để tiếp tục.",
  forbidden_origin: "Yêu cầu không được phép.",
  username_taken: "Tên đăng nhập đã được sử dụng.",
  too_large: "Dữ liệu gửi lên quá lớn.",
  rate_limited: "Bạn thao tác quá nhanh. Vui lòng thử lại sau.",
  password_required: "Hãy đặt mật khẩu trước khi hủy liên kết Discord.",
  already_linked: "Tài khoản Discord này đã được liên kết với tài khoản khác.",
};

export function accountErrorMessage(error: unknown): string {
  if (error instanceof AccountError) {
    return messages[error.code] ?? "Có lỗi xảy ra. Vui lòng thử lại.";
  }
  return "Không thể kết nối. Vui lòng thử lại.";
}

interface ApiResponse {
  success?: boolean;
  code?: unknown;
  field?: unknown;
  retry_after?: unknown;
}

/**
 * The session inside the Discord Activity, where the cookie cannot be kept. When set, it
 * authenticates every request instead of the cookie.
 */
let bearerSession: string | null = null;

export function setBearerSession(token: string | null): void {
  bearerSession = token;
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  let response: Response;
  try {
    response = await fetch(path, {
      ...init,
      credentials: "same-origin",
      cache: "no-store",
      headers: {
        ...(init.body ? { "Content-Type": "application/json" } : {}),
        ...(bearerSession ? { Authorization: `Bearer ${bearerSession}` } : {}),
        ...init.headers,
      },
    });
  } catch {
    throw new AccountError(0, "network_error");
  }

  let payload: unknown = undefined;
  try {
    payload = await response.json();
  } catch {
    payload = undefined;
  }

  const body = (payload && typeof payload === "object" ? payload : {}) as ApiResponse;
  if (!response.ok || body.success === false) {
    const code = typeof body.code === "string" ? body.code : "request_failed";
    const field = typeof body.field === "string" ? body.field : undefined;
    const retryAfter = typeof body.retry_after === "number" ? body.retry_after : undefined;
    throw new AccountError(response.status, code, field, retryAfter);
  }

  return payload as T;
}

function body(value: unknown): RequestInit {
  return { method: "POST", body: JSON.stringify(value) };
}

export async function register(
  username: string,
  password: string,
  display_name?: string,
): Promise<User> {
  const result = await request<{ user: User }>(
    "/api/auth/register",
    body({ username, password, ...(display_name ? { display_name } : {}) }),
  );
  return result.user;
}

export async function login(username: string, password: string): Promise<User> {
  const result = await request<{ user: User }>("/api/auth/login", body({ username, password }));
  return result.user;
}

export async function logout(): Promise<void> {
  await request("/api/auth/logout", { method: "POST" });
}

export async function currentUser(signal?: AbortSignal): Promise<User> {
  const result = await request<{ user: User }>("/api/auth/me", { signal });
  return result.user;
}

export async function updateProfile(display_name: string): Promise<User> {
  const result = await request<{ user: User }>("/api/auth/profile", body({ display_name }));
  return result.user;
}

export async function changePassword(
  current_password: string,
  new_password: string,
): Promise<void> {
  await request("/api/auth/password", body({ current_password, new_password }));
}

export async function getDiscordStatus(): Promise<DiscordStatus> {
  const result = await request<{ enabled: boolean; client_id: string | null }>(
    "/api/auth/discord/status",
  );
  return {
    enabled: Boolean(result.enabled),
    client_id: typeof result.client_id === "string" ? result.client_id : null,
  };
}

export function discordAuthUrl(mode: "login" | "link", returnTo?: string): string {
  const params = new URLSearchParams({ mode });
  if (returnTo && returnTo.startsWith("/") && !returnTo.startsWith("//")) {
    params.set("return_to", returnTo);
  }
  return `/api/auth/discord?${params.toString()}`;
}

/** Exchange an Activity's authorize code for a Discord token and an Animora session. */
export async function activityLogin(
  code: string,
): Promise<{ access_token: string; session_token: string; user: User }> {
  const result = await request<{ access_token: string; session_token: string; user: User }>(
    "/api/auth/discord/activity",
    body({ code }),
  );
  return {
    access_token: result.access_token,
    session_token: result.session_token,
    user: result.user,
  };
}

export async function unlinkDiscord(): Promise<User> {
  const result = await request<{ user: User }>("/api/auth/discord/unlink", { method: "POST" });
  return result.user;
}

export async function getMyPresence(): Promise<PresenceResponse> {
  const result = await request<PresenceResponse>("/api/me/presence");
  return {
    user: result.user,
    presence: result.presence ?? null,
    stale_after_seconds: result.stale_after_seconds,
    discord_client_id:
      typeof result.discord_client_id === "string" ? result.discord_client_id : null,
  };
}

export async function updatePresence(
  payload: Omit<WatchingPresence, "updated_at">,
  keepalive = false,
): Promise<void> {
  await request("/api/me/presence", {
    ...body(payload),
    method: "PUT",
    keepalive,
  });
}

export async function clearPresence(keepalive = false): Promise<void> {
  await request("/api/me/presence", { method: "DELETE", keepalive });
}

export async function createRpcToken(): Promise<string> {
  const result = await request<{ token: string }>("/api/me/rpc-token", { method: "POST" });
  return result.token;
}

export async function revokeRpcToken(): Promise<void> {
  await request("/api/me/rpc-token", { method: "DELETE" });
}

export function formatWatchClock(seconds: number): string {
  const total = Number.isFinite(seconds) && seconds > 0 ? Math.floor(seconds) : 0;
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  const mm = String(minutes).padStart(2, "0");
  const ss = String(secs).padStart(2, "0");
  return hours > 0 ? `${hours}:${mm}:${ss}` : `${mm}:${ss}`;
}

export async function getFavorites(): Promise<{ film: FilmRef; saved_at: number }[]> {
  const result = await request<{ items: { film: FilmRef; saved_at: number }[] }>(
    "/api/me/favorites",
  );
  return result.items;
}

export async function saveFavorite(film: FilmRef): Promise<void> {
  await request("/api/me/favorites", {
    ...body({ film }),
    method: "PUT",
  });
}

export async function removeFavorite(id: string): Promise<void> {
  await request(`/api/me/favorites?id=${encodeURIComponent(id)}`, { method: "DELETE" });
}

export async function getProgress(id?: string): Promise<ProgressEntry[]> {
  const suffix = id === undefined ? "" : `?id=${encodeURIComponent(id)}`;
  const result = await request<{ items: ProgressEntry[] }>(`/api/me/progress${suffix}`);
  return result.items;
}

export async function saveProgress(
  film: FilmRef,
  episode: { slug: string; name: string },
  position: number,
  duration: number,
  keepalive = false,
): Promise<void> {
  await request("/api/me/progress", {
    ...body({ film, episode, position, duration }),
    method: "PUT",
    keepalive,
  });
}

export async function removeProgress(id: string): Promise<void> {
  await request(`/api/me/progress?id=${encodeURIComponent(id)}`, { method: "DELETE" });
}

/** Removes every saved position of the signed-in account, including those no list shows. */
export async function clearProgress(): Promise<void> {
  await request("/api/me/progress?all=1", { method: "DELETE" });
}

export function toFilmRef(movie: IMovie): FilmRef {
  return {
    id: movie.slug,
    source: movie.source,
    title: movie.name,
    // Inside the Discord Activity the adapters hand out proxied addresses; the account keeps
    // the original ones so they work everywhere, including on the user's Discord profile.
    poster: originalUrl(movie.poster_url),
    banner: originalUrl(movie.thumb_url),
    genres: movie.category.map((genre) => ({ slug: genre.slug, name: genre.name })),
  };
}
