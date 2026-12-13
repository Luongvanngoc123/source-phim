import { useCallback, useEffect, useRef, useState } from "react";
import { clearPresence, getProgress, saveProgress, updatePresence } from "@/lib/account";
import type { FilmRef, ProgressEntry } from "@/lib/account";
import { useAuth } from "@/context/AuthContext";
import { setDiscordPresence } from "@/lib/discordActivity";
import { isAnimoraApp, nativePlaysSource } from "@/lib/nativeApp";

const STORAGE_KEY = "animora_progress";
/** The one episode being watched right now, written every second for an exact resume. */
const LIVE_STORAGE_KEY = "animora_live_progress";
const MAX_FILMS = 100;
const STORE_EVENT = "animora-progress-changed";
const REMOTE_PROGRESS_TTL_MS = 60_000;

const remoteProgressCache = new Map<string, { expires: number; entries: ProgressEntry[] }>();
const remoteProgressInFlight = new Map<string, Promise<ProgressEntry[]>>();

function remoteCacheKey(userId: number, filmId: string): string {
  return `${userId}:${filmId}`;
}

function getCachedRemoteProgress(userId: number, filmId: string): ProgressEntry[] | null {
  const cacheKey = remoteCacheKey(userId, filmId);
  const cached = remoteProgressCache.get(cacheKey);
  if (!cached) return null;
  if (cached.expires <= Date.now()) {
    remoteProgressCache.delete(cacheKey);
    return null;
  }
  return cached.entries;
}

function upsertCachedRemoteProgress(userId: number, entry: ProgressEntry): void {
  const cacheKey = remoteCacheKey(userId, entry.film.id);
  const cached = remoteProgressCache.get(cacheKey);
  if (!cached) return;
  if (cached.expires <= Date.now()) {
    remoteProgressCache.delete(cacheKey);
    return;
  }
  const next = cached.entries.slice();
  const index = next.findIndex((item) => item.episode.slug === entry.episode.slug);
  if (index >= 0) next[index] = entry;
  else next.push(entry);
  remoteProgressCache.set(cacheKey, {
    expires: Date.now() + REMOTE_PROGRESS_TTL_MS,
    entries: next,
  });
}

function invalidateRemoteProgress(filmId?: string): void {
  if (filmId === undefined) {
    remoteProgressCache.clear();
    remoteProgressInFlight.clear();
    return;
  }
  const suffix = `:${filmId}`;
  for (const cacheKey of remoteProgressCache.keys()) {
    if (cacheKey.endsWith(suffix)) remoteProgressCache.delete(cacheKey);
  }
  for (const cacheKey of remoteProgressInFlight.keys()) {
    if (cacheKey.endsWith(suffix)) remoteProgressInFlight.delete(cacheKey);
  }
}

function fetchRemoteProgress(userId: number, filmId: string): Promise<ProgressEntry[]> {
  const cached = getCachedRemoteProgress(userId, filmId);
  if (cached) return Promise.resolve(cached);
  const cacheKey = remoteCacheKey(userId, filmId);
  const pending = remoteProgressInFlight.get(cacheKey);
  if (pending) return pending;
  const started = getProgress(filmId)
    .then((entries) => {
      remoteProgressCache.set(cacheKey, {
        expires: Date.now() + REMOTE_PROGRESS_TTL_MS,
        entries,
      });
      return entries;
    })
    .finally(() => {
      if (remoteProgressInFlight.get(cacheKey) === started) {
        remoteProgressInFlight.delete(cacheKey);
      }
    });
  remoteProgressInFlight.set(cacheKey, started);
  return started;
}

/** Warm per-film watch progress ahead of navigating into the watch page. */
export function prefetchFilmProgress(userId: number, filmId: string): void {
  void fetchRemoteProgress(userId, filmId).catch(() => undefined);
}

type StoredProgress = Record<string, ProgressEntry[]>;

function readStore(): StoredProgress {
  if (typeof window === "undefined") return {};
  try {
    const value: unknown = JSON.parse(window.localStorage.getItem(STORAGE_KEY) ?? "{}");
    if (!value || typeof value !== "object" || Array.isArray(value)) return {};
    return value as StoredProgress;
  } catch {
    return {};
  }
}

function writeStore(store: StoredProgress): void {
  if (typeof window === "undefined") return;
  try {
    const ids = Object.keys(store).sort((a, b) => {
      const aTime = Math.max(...(store[a] ?? []).map((entry) => entry.updated_at), 0);
      const bTime = Math.max(...(store[b] ?? []).map((entry) => entry.updated_at), 0);
      return bTime - aTime;
    });
    const limited: StoredProgress = {};
    for (const id of ids.slice(0, MAX_FILMS)) limited[id] = store[id];
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(limited));
    window.dispatchEvent(new Event(STORE_EVENT));
  } catch {
    // Storage can be disabled or full; playback remains usable without persistence.
  }
}

function updateLocal(entry: ProgressEntry): void {
  const store = readStore();
  const entries = store[entry.film.id] ?? [];
  const index = entries.findIndex((item) => item.episode.slug === entry.episode.slug);
  if (index >= 0) entries[index] = entry;
  else entries.push(entry);
  store[entry.film.id] = entries;
  writeStore(store);
}

export function getLocalProgress(): ProgressEntry[] {
  return Object.values(readStore())
    .flat()
    .sort((a, b) => b.updated_at - a.updated_at);
}
export function latestFilmProgress(entries: ProgressEntry[]): ProgressEntry[] {
  const latest = new Map<string, ProgressEntry>();
  for (const entry of entries) {
    const previous = latest.get(entry.film.id);
    if (!previous || entry.updated_at > previous.updated_at) latest.set(entry.film.id, entry);
  }
  return [...latest.values()].sort((a, b) => b.updated_at - a.updated_at);
}

/** Forget everything this browser keeps about what was watched. */
export function clearLocalProgress(): void {
  invalidateRemoteProgress();
  if (typeof window === "undefined") return;
  window.localStorage.removeItem(STORAGE_KEY);
  window.localStorage.removeItem(LIVE_STORAGE_KEY);
  window.dispatchEvent(new Event(STORE_EVENT));
}

let syncedUserId: number | null = null;

export async function syncLocalProgress(userId: number): Promise<void> {
  if (syncedUserId === userId) return;
  const entries = getLocalProgress();
  if (entries.length === 0) {
    syncedUserId = userId;
    return;
  }
  try {
    for (const entry of entries) {
      await saveProgress(entry.film, entry.episode, entry.position, entry.duration);
    }
    clearLocalProgress();
    syncedUserId = userId;
  } catch {
    // Keep browser progress so a transient failure can be retried after the next sign-in.
  }
}

type LiveProgress = { owner: string; entry: ProgressEntry };

function readLive(): LiveProgress | null {
  if (typeof window === "undefined") return null;
  try {
    const value: unknown = JSON.parse(window.localStorage.getItem(LIVE_STORAGE_KEY) ?? "null");
    if (!value || typeof value !== "object" || Array.isArray(value)) return null;
    const record = value as { owner?: unknown; entry?: unknown };
    if (typeof record.owner !== "string" || !record.entry || typeof record.entry !== "object") {
      return null;
    }
    const entry = record.entry as Partial<ProgressEntry>;
    if (!entry.film || !entry.episode) return null;
    return { owner: record.owner, entry: entry as ProgressEntry };
  } catch {
    return null;
  }
}

function writeLive(owner: string, entry: ProgressEntry): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(LIVE_STORAGE_KEY, JSON.stringify({ owner, entry }));
  } catch {
    // Storage can be disabled or full; playback remains usable without persistence.
  }
}

/**
 * Forget one film in this browser: its entries in the visitor store and, when it is the
 * film watched last, the exact position kept for a reload. Removing a film from the history
 * calls this, or opening the film again would still resume where it was left.
 */
export function removeLocalProgress(filmId: string): void {
  invalidateRemoteProgress(filmId);
  if (typeof window === "undefined") return;
  const store = readStore();
  if (filmId in store) {
    delete store[filmId];
    writeStore(store);
  }
  if (readLive()?.entry.film.id === filmId) {
    try {
      window.localStorage.removeItem(LIVE_STORAGE_KEY);
    } catch {
      // Storage can be disabled; there is then nothing kept to forget.
    }
  }
}

function resumePosition(entry: ProgressEntry | undefined): number | undefined {
  if (!entry || entry.position < 1) return undefined;
  if (entry.duration > 0 && entry.duration - entry.position < 5) return undefined;
  return entry.position;
}

function pickResumePosition(
  entries: ProgressEntry[],
  owner: string,
  filmId: string,
  episodeSlug: string,
): number | undefined {
  const stored = entries.find((item) => item.episode.slug === episodeSlug);
  const live = readLive();
  const liveEntry =
    live &&
    live.owner === owner &&
    live.entry.film.id === filmId &&
    live.entry.episode.slug === episodeSlug
      ? live.entry
      : undefined;
  const chosen =
    liveEntry && (!stored || liveEntry.updated_at + 60 >= stored.updated_at)
      ? liveEntry
      : stored;
  return resumePosition(chosen);
}

/**
 * Whether the app's own player plays `film` and so reports its presence. False on the web,
 * and inside an app too old for the film's source, where this page's player runs instead.
 */
function nativeReports(film: FilmRef | undefined): boolean {
  return isAnimoraApp() && (!film || nativePlaysSource(film.source));
}

export function useWatchProgress(
  film: FilmRef | undefined,
  episode: { slug: string; name: string } | undefined,
): {
  ready: boolean;
  startAt: number | undefined;
  report(position: number, duration: number, urgent?: boolean, playing?: boolean): void;
  /**
   * The position the app's own player stopped at. Saved like a report but never sets
   * presence: that player reports presence itself and has already cleared it.
   */
  recordFinal(position: number, duration: number): void;
} {
  const { user, loading: authLoading } = useAuth();
  // The saved position belongs to one account (or the browser), film and episode. Readiness
  // is derived from that key, so a render with new inputs never reports the previous
  // episode as ready and the player is built exactly once.
  const key =
    authLoading || !film || !episode ? null : `${user?.id ?? "local"}:${film.id}:${episode.slug}`;
  const [loaded, setLoaded] = useState<{ key: string; startAt: number | undefined } | null>(null);
  const pendingRef = useRef<ProgressEntry | undefined>(undefined);
  const lastWriteRef = useRef(0);
  const writeTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const lastPresenceRef = useRef<{
    at: number;
    playing: boolean;
    filmId: string;
    episodeSlug: string;
  } | null>(null);
  const presenceClosedRef = useRef(false);
  const currentRef = useRef({ film, episode, user });
  currentRef.current = { film, episode, user };

  useEffect(() => {
    if (key === null || !film || !episode) return undefined;
    const owner = user ? String(user.id) : "local";
    if (!user) {
      const entries = readStore()[film.id] ?? [];
      setLoaded({ key, startAt: pickResumePosition(entries, owner, film.id, episode.slug) });
      return undefined;
    }
    const cached = getCachedRemoteProgress(user.id, film.id);
    if (cached) {
      setLoaded({ key, startAt: pickResumePosition(cached, owner, film.id, episode.slug) });
      return undefined;
    }
    let active = true;
    void fetchRemoteProgress(user.id, film.id)
      .catch(() => [] as ProgressEntry[])
      .then((entries) => {
        if (active) {
          setLoaded({ key, startAt: pickResumePosition(entries, owner, film.id, episode.slug) });
        }
      });
    return () => {
      active = false;
    };
  }, [key]);

  const flush = useCallback(async (keepalive = false) => {
    const pending = pendingRef.current;
    if (!pending) return;
    pendingRef.current = undefined;
    lastWriteRef.current = Date.now();
    const activeUser = currentRef.current.user;
    if (activeUser) {
      upsertCachedRemoteProgress(activeUser.id, pending);
      try {
        await saveProgress(
          pending.film,
          pending.episode,
          pending.position,
          pending.duration,
          keepalive,
        );
        upsertCachedRemoteProgress(activeUser.id, pending);
      } catch {
        if (!pendingRef.current) pendingRef.current = pending;
      }
    } else {
      updateLocal(pending);
    }
  }, []);

  const scheduleFlush = useCallback(() => {
    if (writeTimerRef.current) return;
    const wait = Math.max(0, 10000 - (Date.now() - lastWriteRef.current));
    writeTimerRef.current = setTimeout(() => {
      writeTimerRef.current = null;
      void flush();
    }, wait);
  }, [flush]);

  const report = useCallback(
    (position: number, duration: number, urgent = false, playing?: boolean) => {
      const current = currentRef.current;
      if (!current.film || !current.episode || !Number.isFinite(position)) return;
      const entry: ProgressEntry = {
        film: current.film,
        episode: current.episode,
        position: Math.max(0, position),
        duration: Number.isFinite(duration) ? duration : 0,
        updated_at: Math.floor(Date.now() / 1000),
      };
      writeLive(current.user ? String(current.user.id) : "local", entry);
      if (current.user) {
        upsertCachedRemoteProgress(current.user.id, entry);
      }
      pendingRef.current = entry;
      if (urgent) {
        if (writeTimerRef.current !== null) {
          clearTimeout(writeTimerRef.current);
          writeTimerRef.current = null;
        }
        void flush(true);
      } else {
        scheduleFlush();
      }

      if (current.user && !presenceClosedRef.current) {
        const isPlaying = playing ?? true;
        const now = Date.now();
        const prev = lastPresenceRef.current;
        const episodeChanged =
          !prev || prev.filmId !== current.film.id || prev.episodeSlug !== current.episode.slug;
        const playingFlipped = prev !== null && prev.playing !== isPlaying;
        const due = !prev || now - prev.at >= 10000;
        if (urgent || playingFlipped || episodeChanged || due) {
          lastPresenceRef.current = {
            at: now,
            playing: isPlaying,
            filmId: current.film.id,
            episodeSlug: current.episode.slug,
          };
          const presence = {
            film_id: current.film.id,
            film_title: current.film.title,
            film_poster: current.film.poster || current.film.banner || "",
            episode_slug: current.episode.slug,
            episode_name: current.episode.name,
            position: entry.position,
            duration: entry.duration,
            playing: isPlaying,
          };
          void updatePresence(presence, urgent).catch(() => undefined);
          setDiscordPresence(presence);
        }
      }
    },
    [flush, scheduleFlush],
  );

  const recordFinal = useCallback(
    (position: number, duration: number) => {
      const current = currentRef.current;
      if (!current.film || !current.episode || !Number.isFinite(position)) return;
      const entry: ProgressEntry = {
        film: current.film,
        episode: current.episode,
        position: Math.max(0, position),
        duration: Number.isFinite(duration) ? Math.max(0, duration) : 0,
        updated_at: Math.floor(Date.now() / 1000),
      };
      const owner = current.user ? String(current.user.id) : "local";
      writeLive(owner, entry);
      if (current.user) {
        upsertCachedRemoteProgress(current.user.id, entry);
      }
      if (writeTimerRef.current !== null) {
        clearTimeout(writeTimerRef.current);
        writeTimerRef.current = null;
      }
      pendingRef.current = entry;
      void flush();
      // Playing the episode again resumes from here.
      const entryKey = `${owner}:${entry.film.id}:${entry.episode.slug}`;
      setLoaded((previous) =>
        previous?.key === entryKey ? { key: entryKey, startAt: resumePosition(entry) } : previous,
      );
    },
    [flush],
  );

  useEffect(() => {
    presenceClosedRef.current = false;
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        if (writeTimerRef.current !== null) {
          clearTimeout(writeTimerRef.current);
          writeTimerRef.current = null;
        }
        void flush(true);
      }
    };
    const onPageHide = () => {
      presenceClosedRef.current = true;
      if (writeTimerRef.current !== null) {
        clearTimeout(writeTimerRef.current);
        writeTimerRef.current = null;
      }
      void flush(true);
      // When the app's player owns presence the page never sets it.
      if (currentRef.current.user && !nativeReports(currentRef.current.film)) {
        void clearPresence(true).catch(() => undefined);
        setDiscordPresence(null);
      }
    };
    const onPageShow = () => {
      presenceClosedRef.current = false;
    };
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pagehide", onPageHide);
    window.addEventListener("pageshow", onPageShow);
    return () => {
      presenceClosedRef.current = true;
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pagehide", onPageHide);
      window.removeEventListener("pageshow", onPageShow);
      if (writeTimerRef.current !== null) {
        clearTimeout(writeTimerRef.current);
        writeTimerRef.current = null;
      }
      void flush(true);
      if (currentRef.current.user && !nativeReports(currentRef.current.film)) {
        void clearPresence(true).catch(() => undefined);
        setDiscordPresence(null);
      }
    };
  }, [flush]);
  const ready = key !== null && loaded?.key === key;
  return { ready, startAt: ready ? loaded.startAt : undefined, report, recordFinal };
}
