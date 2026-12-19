# Building a DuoMusic Server module

[Guía rápida en español](PLUGINS.md)

DuoMusic Server centers on your local music files. A module is an optional extension: an HTTP server that provides a catalog and serves audio when a client explicitly queries it. Modules can use any language and maintain their own credentials, files, or caches. DuoMusic Server manages accounts, sessions, favorites, personal playlists, playback permissions, and mobile client connections.

A normal installation enables `library.enabled` and leaves `external.enabled` disabled. External connections are optional extensions for content and services you are authorized to use; the [project scope](../README.en.md) describes this approach. Administrators connect their own modules through a configuration file. Configured sources are shared by accounts on that instance; each account keeps its own personal library.

## Two separate contracts

| Contract | Implemented by | HTTP base | OpenAPI |
| --- | --- | --- | --- |
| Client API | DuoMusic Server | `/api/v1` | [openapi.json](openapi.json), also served at `/api/v1/openapi.json`. |
| Module API | The user's module | `/module/v1` | [module-openapi.json](module-openapi.json), served by the core at `/api/v1/modules/openapi.json`. |

Mobile clients communicate with DuoMusic Server, which calls the module. Clients receive audio, artwork, and lyrics URLs on the DuoMusic Server origin, without seeing the module's private URL or token. Modules do not need to implement login, accounts, personal libraries, or WebSocket support.

## Native host and multiple roots

The server runs the local index in Rust. Each `type: "local"` entry can select a separate, non-overlapping `musicDir`. The primary source defaults to `local`. All other local entries need an explicit directory. Both local roots and HTTP modules participate in the account's allowed source list, so the inventory a client receives can differ between logins. The namespace `all` is reserved for combined queries. Changing a source ID breaks references to that source.

The [reference add-on](../examples/module/server.js) is an optional Node.js process. The Rust host does not require JavaScript at runtime.

## Trying the reference module

Install Node.js 22.13 or later, FFmpeg and FFprobe. From the repository root, start the module in a terminal.

```sh
umask 077
mkdir -p secrets
test -s secrets/demo-module.token || openssl rand -hex 32 > secrets/demo-module.token
MODULE_HOST=127.0.0.1 MODULE_PORT=4000 \
MODULE_TOKEN_FILE="$PWD/secrets/demo-module.token" \
MODULE_DATA_DIR="$PWD/data/demo-module" node examples/module/server.js
```

Run `node examples/module/check.js` in a second terminal. The test contacts the local module. To try the SDK's generated stereo sample on port 4100, see the [studio guide](../sdk/node/README.md).

## Connecting your module

Set `SOURCES_FILE` to a JSON file mounted in the core container:

```json
{
  "version": 1,
  "library": { "enabled": true },
  "external": { "enabled": true },
  "defaultSource": "local",
  "sources": [
    {"id":"local","type":"local"},
    {
      "id":"personal",
      "name":"My module",
      "type":"http",
      "origin":"http://my-module:4000",
      "tokenFile":"/run/secrets/module-token"
    }
  ]
}
```

`library.enabled` defaults to `true`. HTTP modules are off unless explicitly enabled by `external.enabled` or the operator supplies `ADDON_ORIGINS` without an explicit switch. An explicit `external.enabled=false` always blocks them. An entry with `enabled: false` starts disabled unless an administrator has enabled it in the panel. Disabled entries are absent from `/api/v1/sources`. Their secrets are read only when needed, for example when explicitly testing or enabling a module.

The core preserves accounts, sessions, favorites, and playlists when these switches change. With both features disabled, it starts normally with an empty catalog and `defaultSource: null`. If the configured default source is disabled, it selects `local` when active or the first active source; it does not attempt to contact a disabled source. The external switch governs DuoMusic Server's calls; the module process is managed separately.

Use `POST /api/v1/admin/sources/reload` as a local administrator to reload the JSON configuration and secret files. Restart the service when changing environment variables.

`tokenFile` contains a token of 16 to 512 characters from `A-Za-z0-9._~-`. The path can be absolute or relative to the JSON file. DuoMusic Server reads it on startup and sends `Authorization: Bearer MODULE_TOKEN` with module requests, including artwork and audio. The module must validate the token on every route.

This token is independent of core sessions. DuoMusic Server does not forward a mobile client's Bearer, cookies, passwords, or arbitrary headers to modules. Only local administrators can inspect the service address. Secrets never appear in the client API. To rotate a file-backed token update both services and reload the core configuration after the module accepts the new token.

Up to 16 active sources are supported, with unique IDs of 1 to 32 lowercase letters, digits, or hyphens, starting with a letter. The ID `local` is reserved for `type: local`; it accepts `musicDir` to specify a container folder. `all` is reserved for aggregate queries. Additional local IDs use `type: local` and a separate `musicDir`. External service IDs use `type: http`. `defaultSource` must identify a configured source; if omitted, `local` is preferred regardless of entry order. Without a local source, the first active source is used.

As an advanced configuration, set `library.enabled: false` and `external.enabled: true` to use only external connections: the server will not open or scan a music folder. Accounts and libraries remain in `DATA_DIR`. If `local` is absent from `sources`, it is added automatically when `library.enabled` is enabled. Omit `sources` entirely when using only the local library. The configuration file belongs to the operator; clients cannot register module URLs through the API.

## Live management

The operator can provide up to 32 exact service origins in `ADDON_ORIGINS`. The local administrator can select one of these origins to add a module. Use a private network for plain HTTP. Use HTTPS for remote services. The host never runs downloaded code. It can probe the manifest, change the name or timeout, set a default, disable a source or remove a panel-managed connection. Changes take effect without restarting the music server. The inventory, probes and mutations are documented in the [client API](API.md#live-administration).

API-managed tokens are write-only in the API and stored in the private SQLite database. Protect it and its backups. Use the existing `tokenFile` configuration for externally mounted secrets. The API does not modify the operator file. A removed module ID stays bound to its original service to keep saved references and grants from silently switching destinations.

## Identity and models

Inside a module, every ID is a stable string of 1 to 120 characters from `A-Za-z0-9_-`, without `:` or a path. For example, `track-123`. IDs must be unique within each resource type and remain stable across restarts. Do not put credentials or temporary URLs in IDs.

The core adds the source namespace: `personal:track-123`. Two sources can each contain `track-123` without a collision. Clients must preserve and send the complete ID. DuoMusic Server removes the namespace before calling the module.

For v1 compatibility, the client API's `provider` field contains the source ID. It is not the name of a predefined platform.

Example track returned by a module:

```json
{
  "id":"track-123",
  "title":"My song",
  "duration":180.5,
  "artist":"My artist",
  "artistId":"artist-7",
  "artists":[{"id":"artist-7","name":"My artist"}],
  "album":"My album",
  "albumId":"album-4",
  "track":1,
  "disc":1,
  "coverId":"cover-4",
  "codec":"flac",
  "bitrate":850,
  "sampleRate":44100
}
```

Required track fields are `id`, `title`, and `duration`. Duration is measured in seconds, bitrate in kbps, and sample rate in Hz. Omit `artistId`, `albumId`, `coverId`, or `imageId` when unavailable; when present, they must be valid IDs.

Albums and tracks may optionally carry higher-resolution and animated artwork that the core forwards to clients as-is:

- `coverUrlHi`: static artwork above the base `coverId`, for example the provider's 2000×2000 template.
- `coverMotionUrl` and `coverMotionTallUrl`: animated cover loops (HLS 1:1 and 3:4, for example the Apple Music `editorialVideo` loops).
- `coverMotionPoster` and `coverMotionTallPoster`: static poster frame of each loop, used behind the video and as the fallback when motion is off.

Each value must be an absolute `https://` URL or a `/api/v1/` path on the core origin, up to 2 KB. The web player animates the square loop over the poster and uses `coverUrlHi` for large renders; every other value is ignored. The loop must be video — an HLS manifest (`*.apple.com`, for example the Apple Music `editorialVideo` loops) or a direct `mp4`/`webm` the browser can decode; an image URL (WebP, GIF, PNG) is never animated as a loop, so the poster stays still until the module serves video. For the loops to reach the browser, the portal allows the Apple media hosts (`*.apple.com`, `*.mzstatic.com`, `*.cdn-apple.com`, `*.mzf.nl`); artwork served through the core relay always works.

Complete models and required fields are defined in OpenAPI. Albums use `{id,title,artist?,artistId?,year?,trackCount?,coverId?}`; playlists use `{id,title,trackCount?,coverId?}`; artists use `{id,name,imageId?}`.

`coverId` and `imageId` identify binary resources at `/artwork/{id}`. DuoMusic Server maps these to artwork paths on the music origin. Linked servers and private artwork deployments require a music session. The contract does not use `coverUrl`, `streamUrl`, or redirects to providers: platform references stay inside the module.

### Artists: canonical identity and images

Clients open an artist page directly only when a track or album carries that artist's ID. When `artistId` is missing, the client must search by name first and then choose between candidates, which is slower and can be ambiguous. Fill relationships whenever your upstream knows them:

- `track.artistId` is the primary artist; each entry in `artists[]` carries its own ID when known (featured artists included).
- `album.artistId` identifies the album's artist.
- Search and featured responses should include `artists` with `imageId` whenever available, so clients can show portraits immediately and preload the artist page.

Keep one canonical ID per artist. If your upstream contains duplicate records for the same artist, choose the record with the complete catalog as canonical and map every alias to that ID in your responses. Returning two different IDs for the same artist sends clients to a poorer page.

An artist's `imageId` must be a portrait or photo of the artist — the same image you show next to the artist's name in search results. It must never be album artwork: `coverId` is for album and track covers. If no real portrait exists, omit `imageId` entirely instead of returning generic placeholder art or a cover; clients and the core fall back to generated placeholders. Unknown artwork IDs return `404`.

## Module routes

All routes below are relative to `/module/v1` and require the module token. JSON bodies use UTF-8 and `Content-Type: application/json`.

| Method | Route | Response |
| --- | --- | --- |
| GET | `/` | `{apiVersion:1,name,capabilities:{browse,search,audio,artwork,lyrics,download?}}`. |
| GET | `/catalog/featured` | `{albums:[Album],artists:[Artist],playlists:[Playlist]}`, up to 200 items per type. |
| GET | `/catalog/search?q=text` | `{tracks:[Track],albums:[Album],artists:[Artist],playlists:[Playlist]}`, up to 200 per type. |
| GET | `/catalog/albums` | Page `{items:[Album],total,limit,offset}`. |
| GET | `/catalog/artists` | Page `{items:[Artist],total,limit,offset}`. |
| GET | `/catalog/tracks` | Page `{items:[Track],total,limit,offset}`. |
| GET | `/catalog/playlists` | Page `{items:[Playlist],total,limit,offset}`. |
| GET | `/catalog/tracks/{id}` | Canonical track with that ID. |
| GET | `/catalog/albums/{id}` | Album with `tracks:[Track]`. |
| GET | `/catalog/artists/{id}` | `{artist:Artist,albums:[Album],tracks:[Track]}`. |
| GET | `/catalog/artists/{id}/tracks` | Page `{items:[Track],total,limit,offset}`. |
| GET | `/catalog/playlists/{id}` | Playlist with `tracks:[Track]`. |
| GET / HEAD | `/audio/{id}` | Audio bytes prepared by the module. |
| GET / HEAD | `/artwork/{id}` | Binary image with the correct `Content-Type`. |
| GET | `/lyrics/{id}` | UTF-8 TTML, or `204` when no lyrics exist. |
| GET | `/playback/{id}` | Optional. `{drm:'clearkey',keys:{kid:key},manifest,info?}` when the module prepares the track as protected audio; `404` when it does not. |

`limit` ranges from 1 to 500, defaulting to 200. `offset` is a nonnegative integer, defaulting to 0. An out-of-range page returns `items: []` while preserving the real total. Resource details may contain up to 5000 tracks. Return empty arrays when no featured content or playlists are available.

Capabilities are booleans describing the module's features. Unavailable resources return `404`; missing lyrics return `204`. The core does not require animations or automatic artist playlists: it preserves compatibility with static artwork and an empty artist playlist collection.

Before using a module, DuoMusic Server checks its manifest and `apiVersion: 1`. Successful checks can be reused for 30 seconds. An unconditional `GET /api/v1/sources` refreshes availability and simultaneous checks share the result. A temporary outage does not block the local library. Connect inventory subscribers receive a change notice when an authorized module goes down, comes back or changes its capabilities.

## Managed downloads

Set `capabilities.download` to `true` only when this source permits persistent copies. The default is disabled. `capabilities.audio` must also be true. Legacy manifests remain compatible with playback. The core validates the music session, checks the download and conversion permissions and retrieves the track metadata before issuing an attachment. It uses the ordinary module audio route with the configured module credential. Never expect end-user tokens or a filesystem path.

Return the real MIME type and size and a strong ETag per representation. Support `Range` and `If-Range` for resumable copies. A changed validator should yield the new complete representation. The reference module generates its own WAV track and enables downloads. See [the offline guide](API.md#downloads-and-background-preparation).

## Audio, preloading, and seeking

Modules return audio the native player can consume directly. Obtaining, preparing, and caching the file are the module's responsibility. Modules may use their own code or FFmpeg; DuoMusic Server streams bytes with backpressure and cancels the request when the client disconnects.

| Parameter | Meaning |
| --- | --- |
| `quality=original` | Original quality; the default. |
| `quality=320`, `192`, `128` | Requested bitrate in kbps. |
| `layout=2` | fMP4 with a `sidx` index for mobile clients that use it. |
| `format=original` | Original file bytes; only with original quality. |
| `format=mp4` | Audio in an MP4 container. |
| `format=mp3` | MP3 audio. |
| `spatial` | A client option the module may interpret; fall back to the regular variant if unsupported. |

When `format` is omitted, the contract selects `original` for original quality and a layout other than 2, and `mp4` otherwise. The reference module produces AAC in MP4 for numeric quality values. If your module does not support a combination, return `422`; do not silently return JSON or a URL as audio.

Support the formats and options your clients need. The core validates option names, but does not convert audio received from a module or guarantee device support for its codec.

DuoMusic Server forwards `Range`, `If-Range`, `If-None-Match`, and `If-Modified-Since`, along with the GET or HEAD method. It sends `Accept-Encoding: identity`. The module must return sizes and ranges for a stable audio representation:

```http
GET /module/v1/audio/track-123?quality=192&layout=2
Authorization: Bearer MODULE_TOKEN
Range: bytes=0-65535
```

```http
HTTP/1.1 206 Partial Content
Content-Type: audio/mp4
Accept-Ranges: bytes
Content-Length: 65536
Content-Range: bytes 0-65535/6000000
ETag: "stable-representation"
X-Audio-Codec: aac
X-Audio-Bitrate: 192
X-Audio-Sample-Rate: 48000
X-Audio-Duration: 180.5
```

HEAD returns the same headers as GET without a body. An impossible range returns `416` with `Content-Range: bytes */SIZE`. `If-Range` with the representation's ETag enables seeking; do not change the ETag when only updating cache access time.

The core preserves `Content-Type`, `Content-Length`, `Content-Range`, `Accept-Ranges`, `ETag`, `Last-Modified`, and the four `X-Audio-*` headers shown above. It does not propagate cookies, redirect locations, or other private module headers. The web player and native apps may also request `layout=hls`: the core reads the first 64 KB of the module stream, parses its `sidx` fragment index and serves a native HLS VOD playlist of byte ranges, so the audio runs on the platform's native players. Modules that serve indexed fMP4 (as the reference prepares for Apple Music) work without changes; a stream without an index answers `422` to that layout and clients fall back to the progressive route. Supported audio content types are `audio/*`, `application/ogg`, and `video/mp4`; images may be JPEG, PNG, WebP, GIF, or AVIF.

The representation for a given track and parameter combination must be byte-stable across requests: the same `ETag`, total size, and byte offsets (including any index bytes for `layout=2`) for HEAD, GET, and concurrent range requests. Preparing a representation once and serving HEAD from cached headers is preferable to redoing preparation work per request.

## Optional protected playback with ClearKey

A module may prepare a track as protected audio (CENC-encrypted MP4). In that case implement `GET /playback/{id}` and answer with:

```json
{
  "drm": "clearkey",
  "keys": {"00112233445566778899aabbccddeeff": "ffeeddccbbaa99887766554433221100"},
  "manifest": "<?xml version=\"1.0\"?><MPD ...><SegmentTemplate initialization=\"audio/{fullId}?part=init\" media=\"audio/{fullId}?part=$Number$\"/></MPD>",
  "info": {"codec": "mp4a.40.2", "bitrate": 128, "sampleRate": 48000}
}
```

`keys` is a ClearKey map of hexadecimal 128-bit key IDs to hexadecimal 128-bit content keys (1 to 16 entries). `manifest` is a DASH MPD of the protected rendition, up to 256 KB, without `BaseURL`: every segment reference is relative and must start with `audio/{encoded core ID}`, where the core passes its configured source ID in the `core` query parameter. The core forwards `quality`, `layout`, `format`, and `spatial` so the manifest can reflect the client's request; a track protected this way ignores transcoding and keeps its original encryption. Answer `404` when the module offers no protected playback for the track; the core then serves its progressive descriptor as usual.

The hosted web player uses the keys in the descriptor with the browser's ClearKey decryptor and loads the manifest from a blob, so its segment requests resolve against the verified audio route and reach the module through `GET /audio/{id}`, which receives the whole original query verbatim after the canonical options. Distinguish your segments with your own parameters, such as `part=init` and `part=$Number$`. Everything about the presentation, including the keys, is created and maintained by the module.

## Lyrics and timing

`GET /lyrics/{id}` returns UTF-8 TTML for the track, or `204` when no lyrics exist. Two timing granularities are supported:

- **Line timing** (the minimum): each `<p>` carries absolute `begin`/`end` times in seconds from the start of the track. Accept decimal values and clock-style times (`2:39.203`) when generating or normalizing lyrics.
- **Word or syllable timing** (optional): `<span begin="…" end="…">` elements inside a `<p>`. Timed spans are preserved end-to-end by the core and clients, including whitespace text nodes between spans; identify elements and attributes by local name, as namespace prefixes may vary.

Lyrics lookups can be the slowest part of a module if they resolve through an upstream service. Cache the verdict per track in your module, with longer lifetimes for richer results: word-timed lyrics can be remembered for a day, line-only results for minutes, and absences only briefly so a later retry can succeed. Deduplicate concurrent requests for the same track instead of repeating the upstream lookup for each one.

## Caching, deduplication, and upstream politeness

The core imposes timeouts (manifest 5 s, JSON and lyrics 15 s, audio 5 min of inactivity; see [Errors and limits](#errors-and-limits)). Design your module so ordinary requests finish well within them:

- **Cache catalog responses in the module** with lifetimes matched to how fast each kind of data changes: artist and album details are stable (minutes to hours), track metadata is medium-lived, and search results are short-lived (minutes).
- **Deduplicate concurrent identical requests** (single-flight): ten clients asking for the same artist at once should cause one upstream resolution, not ten.
- **Reuse upstream HTTP connections** (keep-alive connection pools). A new TLS handshake per small JSON request can dominate the latency of an otherwise fast upstream.
- **Respect rate limits from your upstreams**: honor `Retry-After`/`429` responses with backoff instead of retrying immediately, and fail requests as errors within the core timeouts rather than hanging. A module outage degrades to `503 SOURCE_UNAVAILABLE` in the core; the local library keeps working.
- Persistent disk caches are optional. In-memory caches are fine, but remember a restart repays upstream latency once per resource.

## Selecting sources from a client

`GET /api/v1/sources` returns the effective settings in `configuration.library.enabled` and `configuration.external.enabled`, along with the default source and active sources' availability and capabilities. Paginated lists use `?source=personal`, or `defaultSource` when omitted. To enumerate everything, paginate each source separately.

Search, featured content, and shelves use the default source, normally the local library. Connecting modules does not automatically include them in those queries or add network calls to local browsing. Use `source=personal` to query a module, or `source=all` to combine sources for search and featured content. Responses include `sources:[{id,available,error?}]` so clients can display partial results during an outage. Resource and audio IDs already identify their source and do not need another parameter.

Favorites, saved albums, and personal playlists accept IDs from any configured source. A playlist can mix local tracks and tracks from multiple modules. DuoMusic Server resolves canonical source metadata before saving; it does not trust URLs or titles sent by mobile clients. Disconnecting a module does not delete existing favorites or personal snapshots.

## Errors and limits

A module error uses its HTTP status and an object such as `{"error":"NOT_FOUND"}`. Do not include credentials or private links in messages. The core does not forward module error bodies: `404` remains a missing resource, `422` indicates unsupported audio, and other failures appear as `503 SOURCE_UNAVAILABLE`. A JSON response, ID, or content type that violates the contract produces `502 SOURCE_INVALID_RESPONSE`.

Module JSON documents are limited to 8 MiB, manifests to 16 KiB, and lyrics to 2 MiB. Manifest requests have a 5-second timeout; JSON and lyrics requests have a 15-second timeout. Audio uses a 5-minute inactivity timeout and is streamed without loading the whole file into memory.

## Validating your implementation

With the reference server running locally, run `node examples/module/check.js`. For your own development server, set `MODULE_PORT` and `MODULE_TOKEN_FILE`. Set `MODULE_TEST_TRACK` to a raw module track ID if the catalog is empty. The [standalone checker](../examples/module/check.js) uses loopback only. It samples the manifest, browsing, search, track metadata and ranged audio according to the advertised capabilities. It reports skipped track checks when no sample is available.

1. Check the manifest using the module token and validate your responses against [module-openapi.json](module-openapi.json).
2. Connect the module through `SOURCES_FILE` and confirm availability in `/api/v1/sources` using a core session.
3. Query search, album, artist, and track endpoints; check that public IDs include your namespace.
4. Confirm search results carry artist IDs and artist portraits, and that an artist's `imageId` is a photo of the artist — never an album cover or generic placeholder.
5. Save a favorite and a playlist, then test GET, HEAD, Range, and If-Range playback through DuoMusic Server.
6. Stop your module: the core should continue authenticating users and serving other sources.

After building the Rust release binary, run `npm ci --ignore-scripts` and `npm test`. See the [request integration tests](../test/requests.test.js) for a working example.

When upgrading from a connection configuration older than 1.2.0, add `external: { "enabled": true }` to explicitly permit activation. Without it, the server uses only the enabled local library.

## Optional v1 capabilities in DuoMusic 1.13

The original five manifest booleans are still required. Omit unsupported extensions. The standalone [Node SDK](../sdk/node/README.md) and [synthetic studio module](../examples/studio/server.js) implement search, audio, timed lyrics, metadata, translations, recommendations, imports, and music requests. No SDK code runs inside the native node.

Enable each optional capability in the node's request settings. The distribution catalog pins the exact permission set. A changed manifest requires a new approval. The base URL is always the module origin with `/module/v1` appended. See [the module contract](module-openapi.json) for each operation.

When handling requests, persist the UUID before scheduling a job. Repeat submissions must return that job's current status. Return `processing` until the track or album is available from the module catalog. A ready response includes the original request UUID and the module-local `trackId` or `albumId`. If the selected edition differs, the owner can review the choice on the node.
