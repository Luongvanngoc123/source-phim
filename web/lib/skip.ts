import { API_BASE } from "./engine";

/** One stretch of an episode the viewer may want to jump past. */
export type SkipSegment = {
  type: "intro" | "recap" | "outro";
  start: number;
  end: number;
};

/** The engine's `/api/skip` and `/api/skip/detect` share this shape. */
interface SkipResponse {
  success?: boolean;
  cached?: boolean;
  segments?: Array<{ type?: string; start?: number; end?: number; source?: string }>;
}

/** localStorage flag for auto-skip; default OFF. Shared by the player and the native bridge. */
export const SKIP_AUTO_KEY = "animora-skip-auto";

/** The player's floating control labels. */
export const SKIP_LABEL = "Bỏ qua giới thiệu";
export const SKIP_UNDO_LABEL = "Hoàn tác";

const SEGMENT_TYPES: Record<string, true> = { intro: true, recap: true, outro: true };

export interface SkipArgs {
  /** Which engine source answers: AnimeVietSub anime or KKPhim. */
  source: "avs" | "kk";
  id: string;
  /** Episode number; the caller converts the label with {@link episodeNumber}. */
  ep: number;
  /** Episode duration in seconds; sharpens AniSkip matching. */
  dur?: number;
  /** kk identity, surfaced by the KKPhim detail. */
  imdb?: string;
  tmdb?: number;
  season?: number;
  /** True for multi-episode titles: enables the fingerprint fallback. */
  multiEpisode?: boolean;
  /** Current episode's playable media URL for the fingerprint fallback. */
  cur?: string;
  /** An adjacent episode's playable media URL. */
  adj?: string;
  /** How the engine should fetch/decode `cur`/`adj`. */
  kind?: "hls" | "avs";
}

/**
 * The leading integer of an episode label ("01" → 1, "Tập 12" → 12, "1265_END" → 1265).
 * Non-numeric labels return `null` and the caller skips skip-intro for that episode.
 */
export function episodeNumber(label: string): number | null {
  const match = label.match(/\d+/);
  if (!match) return null;
  const value = Number.parseInt(match[0], 10);
  return Number.isFinite(value) ? value : null;
}

function parseSegments(body: SkipResponse): SkipSegment[] {
  if (!Array.isArray(body.segments)) return [];
  const out: SkipSegment[] = [];
  for (const raw of body.segments) {
    const type = raw.type;
    if (typeof type !== "string" || !SEGMENT_TYPES[type]) continue;
    const start = raw.start;
    const end = raw.end;
    if (typeof start !== "number" || typeof end !== "number") continue;
    if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) continue;
    out.push({ type: type as SkipSegment["type"], start, end });
  }
  return out;
}

async function fetchSegments(path: string): Promise<SkipSegment[]> {
  const response = await fetch(`${API_BASE}${path}`);
  if (!response.ok) return [];
  const body = (await response.json()) as SkipResponse;
  return parseSegments(body);
}

/**
 * Segments for one episode. Asks the engine's fast DB tier first; when that is empty and the
 * title is a multi-episode series, falls back to the audio-fingerprint detector. Any failure
 * resolves to an empty list, so the player never breaks on a missing skip source.
 */
export async function getSkipSegments(args: SkipArgs): Promise<SkipSegment[]> {
  try {
    const query = new URLSearchParams({
      source: args.source,
      id: args.id,
      ep: String(args.ep),
    });
    if (typeof args.dur === "number" && args.dur > 0) query.set("dur", String(Math.round(args.dur)));
    if (args.source === "kk") {
      if (args.imdb) query.set("imdb", args.imdb);
      if (typeof args.tmdb === "number") query.set("tmdb", String(args.tmdb));
      if (typeof args.season === "number") query.set("season", String(args.season));
    }
    const hits = await fetchSegments(`/api/skip?${query.toString()}`);
    if (hits.length > 0) return hits;

    if (args.multiEpisode && args.cur && args.adj && args.kind) {
      const detect = new URLSearchParams({
        source: args.source,
        id: args.id,
        cur: args.cur,
        adj: args.adj,
        kind: args.kind,
      });
      if (typeof args.season === "number") detect.set("season", String(args.season));
      return await fetchSegments(`/api/skip/detect?${detect.toString()}`);
    }
    return [];
  } catch {
    return [];
  }
}
