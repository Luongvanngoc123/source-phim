import { useSyncExternalStore } from "react";
import type { DiscordSDK } from "@discord/embedded-app-sdk";
import { AccountError, activityLogin, getDiscordStatus, setBearerSession } from "./account";
import type { User, WatchingPresence } from "./account";

/**
 * Animora inside Discord: the site loaded as an Activity at `https://<client_id>.discordsays.com`.
 *
 * Every request leaves through Discord's proxy, so other hosts are reached through the URL
 * mappings below, the session comes from Discord instead of a cookie, and what is being watched
 * is shown on the user's Discord profile with `setActivity`.
 */

/** The engine's own hosts, served by the Activity's root mapping. */
const ENGINE_HOSTS = ["phim.lvn123.site", "cdn1.lvn123.site"];
const ENGINE_ORIGIN = "https://phim.lvn123.site";

/** Portal URL mappings, longest prefix first; the last two only rewrite the engine's hosts. */
export const ACTIVITY_URL_MAPPINGS: { prefix: string; target: string }[] = [
  { prefix: "/ext/lh3", target: "lh3.googleusercontent.com" },
  { prefix: "/ext/discordcdn", target: "cdn.discordapp.com" },
  { prefix: "/ext/phimapi", target: "phimapi.com" },
  { prefix: "/ext/phimimg", target: "phimimg.com" },
  { prefix: "/ext/kkphimplayer6/{sub}", target: "{sub}.kkphimplayer6.com" },
  { prefix: "/ext/kkphimplayer7/{sub}", target: "{sub}.kkphimplayer7.com" },
  { prefix: "/ext/kvp726/{sub}", target: "{sub}.kvp726.com" },
  { prefix: "/", target: "cdn1.lvn123.site" },
  { prefix: "/", target: "phim.lvn123.site" },
];

/** The mappings to other hosts; the engine's hosts become relative paths instead. */
const EXTERNAL_MAPPINGS = ACTIVITY_URL_MAPPINGS.filter((mapping) => mapping.prefix !== "/");
const TOKEN = /\{([a-z]+)\}/g;

function escapeRegExp(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** `{name}` tokens capture what the SDK captures: a run of word characters and dashes. */
function templatePattern(template: string): RegExp {
  const parts = template.split(TOKEN);
  const source = parts
    .map((part, index) => (index % 2 === 1 ? `(?<${part}>[\\w-]+)` : escapeRegExp(part)))
    .join("");
  return new RegExp(`^${source}`);
}

function fill(template: string, groups: Record<string, string> | undefined): string | null {
  let missing = false;
  const value = template.replace(TOKEN, (_, name: string) => {
    const replacement = groups?.[name];
    if (replacement === undefined) missing = true;
    return replacement ?? "";
  });
  return missing ? null : value;
}

/**
 * Discord launches the Activity with `frame_id` and friends in the query. Next.js routing drops
 * the query later, and the SDK cannot start without it, so it is captured when this loads.
 */
const initialSearch = typeof window === "undefined" ? "" : window.location.search;
const activity =
  typeof window !== "undefined" &&
  window.location.hostname.endsWith(".discordsays.com") &&
  new URLSearchParams(initialSearch).has("frame_id");

export function isDiscordActivity(): boolean {
  return activity;
}

function parse(url: string): URL | null {
  try {
    return new URL(url);
  } catch {
    return null;
  }
}

/**
 * The address the Activity loads `url` from: the engine's hosts as a relative path, a mapped
 * host under its proxy prefix, anything else unchanged. Outside Discord it is `url` itself.
 */
export function activityUrl(url: string): string {
  if (!activity || !url) return url;
  const parsed = parse(url);
  if (!parsed || (parsed.protocol !== "https:" && parsed.protocol !== "http:")) return url;
  const rest = `${parsed.pathname}${parsed.search}${parsed.hash}`;
  if (ENGINE_HOSTS.includes(parsed.hostname)) return rest;
  for (const mapping of EXTERNAL_MAPPINGS) {
    const match = new RegExp(`${templatePattern(mapping.target).source}$`).exec(parsed.host);
    if (!match) continue;
    const prefix = fill(mapping.prefix, match.groups);
    if (prefix === null) continue;
    return `https://${window.location.host}${prefix.replace(/\/$/, "")}${rest}`;
  }
  return url;
}

/**
 * The inverse of `activityUrl`: the absolute address a rewritten URL stands for, so what is kept
 * on the account or shown on Discord works anywhere. Outside Discord it is `url` itself.
 */
export function originalUrl(url: string): string {
  if (!activity || !url) return url;
  if (url.startsWith("/") && !url.startsWith("//")) return `${ENGINE_ORIGIN}${url}`;
  const parsed = parse(url);
  if (!parsed || parsed.host !== window.location.host) return url;
  const rest = `${parsed.pathname}${parsed.search}${parsed.hash}`;
  for (const mapping of EXTERNAL_MAPPINGS) {
    const match = new RegExp(`${templatePattern(mapping.prefix).source}(?=/|$)`).exec(
      parsed.pathname,
    );
    if (!match) continue;
    const host = fill(mapping.target, match.groups);
    if (host === null) continue;
    return `https://${host}${rest.slice(match[0].length) || "/"}`;
  }
  return `${ENGINE_ORIGIN}${rest}`;
}

/** Thrown when the engine has no Discord application configured. */
export class DiscordActivityError extends Error {
  readonly code: "not_activity" | "discord_not_configured";

  constructor(code: "not_activity" | "discord_not_configured") {
    super(code);
    this.name = "DiscordActivityError";
    this.code = code;
  }
}

type ActivityStatus = "idle" | "pending" | "ready" | "failed";

let status: ActivityStatus = "idle";
const listeners = new Set<() => void>();

function setStatus(next: ActivityStatus): void {
  status = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Where signing in through Discord stands; "idle" outside the Activity. */
export function useDiscordActivityStatus(): ActivityStatus {
  return useSyncExternalStore<ActivityStatus>(
    subscribe,
    () => status,
    () => "idle",
  );
}

let patched = false;

/** The SDK reads its launch parameters from the query, which routing may have dropped. */
async function connect(): Promise<{ sdk: DiscordSDK; clientId: string }> {
  // Loaded on demand so the SDK stays out of the site's bundle for everyone outside Discord.
  const { DiscordSDK: Sdk, patchUrlMappings } = await import("@discord/embedded-app-sdk");
  if (!patched) {
    patched = true;
    patchUrlMappings(ACTIVITY_URL_MAPPINGS, { patchSrcAttributes: true });
  }
  const discord = await getDiscordStatus();
  if (!discord.enabled || !discord.client_id) {
    throw new DiscordActivityError("discord_not_configured");
  }
  class ActivitySdk extends Sdk {
    _getSearch(): string {
      return initialSearch;
    }
  }
  const sdk = new ActivitySdk(discord.client_id);
  await sdk.ready();
  return { sdk, clientId: discord.client_id };
}

let connection: Promise<{ sdk: DiscordSDK; clientId: string }> | null = null;
let signIn: Promise<User> | null = null;
let presenceSdk: DiscordSDK | null = null;

/**
 * Sign in with the Discord account running the Activity and keep the session as a bearer
 * token. Runs once per page load; after a failure, the next call tries again.
 */
export function startDiscordActivity(): Promise<User> {
  if (!activity) return Promise.reject(new DiscordActivityError("not_activity"));
  signIn ??= (async () => {
    setStatus("pending");
    connection ??= connect();
    let sdk: DiscordSDK;
    let clientId: string;
    try {
      ({ sdk, clientId } = await connection);
    } catch (error: unknown) {
      connection = null;
      throw error;
    }
    let presenceScope = true;
    let code: string;
    try {
      ({ code } = await sdk.commands.authorize({
        client_id: clientId,
        response_type: "code",
        state: "",
        prompt: "none",
        scope: ["identify", "rpc.activities.write"],
      }));
    } catch {
      presenceScope = false;
      ({ code } = await sdk.commands.authorize({
        client_id: clientId,
        response_type: "code",
        state: "",
        prompt: "none",
        scope: ["identify"],
      }));
    }
    const session = await activityLogin(code);
    const auth = await sdk.commands.authenticate({ access_token: session.access_token });
    setBearerSession(session.session_token);
    presenceSdk =
      presenceScope && auth.scopes.includes("rpc.activities.write") ? sdk : null;
    flushPresence();
    return session.user;
  })().then(
    (user) => {
      setStatus("ready");
      return user;
    },
    (error: unknown) => {
      signIn = null;
      setStatus("failed");
      throw error;
    },
  );
  return signIn;
}

/** Forget the Discord session after signing out; the next sign-in asks Discord again. */
export function endDiscordActivitySession(): void {
  setBearerSession(null);
  signIn = null;
  presenceSdk = null;
  setStatus("idle");
}

/** Why signing in through Discord failed, in Vietnamese. */
export function discordActivityErrorMessage(error: unknown): string {
  if (error instanceof DiscordActivityError) {
    return "Máy chủ chưa bật đăng nhập Discord.";
  }
  if (error instanceof AccountError) {
    if (error.code === "invalid_code") return "Discord từ chối đăng nhập. Vui lòng thử lại.";
    if (error.code === "discord_unreachable") return "Không kết nối được Discord. Vui lòng thử lại.";
    if (error.code === "rate_limited") return "Bạn thao tác quá nhanh. Vui lòng thử lại sau.";
  }
  return "Không thể đăng nhập bằng Discord. Vui lòng thử lại.";
}

type PresenceInput = Omit<WatchingPresence, "updated_at">;
type ActivityPayload = Parameters<DiscordSDK["commands"]["setActivity"]>[0]["activity"];

/** Discord allows about five activity updates in 20 seconds. */
const PRESENCE_INTERVAL_MS = 5000;
const WATCHING = 3;

let latest: { presence: PresenceInput | null; at: number } = { presence: null, at: 0 };
let lastSentAt = 0;
let presenceTimer: ReturnType<typeof setTimeout> | null = null;
let presenceWarned = false;

function clip(text: string, max = 128): string {
  return text.length > max ? `${text.slice(0, max - 1)}…` : text;
}

function toActivity(presence: PresenceInput | null, at: number): ActivityPayload {
  if (!presence) return { type: WATCHING, details: "Đang chọn phim", state: "Animora" };
  const title = clip(presence.film_title || "Animora");
  const episode = presence.episode_name || "Animora";
  const payload: NonNullable<ActivityPayload> = {
    type: WATCHING,
    details: title,
    state: clip(presence.playing ? episode : `${episode} • Tạm dừng`),
  };
  if (presence.playing && presence.duration > 0) {
    const start = Math.round(at / 1000 - presence.position);
    payload.timestamps = { start, end: start + Math.round(presence.duration) };
  }
  const poster = originalUrl(presence.film_poster);
  if (poster.startsWith("https://")) {
    payload.assets = { large_image: poster, large_text: title };
  }
  return payload;
}

function sendPresence(): void {
  presenceTimer = null;
  const sdk = presenceSdk;
  if (!sdk) return;
  lastSentAt = Date.now();
  void sdk.commands
    .setActivity({ activity: toActivity(latest.presence, latest.at) })
    .catch((error: unknown) => {
      if (presenceWarned) return;
      presenceWarned = true;
      console.warn("Discord setActivity failed", error);
    });
}

/** Send the latest state now or when the rate limit allows, never more than once per wait. */
function flushPresence(): void {
  if (!presenceSdk || presenceTimer !== null) return;
  const wait = Math.max(0, lastSentAt + PRESENCE_INTERVAL_MS - Date.now());
  presenceTimer = setTimeout(sendPresence, wait);
}

/**
 * Show what is being watched on the Discord profile of the user running the Activity; `null`
 * shows them browsing. Does nothing outside Discord or when Discord refused the permission.
 */
export function setDiscordPresence(presence: PresenceInput | null): void {
  if (!activity) return;
  latest = { presence, at: Date.now() };
  flushPresence();
}
