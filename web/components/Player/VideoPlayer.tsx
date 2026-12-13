import { useEffect, useRef, useState, type JSX } from "react";
import { createPortal } from "react-dom";
import Artplayer, { type Option as ArtOption } from "artplayer";
import vi from "artplayer/i18n/vi";
import type Hls from "hls.js";
import type {
  ErrorData,
  FragmentLoaderConstructor,
  HlsConfig,
  LoaderCallbacks,
  LoaderConfiguration,
  PlaylistLoaderConstructor,
} from "hls.js";
import { stripAdBreaks } from "../../lib/adfilter";
import { API_BASE, EngineError, getStream, invalidateStream, prefetchStream } from "../../lib/engine";
import { defaultSourceIndex, ensureHdxWorker, hdxMediaUrl, isProxyStream } from "../../lib/hdx";
import { isDiscordActivity } from "../../lib/discordActivity";
import {
  nativePlayerActive,
  NativePlayerError,
  playNative,
  type StreamJson,
} from "../../lib/nativeApp";
import {
  SKIP_AUTO_KEY,
  SKIP_AUTO_LABEL,
  SKIP_LABELS,
  SKIP_UNDO_LABEL,
  type SkipSegment,
} from "../../lib/skip";
import type { FilmRef } from "../../lib/account";
import { attachSeekPreview } from "./seekPreview";
import styles from "./VideoPlayer.module.css";

type HlsConstructor = typeof Hls;
type ArtControl = NonNullable<ArtOption["controls"]>[number];
type ArtLayer = NonNullable<ArtOption["layers"]>[number];
type PlaybackState = "preparing" | "ready" | "error";
type PlaybackError = "not-found" | "no-source" | "no-worker" | "fatal" | null;

const ERROR_TEXT: Record<NonNullable<PlaybackError>, string> = {
  "not-found": "Tập này chưa có nguồn phát.",
  "no-source": "Nguồn phát của tập này đang lỗi. Thử lại sau ít phút.",
  "no-worker": "Trình duyệt này không phát được máy chủ dự phòng. Hãy thử trình duyệt khác.",
  fatal: "Không thể phát tập này.",
};

// The library's default play icon is a disc with a triangle; drawn inside this player's own
// round button it reads as two stacked icons, so a bare triangle replaces it.
const STATE_ICON =
  '<svg viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M8 5v14l11-7z"/></svg>';
const LOADING_ICON = '<span class="avs-player-spinner"></span>';

/** Set to the next episode's slug just before an app auto-advance navigates to it. */
export const NATIVE_AUTOPLAY_KEY = "animora-native-autoplay";

export interface VideoPlayerProps {
  /** The engine's /api/stream URL for anime and Motchill, for KKPhim the playlist itself. */
  src: string;
  kind: "engine" | "direct";
  title: string;
  poster?: string;
  startAt?: number;
  onProgress?: (position: number, duration: number, urgent?: boolean, playing?: boolean) => void;
  onEnded?: () => void;
  onNext?: () => void;
  nextLabel?: string;
  /** Next episode's stream so near-end playback can pre-warm `/api/stream` + HDX chunks. */
  nextStream?: { src: string; kind: "engine" | "direct" };
  /** Skip-intro segments for this episode; the player shows a jump button inside each. */
  skipSegments?: SkipSegment[];
  /** The rest is only read inside the Animora app, which plays the episode natively. */
  film?: FilmRef;
  episode?: { slug: string; name: string };
  autoNext?: boolean;
  next?: { slug: string; name: string };
  onNativeClosed?: (position: number, duration: number) => void;
}

/** The viewer's auto-skip preference; default OFF when storage is unreadable. */
function readAutoSkip(): boolean {
  try {
    return window.localStorage.getItem(SKIP_AUTO_KEY) === "true";
  } catch {
    return false;
  }
}

/** How long before a skippable segment its jump target starts loading. */
const SKIP_WARM_LEAD_SECONDS = 10;

/** The segment the position sits inside, or null. */
function segmentAt(time: number, segments: SkipSegment[]): SkipSegment | null {
  for (const segment of segments) {
    if (time >= segment.start && time < segment.end) return segment;
  }
  return null;
}

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (character) => {
    const entities: Record<string, string> = {
      "&": "&amp;",
      "<": "&lt;",
      ">": "&gt;",
      '"': "&quot;",
      "'": "&#39;",
    };
    return entities[character];
  });
}

function formatTime(seconds: number): string {
  const rounded = Math.max(0, Math.round(seconds));
  const hours = Math.floor(rounded / 3600);
  const minutes = Math.floor((rounded % 3600) / 60);
  const remainder = rounded % 60;
  if (hours > 0) {
    return `${hours}:${minutes.toString().padStart(2, "0")}:${remainder.toString().padStart(2, "0")}`;
  }
  return `${minutes}:${remainder.toString().padStart(2, "0")}`;
}

function makeFragmentLoader(HlsClass: HlsConstructor): NonNullable<HlsConfig["fLoader"]> {
  const BaseLoader = HlsClass.DefaultConfig.loader as FragmentLoaderConstructor;

  class GoogleHeaderLoader extends BaseLoader {
    override load(
      context: Parameters<InstanceType<FragmentLoaderConstructor>["load"]>[0],
      config: LoaderConfiguration,
      callbacks: LoaderCallbacks<Parameters<InstanceType<FragmentLoaderConstructor>["load"]>[0]>,
    ): void {
      if (!context.url.includes("googleusercontent.com")) {
        super.load(context, config, callbacks);
        return;
      }
      const start = typeof context.rangeStart === "number" ? context.rangeStart : 128;
      const end = typeof context.rangeEnd === "number" ? context.rangeEnd : undefined;
      context.rangeStart = undefined;
      context.rangeEnd = undefined;
      const originalSuccess = callbacks.onSuccess;
      const wrappedCallbacks: typeof callbacks = {
        ...callbacks,
        onSuccess: (response, stats, loadedContext, networkDetails) => {
          if (response.data instanceof ArrayBuffer) {
            response.data = response.data.slice(start, end);
          }
          originalSuccess(response, stats, loadedContext, networkDetails);
        },
      };
      super.load(context, config, wrappedCallbacks);
    }
  }

  return GoogleHeaderLoader;
}

function makeAdPlaylistLoader(
  HlsClass: HlsConstructor,
  onRemoved: (seconds: number) => void,
): PlaylistLoaderConstructor {
  // `pLoader` is unset by default; hls.js builds its playlist loader from `loader`.
  const BaseLoader = HlsClass.DefaultConfig.loader as unknown as PlaylistLoaderConstructor;
  class AdFilteringPlaylistLoader extends BaseLoader {
    override load(
      context: Parameters<InstanceType<PlaylistLoaderConstructor>["load"]>[0],
      config: LoaderConfiguration,
      callbacks: LoaderCallbacks<Parameters<InstanceType<PlaylistLoaderConstructor>["load"]>[0]>,
    ): void {
      const originalSuccess = callbacks.onSuccess;
      const wrappedCallbacks: typeof callbacks = {
        ...callbacks,
        onSuccess: (response, stats, loadedContext, networkDetails) => {
          if (typeof response.data === "string") {
            const filtered = stripAdBreaks(response.data);
            if (filtered.removed.length > 0) {
              onRemoved(filtered.removed.reduce((total, run) => total + run.duration, 0));
            }
            response.data = filtered.playlist;
          }
          originalSuccess(response, stats, loadedContext, networkDetails);
        },
      };
      super.load(context, config, wrappedCallbacks);
    }
  }
  return AdFilteringPlaylistLoader;
}

function createControls(
  nextLabel: string | undefined,
  onNext: (() => void) | undefined,
): ArtControl[] {
  const controls: ArtControl[] = [
    {
      name: "backward-ten",
      position: "left",
      tooltip: "Lùi 10 giây",
      html: '<button type="button" class="avs-player-control" aria-label="Lùi 10 giây"><i class="fa-solid fa-rotate-left"></i><span>10</span></button>',
      click(this: Artplayer) {
        this.backward = 10;
      },
    },
    {
      name: "forward-ten",
      position: "left",
      tooltip: "Tiến 10 giây",
      html: '<button type="button" class="avs-player-control" aria-label="Tiến 10 giây"><i class="fa-solid fa-rotate-right"></i><span>10</span></button>',
      click(this: Artplayer) {
        this.forward = 10;
      },
    },
  ];
  if (onNext) {
    controls.push({
      name: "next-episode",
      position: "right",
      tooltip: nextLabel ?? "Tập tiếp theo",
      html: `<button type="button" class="avs-player-control avs-player-next" aria-label="${escapeHtml(nextLabel ?? "Tập tiếp theo")}"><i class="fa-solid fa-forward-step"></i><span>${escapeHtml(nextLabel ?? "Tập tiếp theo")}</span></button>`,
      click() {
        onNext();
      },
    });
  }
  return controls;
}

function createTitleLayer(title: string): ArtLayer {
  return {
    name: "episode-title",
    html: `<div class="avs-player-title">${escapeHtml(title)}</div>`,
  };
}

export default function VideoPlayer(props: VideoPlayerProps): JSX.Element {
  // The watch page only renders once the router is ready, i.e. never on the server, so this
  // choice cannot differ between server markup and hydration. An app too old for the film's
  // source plays it in this page instead.
  if (props.film && props.episode && nativePlayerActive(props.film.source)) {
    return <NativeVideoPlayer {...props} film={props.film} episode={props.episode} />;
  }
  return <WebVideoPlayer {...props} />;
}

type NativeState =
  | { phase: "idle" }
  | { phase: "preparing" }
  | { phase: "open" }
  | { phase: "error"; message: string };

function NativeVideoPlayer({
  src,
  kind,
  title,
  poster,
  startAt,
  onNext,
  film,
  episode,
  autoNext,
  next,
  skipSegments,
  onNativeClosed,
}: VideoPlayerProps & {
  film: FilmRef;
  episode: { slug: string; name: string };
}): JSX.Element {
  const [state, setState] = useState<NativeState>({ phase: "idle" });
  const busyRef = useRef(false);
  const latestRef = useRef({ onNext, onNativeClosed });
  latestRef.current = { onNext, onNativeClosed };

  useEffect(() => {
    if (kind === "engine") {
      prefetchStream(src);
    }
  }, [kind, src]);

  const start = async () => {
    if (busyRef.current) {
      return;
    }
    busyRef.current = true;
    setState({ phase: "preparing" });
    try {
      let stream: StreamJson;
      if (kind === "engine") {
        let engineStream;
        try {
          engineStream = await getStream(src);
        } catch (problem) {
          setState({
            phase: "error",
            message:
              ERROR_TEXT[
                problem instanceof EngineError && problem.status === 404 ? "not-found" : "no-source"
              ],
          });
          return;
        }
        if (engineStream.type === "hls") {
          stream = {
            kind: "hls",
            url: new URL(engineStream.url, window.location.origin).href,
            adFilter: engineStream.adFilter === true,
          };
        } else {
          if (engineStream.sources.length === 0) {
            setState({ phase: "error", message: ERROR_TEXT["no-source"] });
            return;
          }
          stream = {
            kind: "hdx",
            server: engineStream.server,
            sources: engineStream.sources,
            defaultIndex: defaultSourceIndex(engineStream.sources),
          };
        }
      } else {
        stream = { kind: "hls", url: src, adFilter: true };
      }
      const closed = await playNative(
        {
          film,
          episode,
          title,
          poster: poster ? new URL(poster, window.location.origin).href : null,
          startAt: typeof startAt === "number" && startAt > 0 ? startAt : null,
          autoNext: autoNext ?? false,
          next: next ?? null,
          stream,
          skipSegments: skipSegments ?? [],
          autoSkip: readAutoSkip(),
        },
        () => setState({ phase: "open" }),
      );
      setState({ phase: "idle" });
      latestRef.current.onNativeClosed?.(closed.position, closed.duration);
      if (closed.next) {
        latestRef.current.onNext?.();
      }
    } catch (problem) {
      setState({
        phase: "error",
        message: problem instanceof NativePlayerError ? problem.message : ERROR_TEXT.fatal,
      });
    } finally {
      busyRef.current = false;
    }
  };
  const startRef = useRef(start);
  startRef.current = start;

  // An episode the app's player moved on to starts by itself, once.
  useEffect(() => {
    let flagged = false;
    try {
      flagged = window.sessionStorage.getItem(NATIVE_AUTOPLAY_KEY) === episode.slug;
      if (flagged) {
        window.sessionStorage.removeItem(NATIVE_AUTOPLAY_KEY);
      }
    } catch {
      // Storage can be disabled; the viewer then taps play.
    }
    if (flagged) {
      void startRef.current();
    }
  }, [episode.slug]);

  return (
    <div className={styles.player} data-state={state.phase === "error" ? "error" : "ready"}>
      <div className="absolute inset-0">
        {poster ? (
          <img src={poster} alt="" className="h-full w-full object-cover opacity-60" />
        ) : null}
      </div>
      {state.phase === "idle" && (
        <button
          type="button"
          onClick={() => void start()}
          className="absolute inset-0 flex flex-col items-center justify-center gap-3 px-6 text-center text-white"
          aria-label={`Phát ${title}`}
        >
          <span className="flex h-16 w-16 items-center justify-center rounded-full bg-primary text-bg-body shadow-lg md:h-20 md:w-20">
            <svg viewBox="0 0 24 24" aria-hidden="true" className="ml-1 h-8 w-8 md:h-10 md:w-10">
              <path fill="currentColor" d="M8 5v14l11-7z" />
            </svg>
          </span>
          <span className="line-clamp-2 text-sm font-medium drop-shadow md:text-base">
            {title}
          </span>
        </button>
      )}
      {state.phase === "preparing" && (
        <div className={styles.overlay} role="status">
          <span className={styles.spinner} aria-hidden="true" />
          <span>Đang chuẩn bị tập phim...</span>
        </div>
      )}
      {state.phase === "open" && (
        <div className={styles.overlay} role="status">
          <span>Đang phát trong trình phát của ứng dụng</span>
        </div>
      )}
      {state.phase === "error" && (
        <div className={styles.overlay} role="alert">
          <p>{state.message}</p>
          <button
            type="button"
            className={styles.retry}
            onClick={() => {
              invalidateStream(src);
              void start();
            }}
          >
            Thử lại
          </button>
        </div>
      )}
    </div>
  );
}

function WebVideoPlayer({
  src,
  kind,
  title,
  poster,
  startAt,
  onProgress,
  onEnded,
  onNext,
  nextLabel,
  nextStream,
  skipSegments,
}: VideoPlayerProps): JSX.Element {
  const rootRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const callbackRef = useRef({ onProgress, onEnded });
  const [state, setState] = useState<PlaybackState>("preparing");
  const [error, setError] = useState<PlaybackError>(null);
  const [retryCount, setRetryCount] = useState(0);
  const nextRef = useRef<{ callback?: () => void; label?: string }>({
    callback: onNext,
    label: nextLabel,
  });
  nextRef.current = { callback: onNext, label: nextLabel };
  const nextStreamRef = useRef(nextStream);
  nextStreamRef.current = nextStream;

  callbackRef.current = { onProgress, onEnded };
  // Read when the stream opens. A later change must not rebuild the player mid-playback.
  const startAtRef = useRef(startAt);
  startAtRef.current = startAt;
  // Skip segments are read live inside the player effect, so they live in a ref the effect
  // reads on each tick rather than a dependency that would rebuild the player.
  const segmentsRef = useRef<SkipSegment[]>(skipSegments ?? []);
  segmentsRef.current = skipSegments ?? [];
  const [activeSegment, setActiveSegment] = useState<SkipSegment | null>(null);
  const [undo, setUndo] = useState<{ to: number } | null>(null);
  // Artplayer's own element: what it puts in fullscreen, so controls over the video live in it.
  const [overlayHost, setOverlayHost] = useState<HTMLElement | null>(null);
  const seekRef = useRef<((time: number) => void) | null>(null);

  useEffect(() => {
    const root = rootRef.current;
    const container = containerRef.current;
    if (!root || !container) {
      return undefined;
    }
    let cancelled = false;
    let art: Artplayer | null = null;
    let videoElement: HTMLVideoElement | null = null;
    let hls: InstanceType<HlsConstructor> | null = null;
    let loadedHlsClass: HlsConstructor | null = null;
    let detachSeekPreview: (() => void) | null = null;
    let lastReportAt = 0;
    let resumeApplied = false;
    // Reporting starts once the position on screen is the viewer's own: after the saved
    // position has been restored and the video has played or been sought. A report before
    // that would replace the saved position with the 0 the element starts at.
    let reportEnabled = false;
    let networkRecoveries = 0;
    let mediaRecoveries = 0;
    let failed = false;
    let nextPrefetched = false;
    let lastTap: { time: number; x: number } | null = null;
    // Auto-skip is a live preference: the settings toggle flips it mid-playback.
    let autoSkip = readAutoSkip();
    const autoSkipped = new Set<string>();
    let undoTimer = 0;
    const segKey = (segment: SkipSegment) => `${segment.type}:${segment.start}:${segment.end}`;
    const seek = (time: number) => {
      const video = art?.video;
      if (video && Number.isFinite(video.duration)) {
        video.currentTime = Math.max(0, Math.min(time, video.duration));
      }
    };
    seekRef.current = seek;
    // Jump targets already asked for, so each is warmed once per file.
    const warmedTargets = new Set<string>();
    // A skip on a proxied file lands on a part the slow storage host has not been asked for;
    // asking from shortly before the segment means the bytes are arriving when the jump comes.
    const warmJumpTargets = (video: HTMLVideoElement) => {
      const url = art?.url ?? "";
      if (!url.includes("/api/hdx?")) {
        return;
      }
      for (const segment of segmentsRef.current) {
        const target = segment.end + 0.1;
        const nearEnd = Number.isFinite(video.duration) && target >= video.duration - 2;
        const ahead = video.currentTime >= segment.start - SKIP_WARM_LEAD_SECONDS;
        if (nearEnd || !ahead || video.currentTime >= segment.end) {
          continue;
        }
        const key = `${url}|${target}`;
        if (warmedTargets.has(key)) {
          continue;
        }
        warmedTargets.add(key);
        const seekUrl = `${url.replace("/api/hdx?", "/api/hdx/seek?")}&t=${target.toFixed(1)}`;
        void fetch(seekUrl).catch(() => undefined);
      }
    };
    const checkSkip = () => {
      const video = art?.video;
      if (!video || !Number.isFinite(video.currentTime)) {
        return;
      }
      warmJumpTargets(video);
      const segment = segmentAt(video.currentTime, segmentsRef.current);
      setActiveSegment(segment);
      if (!segment || !autoSkip) {
        return;
      }
      const key = segKey(segment);
      if (autoSkipped.has(key)) {
        return;
      }
      autoSkipped.add(key);
      const returnTo = segment.start;
      seek(segment.end + 0.1);
      setActiveSegment(null);
      setUndo({ to: returnTo });
      window.clearTimeout(undoTimer);
      undoTimer = window.setTimeout(() => {
        undoTimer = 0;
        setUndo(null);
      }, 5000);
    };

    // The player's own notice sits inside its element, so it stays visible in fullscreen.
    const showNotice = (message: string) => {
      if (art) {
        art.notice.show = message;
      }
    };
    const reportProgress = (urgent = false) => {
      const video = art?.video;
      if (!reportEnabled || !resumeApplied || !video || !Number.isFinite(video.currentTime)) {
        return;
      }
      const playing = !video.paused && !video.ended;
      callbackRef.current.onProgress?.(
        video.currentTime,
        Number.isFinite(video.duration) ? video.duration : 0,
        urgent,
        playing,
      );
    };
    const setFatalError = (next: PlaybackError) => {
      if (cancelled) {
        return;
      }
      failed = true;
      setError(next);
      setState("error");
    };
    const destroyHls = () => {
      if (hls) {
        hls.destroy();
        hls = null;
      }
    };
    const applyResume = () => {
      const video = art?.video;
      if (resumeApplied || !video || !Number.isFinite(video.duration)) {
        return;
      }
      resumeApplied = true;
      const startAt = startAtRef.current;
      if (typeof startAt === "number" && startAt > 0) {
        const position = Math.min(startAt, Math.max(0, video.duration - 1));
        video.currentTime = position;
        showNotice(`Tiếp tục từ ${formatTime(position)}`);
      }
    };
    const onTouchEnd = (event: Event) => {
      const touchEvent = event as TouchEvent;
      const touch = touchEvent.changedTouches[0];
      const video = art?.video;
      if (!touch || !video) {
        return;
      }
      const now = Date.now();
      const bounds = root.getBoundingClientRect();
      const x = touch.clientX - bounds.left;
      if (lastTap && now - lastTap.time < 320 && Math.abs(x - lastTap.x) < 120) {
        event.preventDefault();
        video.currentTime = Math.max(
          0,
          Math.min(
            video.duration || Number.POSITIVE_INFINITY,
            video.currentTime + (x < bounds.width / 2 ? -10 : 10),
          ),
        );
        showNotice(`${x < bounds.width / 2 ? "Lùi" : "Tiến"} 10 giây`);
        lastTap = null;
      } else {
        lastTap = { time: now, x };
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (!(event.target instanceof Node) || !root.contains(event.target)) {
        return;
      }
      const video = art?.video;
      if (
        !video ||
        event.target instanceof HTMLInputElement ||
        event.target instanceof HTMLTextAreaElement ||
        event.target instanceof HTMLButtonElement
      ) {
        return;
      }
      if (event.key === " " || event.key === "Spacebar") {
        event.preventDefault();
        art?.toggle();
      } else if (event.key === "ArrowLeft") {
        event.preventDefault();
        if (art) {
          art.backward = 10;
        }
      } else if (event.key === "ArrowRight") {
        event.preventDefault();
        if (art) {
          art.forward = 10;
        }
      } else if (event.key.toLowerCase() === "f") {
        event.preventDefault();
        if (art) {
          art.fullscreen = !art.fullscreen;
        }
      } else if (event.key.toLowerCase() === "m") {
        event.preventDefault();
        video.muted = !video.muted;
      }
    };

    root.addEventListener("touchend", onTouchEnd, { passive: false });
    document.addEventListener("keydown", onKeyDown);
    setState("preparing");
    setError(null);
    const onPause = () => reportProgress(true);
    const onPlaying = () => {
      reportEnabled = true;
      setState("ready");
      reportProgress(true);
    };
    // Dragging the progress bar seeks many times a second, so a seek is not sent to the
    // server at once: the browser copy is exact straight away and the next pause, page hide
    // or ten-second tick carries it over.
    const onSeeked = () => {
      reportEnabled = true;
      reportProgress();
      checkSkip();
    };
    const onEnded = () => {
      reportProgress(true);
      callbackRef.current.onEnded?.();
    };
    const onTimeUpdate = () => {
      checkSkip();
      const video = art?.video;
      if (
        !nextPrefetched &&
        video &&
        Number.isFinite(video.duration) &&
        video.duration > 60 &&
        video.duration - video.currentTime <= 45
      ) {
        nextPrefetched = true;
        if (nextStreamRef.current?.kind === "engine") {
          prefetchStream(nextStreamRef.current.src);
        }
      }
      const now = Date.now();
      if (now - lastReportAt >= 1000) {
        lastReportAt = now;
        reportProgress();
      }
    };
    const onPageHide = () => reportProgress(true);
    const onVisibility = () => {
      if (document.visibilityState === "hidden") reportProgress(true);
    };
    const mount = async () => {
      try {
        if (cancelled) {
          return;
        }
        let mediaUrl = src;
        let mediaType: "m3u8" | "mp4" = "m3u8";
        let quality: ArtOption["quality"];
        let previewUrl = src;
        // KKPhim playlists carry ad breaks; the engine flags its own playlists that do.
        let adFilter = kind === "direct";
        if (kind === "engine") {
          let stream;
          try {
            stream = await getStream(src);
          } catch (problem) {
            setFatalError(
              problem instanceof EngineError && problem.status === 404 ? "not-found" : "no-source",
            );
            return;
          }
          if (cancelled) {
            return;
          }
          if (stream.type === "hls") {
            mediaUrl = `${API_BASE}${stream.url}`;
            previewUrl = mediaUrl;
            adFilter = stream.adFilter === true;
          } else {
            if (stream.sources.length === 0) {
              setFatalError("no-source");
              return;
            }
            // Proxy files play straight from the engine; only the older whole-file form needs
            // the service worker, and inside Discord the engine serves that form too.
            if (
              !isProxyStream(stream.sources) &&
              !isDiscordActivity() &&
              !(await ensureHdxWorker())
            ) {
              setFatalError("no-worker");
              return;
            }
            if (cancelled) {
              return;
            }
            const chosen = defaultSourceIndex(stream.sources);
            mediaUrl = hdxMediaUrl(stream.sources[chosen]);
            mediaType = "mp4";
            quality = stream.sources.map((source, index) => ({
              default: index === chosen,
              html: source.label,
              url: hdxMediaUrl(source),
            }));
            // Every preview stop downloads real video, so it reads the smallest file.
            previewUrl = hdxMediaUrl(stream.sources[stream.sources.length - 1]);
          }
        }
        const options: ArtOption = {
          container,
          url: mediaUrl,
          type: mediaType,
          ...(quality ? { quality } : {}),
          poster,
          theme: "rgb(var(--primary))",
          icons: { state: STATE_ICON, loading: LOADING_ICON },
          cssVar: {
            "--art-theme": "rgb(var(--primary))",
            "--art-progress-height": "3px",
            "--art-control-icon-size": "18px",
            "--art-bottom-height": "48px",
          },
          autoplay: false,
          playsInline: true,
          moreVideoAttr: { preload: "auto" },
          mutex: true,
          hotkey: false,
          playbackRate: true,
          pip: true,
          fullscreen: true,
          fullscreenWeb: true,
          setting: true,
          settings: [
            {
              name: "skip-auto",
              html: SKIP_AUTO_LABEL,
              tooltip: autoSkip ? "Bật" : "Tắt",
              switch: autoSkip,
              onSwitch(item) {
                const nextValue = !item.switch;
                autoSkip = nextValue;
                try {
                  window.localStorage.setItem(SKIP_AUTO_KEY, nextValue ? "true" : "false");
                } catch {
                  // Storage can be disabled; the toggle then lasts only this session.
                }
                return nextValue;
              },
            },
          ],
          lang: "vi",
          i18n: { vi },
          controls: createControls(
            nextRef.current.label,
            nextRef.current.callback ? () => nextRef.current.callback?.() : undefined,
          ),
          layers: [createTitleLayer(title)],
          customType: {
            m3u8: async (video, url, currentArt) => {
              try {
                // Fetched when a stream is opened rather than with the page: it is the
                // largest part of the player and only this path needs it.
                const { default: HlsClass } = await import("hls.js");
                if (cancelled) {
                  return;
                }
                if (!HlsClass.isSupported()) {
                  if (video.canPlayType("application/vnd.apple.mpegurl")) {
                    video.src = url;
                    video.load();
                    return;
                  }
                  setFatalError("fatal");
                  return;
                }
                loadedHlsClass = HlsClass;
                const config: Partial<HlsConfig> = {
                  fLoader: makeFragmentLoader(HlsClass),
                  startFragPrefetch: true,
                  lowLatencyMode: false,
                  maxBufferLength: 45,
                  maxMaxBufferLength: 120,
                  backBufferLength: 30,
                  fragLoadingMaxRetry: 4,
                  manifestLoadingMaxRetry: 3,
                };
                if (typeof startAtRef.current === "number" && startAtRef.current > 0) {
                  config.startPosition = startAtRef.current;
                }
                if (adFilter) {
                  config.pLoader = makeAdPlaylistLoader(HlsClass, (seconds) => {
                    showNotice(`Đã bỏ qua ${formatTime(seconds)} quảng cáo`);
                  });
                }
                hls = new HlsClass(config);
                // Soft subtitles (Motchill's VSMov copies carry Vietnamese and English files) come
                // as HLS subtitle tracks: show the default one and let the viewer switch or hide it.
                let subtitleSettingAdded = false;
                // Cues sit on the bottom line by default, under the player's control bar; lift
                // them two lines as each subtitle file is read, before any of them shows (a cue
                // changed while showing drops off screen until the next time update).
                hls.on(HlsClass.Events.SUBTITLE_FRAG_PROCESSED, () => {
                  for (const track of Array.from(video.textTracks)) {
                    for (const cue of Array.from(track.cues ?? [])) {
                      if (cue instanceof VTTCue && cue.line === "auto") {
                        cue.line = -3;
                      }
                    }
                  }
                });
                hls.on(HlsClass.Events.SUBTITLE_TRACKS_UPDATED, (_event, data) => {
                  if (cancelled || !hls || data.subtitleTracks.length === 0) {
                    return;
                  }
                  const chosen = Math.max(
                    0,
                    data.subtitleTracks.findIndex((track) => track.default),
                  );
                  hls.subtitleTrack = chosen;
                  hls.subtitleDisplay = true;
                  if (subtitleSettingAdded) {
                    return;
                  }
                  subtitleSettingAdded = true;
                  currentArt.setting.add({
                    name: "subtitle-track",
                    html: "Phụ đề",
                    tooltip: data.subtitleTracks[chosen].name,
                    selector: [
                      ...data.subtitleTracks.map((track, index) => ({
                        html: track.name,
                        default: index === chosen,
                        track: index,
                      })),
                      { html: "Tắt", default: false, track: -1 },
                    ],
                    onSelect(item) {
                      const track = typeof item.track === "number" ? item.track : -1;
                      if (hls) {
                        hls.subtitleDisplay = track >= 0;
                        hls.subtitleTrack = track;
                      }
                      return item.html;
                    },
                  });
                });
                hls.on(HlsClass.Events.ERROR, (_event, data: ErrorData) => {
                  if (cancelled) {
                    return;
                  }
                  const status = data.response?.code;
                  if (status === 404) {
                    destroyHls();
                    setFatalError("not-found");
                    return;
                  }
                  if (!data.fatal) {
                    return;
                  }
                  if (data.type === "networkError" && networkRecoveries === 0) {
                    networkRecoveries += 1;
                    hls?.startLoad();
                    return;
                  }
                  if (data.type === "mediaError" && mediaRecoveries === 0) {
                    mediaRecoveries += 1;
                    hls?.recoverMediaError();
                    return;
                  }
                  destroyHls();
                  setFatalError("fatal");
                });
                hls.on(HlsClass.Events.MANIFEST_PARSED, () => {
                  if (!cancelled) {
                    setState("ready");
                  }
                });
                hls.loadSource(url);
                hls.attachMedia(video);
                currentArt.on("destroy", destroyHls);
              } catch {
                setFatalError("fatal");
              }
            },
          },
        };
        art = new Artplayer(options);
        setOverlayHost(art.template.$player);
        detachSeekPreview = attachSeekPreview({
          art,
          src: previewUrl,
          mode: mediaType === "mp4" ? "file" : "hls",
          hlsClass: () => loadedHlsClass,
          hlsConfig: (HlsClass) => ({
            fLoader: makeFragmentLoader(HlsClass),
            // The same breaks have to be cut, or the preview's clock runs ahead of the film's.
            ...(adFilter
              ? { pLoader: makeAdPlaylistLoader(HlsClass, () => undefined) }
              : {}),
          }),
        });
        const video = art.video;
        video.preload = "auto";
        videoElement = video;
        video.addEventListener("loadedmetadata", applyResume);
        video.addEventListener("canplay", () => {
          if (!cancelled && !failed) {
            setState("ready");
          }
        });
        if (mediaType === "mp4") {
          // hls.js reports its own failures; a plain file only has the element's error.
          video.addEventListener("error", () => setFatalError("fatal"));
          video.addEventListener("playing", () => showNotice("Đang phát từ máy chủ dự phòng HDX"), {
            once: true,
          });
        }
        video.addEventListener("playing", onPlaying);
        video.addEventListener("pause", onPause);
        video.addEventListener("seeked", onSeeked);
        video.addEventListener("ended", onEnded);
        video.addEventListener("timeupdate", onTimeUpdate);
        window.addEventListener("pagehide", onPageHide);
        document.addEventListener("visibilitychange", onVisibility);
      } catch {
        setFatalError("fatal");
      }
    };
    void mount();

    return () => {
      cancelled = true;
      root.removeEventListener("touchend", onTouchEnd);
      document.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("pagehide", onPageHide);
      document.removeEventListener("visibilitychange", onVisibility);
      videoElement?.removeEventListener("loadedmetadata", applyResume);
      videoElement?.removeEventListener("playing", onPlaying);
      videoElement?.removeEventListener("pause", onPause);
      videoElement?.removeEventListener("seeked", onSeeked);
      videoElement?.removeEventListener("ended", onEnded);
      videoElement?.removeEventListener("timeupdate", onTimeUpdate);
      reportProgress(true);
      detachSeekPreview?.();
      destroyHls();
      art?.destroy(false);
      art = null;
      window.clearTimeout(undoTimer);
      seekRef.current = null;
      setActiveSegment(null);
      setUndo(null);
      setOverlayHost(null);
    };
  }, [kind, poster, retryCount, src, title]);

  const retry = () => {
    invalidateStream(src);
    setRetryCount((count) => count + 1);
  };

  const floatingControls = (
    <>
      {activeSegment && (
        <button
          type="button"
          className={styles.skipButton}
          onClick={() => {
            seekRef.current?.(activeSegment.end + 0.1);
            setActiveSegment(null);
          }}
        >
          <i className="fa-solid fa-forward" aria-hidden="true" />
          <span>{SKIP_LABELS[activeSegment.type]}</span>
        </button>
      )}
      {undo && (
        <button
          type="button"
          className={styles.skipButton}
          onClick={() => {
            seekRef.current?.(undo.to);
            setUndo(null);
          }}
        >
          <i className="fa-solid fa-rotate-left" aria-hidden="true" />
          <span>{SKIP_UNDO_LABEL}</span>
        </button>
      )}
    </>
  );

  return (
    <div ref={rootRef} className={styles.player} data-state={state} tabIndex={0}>
      {/* The player library rebuilds this element's content, so React renders nothing in it. */}
      <div ref={containerRef} className={styles.stage} />
      {state === "preparing" && (
        <div className={styles.overlay} role="status">
          <span className={styles.spinner} aria-hidden="true" />
          <span>Đang chuẩn bị tập phim...</span>
        </div>
      )}
      {overlayHost ? createPortal(floatingControls, overlayHost) : floatingControls}
      {state === "error" && (
        <div className={styles.overlay} role="alert">
          <p>{ERROR_TEXT[error ?? "fatal"]}</p>
          <button type="button" className={styles.retry} onClick={retry}>
            Thử lại
          </button>
        </div>
      )}
    </div>
  );
}
