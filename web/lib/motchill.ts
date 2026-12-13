import { API_BASE, getCachedJson, EngineError } from "./engine";
import { activityUrl } from "./discordActivity";
import { languageCodes } from "./kkphim";
import { paths } from "./paths";

/** Motchill lists the engine can read, besides the newest-first `phim`. */
export type McList = "phim-bo" | "phim-le" | "phim-chieu-rap" | "tv-shows" | "hoat-hinh";

const MC_LISTS: readonly string[] = [
  "phim-bo",
  "phim-le",
  "phim-chieu-rap",
  "tv-shows",
  "hoat-hinh",
];

export function isMcList(value: string): value is McList {
  return MC_LISTS.includes(value);
}

interface McTerm {
  slug: string;
  name: string;
}

interface McItem {
  slug: string;
  title: string;
  original_title?: string;
  year?: number;
  label?: string;
  poster?: string;
  backdrop?: string;
}

interface McListResponse {
  success: boolean;
  page?: number;
  total_pages?: number | null;
  items?: McItem[];
}

interface McDirectoryResponse {
  success: boolean;
  lists?: McTerm[];
  categories?: McTerm[];
  countries?: McTerm[];
}

interface McEpisode {
  name?: string;
  slug?: string;
  watch_url?: string;
}

interface McServer {
  name?: string;
  episodes?: McEpisode[];
}

interface McFilmResponse extends McItem {
  success: boolean;
  description?: string;
  episode_total?: string;
  duration?: string;
  language?: string;
  state?: string;
  list?: McTerm | null;
  countries?: McTerm[];
  categories?: McTerm[];
  directors?: string[];
  actors?: string[];
  servers?: McServer[];
}

function apiUrl(path: string, params: Record<string, string | number>): string {
  const query = Object.entries(params)
    .map(([key, value]) => `${key}=${encodeURIComponent(String(value))}`)
    .join("&");
  return `${API_BASE}/api/mc/${path}?${query}`;
}

function requireSuccess(value: boolean | undefined): void {
  if (value !== true) throw new EngineError(502);
}

function categories(value: McTerm[] | undefined): ICategory[] {
  return (value ?? []).map((category) => ({
    slug: category.slug,
    name: category.name,
    href: paths.mcCategory(category.slug),
  }));
}

function toMovie(
  item: McItem,
  extra?: { content?: string; language?: string; episodeTotal?: string; categories?: McTerm[] },
): IMovie {
  const poster = activityUrl(item.poster ?? "");
  const thumb = activityUrl(item.backdrop || item.poster || "");
  return {
    source: "mc",
    _id: `mc_${item.slug}`,
    slug: `mc_${item.slug}`,
    name: item.title,
    origin_name: item.original_title ?? "",
    content: extra?.content ?? "",
    thumb_url: thumb,
    poster_url: poster,
    backdrops: [],
    badges: [],
    episode_current: item.label ?? "",
    episode_total: extra?.episodeTotal ?? "",
    quality: "",
    lang: languageCodes(`${extra?.language ?? ""} ${item.label ?? ""}`),
    year: item.year ?? 0,
    rating: 0,
    category: categories(extra?.categories),
  };
}

function toPagination(page: number, totalPages: number | null, count: number): IPagination {
  const currentPage = Math.max(1, page);
  return {
    totalItems: currentPage * count,
    totalPages,
    currentPage,
    itemsPerPage: count,
    hasNext: totalPages === null ? count > 0 : currentPage < totalPages,
  };
}

function readList(
  response: McListResponse,
  page: number,
): { items: IMovie[]; pagination: IPagination } {
  requireSuccess(response.success);
  const items = response.items ?? [];
  return {
    items: items.map((item) => toMovie(item)),
    pagination: toPagination(response.page ?? page, response.total_pages ?? null, items.length),
  };
}

/** `path` is `phim`, `danh-sach/<list>`, `the-loai/<slug>` or `quoc-gia/<slug>`. */
export async function getMcList(
  path: string,
  page = 1,
): Promise<{ items: IMovie[]; pagination: IPagination }> {
  const response = await getCachedJson<McListResponse>(apiUrl("list", { path, page }));
  return readList(response, page);
}

export async function searchMc(
  query: string,
  page = 1,
): Promise<{ items: IMovie[]; pagination: IPagination }> {
  const response = await getCachedJson<McListResponse>(apiUrl("search", { q: query, page }));
  return readList(response, page);
}

export async function getMcDirectories(): Promise<{
  lists: { slug: string; name: string }[];
  categories: { slug: string; name: string }[];
  countries: { slug: string; name: string }[];
}> {
  const response = await getCachedJson<McDirectoryResponse>(`${API_BASE}/api/mc/directories`);
  requireSuccess(response.success);
  const terms = (value: McTerm[] | undefined) =>
    (value ?? []).map(({ slug, name }) => ({ slug, name }));
  return {
    lists: terms(response.lists),
    categories: terms(response.categories),
    countries: terms(response.countries),
  };
}

/** The upstream numbers episodes bare ("1"); the rest of the site reads "Tập 1". */
function episodeName(episode: McEpisode): string {
  const name = episode.name?.trim() || episode.slug || "";
  return /^\d+$/.test(name) ? `Tập ${name}` : name || "Tập";
}

export async function getMcDetail(slug: string): Promise<IFilm> {
  const response = await getCachedJson<McFilmResponse>(apiUrl("film", { slug }));
  requireSuccess(response.success);
  const servers: IServer[] = (response.servers ?? [])
    .map((server, serverIndex) => ({
      name: server.name || `Server ${serverIndex + 1}`,
      episodes: (server.episodes ?? [])
        .filter((episode) => episode.slug && episode.watch_url)
        .map((episode) => ({
          // The episode slug carries its server ("-sv-<n>"), so it is unique on its own.
          _id: episode.slug ?? "",
          name: episodeName(episode),
          slug: episode.slug ?? "",
          stream: { kind: "engine" as const, url: episode.watch_url ?? "" },
        })),
    }))
    .filter((server) => server.episodes.length > 0);
  const facts: IFilm["facts"] = [];
  for (const country of response.countries ?? []) {
    facts.push({ label: "Quốc gia", value: country.name, href: paths.mcCountry(country.slug) });
  }
  if (response.directors?.length) {
    facts.push({ label: "Đạo diễn", value: response.directors.join(", ") });
  }
  if (response.actors?.length) {
    facts.push({ label: "Diễn viên", value: response.actors.join(", ") });
  }
  if (response.year) facts.push({ label: "Năm", value: String(response.year) });
  if (response.language?.trim()) {
    facts.push({ label: "Ngôn ngữ", value: response.language.trim() });
  }
  const stats = [response.state, response.duration].filter((value): value is string =>
    Boolean(value?.trim()),
  );
  return {
    movie: toMovie(response, {
      content: response.description ?? "",
      language: response.language,
      episodeTotal: response.episode_total,
      categories: response.categories,
    }),
    // Lists mix films and series under one label, so the episode count decides.
    kind: servers.some((server) => server.episodes.length > 1) ? "series" : "movie",
    stats,
    facts,
    schedule: "",
    servers,
    parts: [],
  };
}

export function stripMcPrefix(id: string): string {
  return id.startsWith("mc_") ? id.slice(3) : id;
}
