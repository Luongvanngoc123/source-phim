# Motchill (`https://motchilln.me/`) — extracted API

Motchill is a WordPress site (theme `ophim-theme-motchill-wp`) over three video hosts. It has no JSON
catalog API of its own: lists, film pages and episodes are server-rendered HTML, and each episode offers up to
three servers. The engine (`rust_extractor/src/motchill.rs`) reads the HTML and exposes it as JSON.

Vietnamese ISPs block `motchilln.me` by DNS and SNI, for the server and for viewers alike. The engine reads the
site through the `motchill-vpn` container (Gluetun + ProtonVPN, started by `bash vpn-login.sh`): only the
engine's requests to `motchilln.me` use that container's HTTP proxy (`MOTCHILL_PROXY`). Until the VPN is on,
it reads the site through a Cloudflare Worker, `motchill-relay` (`MOTCHILL_RELAY`, `MOTCHILL_RELAY_KEY`).
Viewers load posters from the engine (`/mc-img/…` on `PUBLIC_CDN_ORIGIN`), never from the site.

## 1. Site pages

| Page | URL | Content |
|---|---|---|
| Newest | `/phim`, `/phim/page/<n>` | 92 cards per page |
| List | `/danh-sach/<phim-bo\|phim-le\|phim-chieu-rap\|tv-shows\|hoat-hinh>[/page/<n>]` | same cards |
| Genre / country | `/the-loai/<slug>[/page/<n>]`, `/quoc-gia/<slug>[/page/<n>]` | same cards |
| Search | `/?s=<q>`, `/page/<n>/?s=<q>` | same cards |
| Quick search | `POST /wp-admin/admin-ajax.php` `action=search_film&keyword=<q>&limit=5` | JSON `[{slug,title,original_title,year,image}]` |
| Film | `/phim/<slug>` | title, `real-name (year)`, facts table, synopsis, first episode link |
| Episode | `/phim/<slug>/tap-<n>-sv-<k>` | every episode list (`#Vietsub:`, `#Thuyết minh:` …) and the servers |

A card is `<li class="item no-margin-left…">` with the badge (`span.label`), the link, the poster
(`img[data-original]`, 336×504 `…-thumb.webp`; the wide 1280×720 key art is the same path with `-poster.webp`),
the title (`h3.name-title a`, whose `title` attribute ends with the year) and the original title.
Pages: `div.pagination` names the last page.

## 2. Episode servers

Each episode page has up to three `a.streaming-server[onclick="chooseStreamingServer(this)"]`:

| `data-source` | `data-type` | `data-link` | Playback |
|---|---|---|---|
| `main` | `m3u8` | `https://a.kvp726.com/<date>/<id>/index.m3u8` (KKPhim network, same path as phimapi.com) | HLS, CORS `*`, with the network's ad breaks |
| `nguonc` | `embed` | `https://embedNN.streamc.xyz/embed.php?hash=<md5>` | see 2.1 |
| `vsmov` | `embed` | `https://vNN.streamvsmov.com/video/<uuid>` | see 2.2 |

An empty `data-link` means the server has no copy of the episode.

### 2.1 Nguồn C (`streamc.xyz`)
1. `POST <embed url>` with JSON
   `{"action":"bootstrap","referrer":"https://motchilln.me/","frame_origins":["https://motchilln.me"],"request_grant":true,"playlist_format":"hls","pretty_url":true,"path_chunks":true,"bootstrap_format":"json"}`
   and `Origin`/`Referer` of the embed.
2. The answer carries `preissued.playlist` (valid one hour) unless `turnstileEnabled` is true. Without a pre-issued
   grant the player sends `{"action":"issue","bootstrap":<token>,…}`.
3. The playlist lists 2-second MPEG-TS segments on another host (e.g. `sings10.amass2.top/<hash>/streamaaa0000.png`).
   Segments answer only with the embed's `Referer`/`Origin` and allow only that origin cross-origin.
4. Every Nguồn C host (embed, playlist, segments) answers 403 to HTTP/1.1; requests must use HTTP/2.

### 2.2 VSMov (`streamvsmov.com`)
- The embed page defines `baseUrl`, `videoHash`, `enableSignedUrl`/`signedMasterUrl` and `subtitles`.
  The playlist is `<baseUrl>/stream/<videoHash>/master.m3u8` (CORS `*`).
- Segments (`pNN.streamvsmov.com/file/…/file-tiktok_<n>.png`) are MPEG-TS behind a PNG header (the TS starts at
  about byte 633) and are not readable cross-origin.
- Subtitles are WebVTT files (`/video/<uuid>/subtitle/<lang>_….vtt`, CORS `*`); the video carries none.
  The files count from the start of the video and carry no `X-TIMESTAMP-MAP`, while the video's first timestamp
  is about 1.4 s (PTS 126000): players that read cues on the MPEG-TS clock (hls.js, ExoPlayer) would show every
  line that much early.

## 3. Engine endpoints

| Endpoint | Answer |
|---|---|
| `GET /api/mc/list?path=<phim\|danh-sach/x\|the-loai/x\|quoc-gia/x>&page=<n>` | `{success,page,total_pages,items:[{slug,title,original_title,year,label,poster,backdrop}]}` |
| `GET /api/mc/search?q=<text>&page=<n>` | same |
| `GET /api/mc/directories` | `{success,lists,categories,countries}` (each `[{slug,name}]`) |
| `GET /api/mc/film?slug=<slug>` | detail plus `servers:[{name,episodes:[{name,slug,watch_url}]}]`; 404 for an unknown film |
| `GET /api/stream?url=<episode url>` | `{success,type:"hls",server,url:"/api/mc/playlist.m3u8?…",adFilter}` from the first server that plays, in the order main → Nguồn C → VSMov |
| `GET /api/mc/playlist.m3u8?k=&u=&sig=` | the media playlist; for VSMov with subtitles a master with `#EXT-X-MEDIA` subtitle tracks |
| `GET /api/mc/subs.m3u8?u=&d=&t=&sig=` | one subtitle file as a subtitle playlist |
| `GET /api/mc/subs.vtt?u=&t=&sig=` | the subtitle file with `X-TIMESTAMP-MAP=MPEGTS:<t>,LOCAL:00:00:00.000`, `t` being the first timestamp read from the video's first segment, so lines show in sync |
| `GET /api/mc/seg?u=&r=&sig=` | a Nguồn C / VSMov segment read with its host's `Referer`, without the PNG header |
| `GET /mc-img/<year>/<month>/<file>` | a poster from `wp-content/uploads/`, cached in memory and at the Cloudflare edge |

`main` playlists keep absolute links to the KKPhim CDN (`adFilter: true`: players cut the ad breaks as for KKPhim).
Nguồn C and VSMov segments go through `/api/mc/seg`. Every link that makes the engine fetch something carries an
HMAC (`sig`) with a key kept in `DATA_DIR/mc_proxy.key`, so the proxy reads only what the engine handed out.

Caching: lists 5 min, films 10 min, episode pages 20 min, playlists 25 min. At most four site requests are in
flight at once.
