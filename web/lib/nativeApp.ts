import type { FilmRef } from "@/lib/account";
import type { HdxSource } from "@/types/engine";
import type { SkipSegment } from "@/lib/skip";

/**
 * Client for the Animora Android app. The app shows this site in a WebView and injects
 * `AnimoraNative`, a web message channel to its native player. Outside the app every export
 * here is inert: `isAnimoraApp()` is false and nothing touches the page.
 */

export interface EpisodeRef {
  slug: string;
  name: string;
}

export type StreamJson =
  | { kind: "hls"; url: string; adFilter: boolean }
  | { kind: "hdx"; server: string; sources: HdxSource[]; defaultIndex: number };

export interface PlayRequest {
  requestId: string;
  film: FilmRef;
  episode: EpisodeRef;
  title: string;
  poster: string | null;
  startAt: number | null;
  autoNext: boolean;
  next: EpisodeRef | null;
  stream: StreamJson;
  /** Skip-intro segments for this episode; empty when none are known. */
  skipSegments: SkipSegment[];
  /** Whether the native player seeks past segments on its own (from `animora-skip-auto`). */
  autoSkip: boolean;
}

export interface PlayerClosed {
  requestId: string;
  position: number;
  duration: number;
  ended: boolean;
  /** The viewer chose the next episode, or the player moved on to it by itself. */
  next: boolean;
}

export class NativePlayerError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "NativePlayerError";
  }
}

interface NativeChannel {
  postMessage(message: string): void;
  onmessage: ((event: { data: unknown }) => void) | null;
}

function channel(): NativeChannel | null {
  if (typeof window === "undefined") return null;
  const native = (window as Window & { AnimoraNative?: Partial<NativeChannel> }).AnimoraNative;
  return native && typeof native.postMessage === "function" ? (native as NativeChannel) : null;
}

export function isAnimoraApp(): boolean {
  return (
    typeof navigator !== "undefined" &&
    navigator.userAgent.includes("AnimoraApp/") &&
    channel() !== null
  );
}

/** The app version from the `AnimoraApp/<version>` user-agent suffix, e.g. [1, 2, 3]. */
export function animoraAppVersion(userAgent: string): number[] | null {
  const match = /AnimoraApp\/(\d+(?:\.\d+)*)/.exec(userAgent);
  return match ? match[1].split(".").map(Number) : null;
}

function versionAtLeast(version: number[], minimum: number[]): boolean {
  for (let index = 0; index < minimum.length; index += 1) {
    const part = version[index] ?? 0;
    if (part !== minimum[index]) return part > minimum[index];
  }
  return true;
}

/** Motchill films reach the app's player from this version on; older apps refuse them. */
const MOTCHILL_MIN_VERSION = [1, 2, 3];

/** Whether the app's player accepts a film from `source`. Only meaningful inside the app. */
export function nativePlaysSource(source: FilmRef["source"]): boolean {
  if (source !== "mc") return true;
  if (typeof navigator === "undefined") return false;
  const version = animoraAppVersion(navigator.userAgent);
  return version !== null && versionAtLeast(version, MOTCHILL_MIN_VERSION);
}

/**
 * Whether a film from `source` plays in the app's player, which then reports progress and
 * presence itself. False on the web and for films an older app cannot play.
 */
export function nativePlayerActive(source: FilmRef["source"]): boolean {
  return isAnimoraApp() && nativePlaysSource(source);
}

type Message = Record<string, unknown>;

const helloWaiters = new Set<(features: string[]) => void>();
const pendingPlays = new Map<
  string,
  {
    onOpened?: () => void;
    resolve: (closed: PlayerClosed) => void;
    reject: (error: Error) => void;
  }
>();
let installed: NativeChannel | null = null;

function finiteOr(value: unknown, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

function dispatch(message: Message): void {
  const requestId = typeof message.requestId === "string" ? message.requestId : "";
  switch (message.type) {
    case "hello": {
      const features = Array.isArray(message.features)
        ? message.features.filter((item): item is string => typeof item === "string")
        : [];
      const waiters = [...helloWaiters];
      helloWaiters.clear();
      waiters.forEach((resolve) => resolve(features));
      break;
    }
    case "player-opened":
      pendingPlays.get(requestId)?.onOpened?.();
      break;
    case "player-closed": {
      const pending = pendingPlays.get(requestId);
      if (!pending) break;
      pendingPlays.delete(requestId);
      pending.resolve({
        requestId,
        position: Math.max(0, finiteOr(message.position, 0)),
        duration: Math.max(0, finiteOr(message.duration, 0)),
        ended: message.ended === true,
        next: message.next === true,
      });
      break;
    }
    case "player-error": {
      const pending = pendingPlays.get(requestId);
      if (!pending) break;
      pendingPlays.delete(requestId);
      pending.reject(
        new NativePlayerError(
          typeof message.message === "string" && message.message
            ? message.message
            : "Trình phát của ứng dụng không mở được tập này.",
        ),
      );
      break;
    }
    default:
      break;
  }
}

/** The one handler for every reply from the app, installed on first use. */
function connect(): NativeChannel {
  const native = isAnimoraApp() ? channel() : null;
  if (!native) throw new NativePlayerError("Không ở trong ứng dụng Animora.");
  if (installed !== native) {
    native.onmessage = (event) => {
      if (typeof event.data !== "string") return;
      let parsed: unknown;
      try {
        parsed = JSON.parse(event.data);
      } catch {
        return;
      }
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        dispatch(parsed as Message);
      }
    };
    installed = native;
  }
  return native;
}

function newRequestId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}

/** Features the app supports, e.g. ["player"]; empty when it does not answer within 2 s. */
export function hello(): Promise<string[]> {
  let native: NativeChannel;
  try {
    native = connect();
  } catch {
    return Promise.resolve([]);
  }
  return new Promise((resolve) => {
    const done = (features: string[]) => {
      clearTimeout(timer);
      helloWaiters.delete(done);
      resolve(features);
    };
    const timer = setTimeout(() => done([]), 2000);
    helloWaiters.add(done);
    native.postMessage(JSON.stringify({ type: "hello" }));
  });
}

/**
 * Hand one episode to the app's player. Resolves when that player closes; rejects when the
 * app refuses the request.
 */
export function playNative(
  request: Omit<PlayRequest, "requestId">,
  onOpened?: () => void,
): Promise<PlayerClosed> {
  let native: NativeChannel;
  try {
    native = connect();
  } catch (error) {
    return Promise.reject(error);
  }
  const requestId = newRequestId();
  const message = { type: "play", request: { requestId, ...request } satisfies PlayRequest };
  return new Promise((resolve, reject) => {
    pendingPlays.set(requestId, { onOpened, resolve, reject });
    try {
      native.postMessage(JSON.stringify(message));
    } catch {
      pendingPlays.delete(requestId);
      reject(new NativePlayerError("Không gửi được yêu cầu tới trình phát của ứng dụng."));
    }
  });
}
