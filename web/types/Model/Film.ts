type FilmSource = "avs" | "kk" | "mc";

interface IServer {
  name: string;
  episodes: IEpisode[];
}

interface IFilm {
  movie: IMovie;
  kind: "series" | "movie";
  stats: string[];
  facts: { label: string; value: string; href?: string }[];
  schedule: string;
  servers: IServer[];
  parts: { label: string; title: string; slug: string; active: boolean }[];
  /** KKPhim identity for the skip-intro engine lookup; absent for anime and Motchill. */
  skip?: { imdb?: string; tmdb?: number; season?: number };
}
