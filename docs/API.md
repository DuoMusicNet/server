# DuoMusic Server API v1

DuoMusic 1.13 adds [account and community endpoints](https://duomusic.net/assets/api/accounts-openapi.json), [per-node matching, collections and requests](openapi.json) and [optional module capabilities](module-openapi.json). See the [community guide in Spanish](https://web.duomusic.net/comunidad).

The [client OpenAPI contract](openapi.json) is served at `/api/v1/openapi.json`. See the [separate accounts contract](https://duomusic.net/assets/api/accounts-openapi.json) at `/v1/openapi.json` on the directory. Plugins use the [module guide](MODULES.md).

Clients configure the server origin, such as `https://music.example.com`, and append `/api/v1` to API routes. Use the same origin for JSON, artwork, lyrics, audio, and Connect. Clients do not connect directly to modules. Deploy the service at the domain root.

Native discovery reports `runtime: {"core":"rust","catalog":"rust"}`. A separately managed migration bridge can report `catalog: "node"`. Identify a deployment with its stable `serverId` and display `serverName`. On a new installation `needsSetup` is true. Ask the local operator for a 15-minute code from `duomusic-core setup-code`. Submit `{code,username,password}` to `POST /api/v1/setup`, then log in normally.

`capabilities.serverSideAudio` selects progressive audio. Read `capabilities.privateArtwork`, `capabilities.connectRoles` and `capabilities.modularSources` before enabling those client features. Source inventory is private when linked. Read `GET /sources` after authentication for the accessible subset.

## Initial setup

Use `duomusic-core user add admin --admin --password-stdin` on the host. For a fresh node you may also request a time-limited code with `duomusic-core setup-code`. Submit it once to `POST /api/v1/setup` on the local node, with a JSON body containing `username`, `password` and `code`. Never send that code to the account service.

A local node reports `adminApi: true`. The API-only distribution reports `adminPortal: false`. These flags describe the transport and available interface. Administrative operations still require a valid session and role.

## Sessions

`POST /api/v1/auth/login`, with `Content-Type: application/json`:

```json
{"username":"username","password":"password","transport":"bearer"}
```

Response:

```json
{
  "user": {"id":"uuid","username":"username","role":"user"},
  "session": {"token":"TOKEN","tokenType":"Bearer","expiresAt":1790000000000}
}
```

Use `Authorization: Bearer TOKEN` on subsequent API, media, HEAD, Range and WebSocket requests. The browser transport uses an HttpOnly cookie and omits the token from the body. Linked installations scope their cookie name to the server ID. Let the browser store it. A direct session lasts up to 30 days and is revocable. Never attach credentials to a redirect or an arbitrary artwork URL.

| Method | Route under `/api/v1` | Result |
| --- | --- | --- |
| GET | `/` | Version, capabilities, and limits; public. |
| POST | `/auth/login` | Sign in. |
| GET | `/auth/me` | User identity and session expiration. |
| POST | `/auth/logout` | Revoke the current session. |
| PUT | `/auth/password` | `{currentPassword,newPassword}`; revoke all sessions for the account. |

`GET /health` is public. Read `scanning` to distinguish a server that is accepting requests from one that has finished the first index. API discovery and OpenAPI documents are public. Artwork requires authentication whenever `privateArtwork` is true. Catalog, library, lyrics, and audio require a music session. Credentials in query strings are unsupported.

## General account and device approval

A client that connects directly only needs the music origin. An online client also knows its trusted directory origin. GET `/v1` there and verify `service == "accounts"` and the exact `issuer`. The endpoints below belong to that directory, except the final exchange on the music server.

1. For a native app POST `/v1/devices/start` with `{platform}` set to `android`, `ios` or `desktop`. Open the directory root with `#device=USER_CODE` in the system browser. Display only `userCode`. Keep `deviceCode` private.
2. Wait the returned `interval` in seconds, then POST `/v1/devices/token` with `{deviceCode}` until authorized or expired. Store the returned directory Bearer in an issuer-bound credential store. The browser can list and revoke these device sessions.
3. GET `/v1/me/servers` and `/v1/me/invitations`. POST `{}` to `/v1/invitations/{membershipId}/accept` or `decline`. An accepted invitation appears in the server list after the server acknowledges it. A member can POST `{}` to `/v1/servers/{serverId}/leave`.
4. Discover the selected music origin. Verify its issuer, link state and instance ID. POST to `/v1/servers/{serverId}/authorizations` on the directory. Native callers use `{}`. Browser sessions send `{challenge}` with the unpadded base64url SHA-256 digest of a random 43-character base64url verifier held by the music origin.
5. The directory returns `{code,origin,serverId,expiresAt}`. Verify the destination before sending `{code,serverId,transport}` to `POST /api/v1/auth/exchange` on that music server. Include `verifier` when a challenge was supplied. The code is valid once for 60 seconds. Use the resulting music session only at this server.

`GET /auth/me` on the music server identifies `session.method` as `direct` or `online`. Respect `access.sources`, `access.connect`, `access.download`, `access.cleanOnly` and `access.transcode`. A clean-only grant filters known explicit recordings. Keep saved queues and offline caches apart when that flag changes. Null sources permit all configured sources. An online session is subject to a renewable verification lease. Keep local mirrors and playback history scoped by origin, server, user, method and allowed sources. Switch only after validating the new login and discard late results from a previous identity.

### Directory account recovery

`GET /v1/me/security` reports whether a password account has an active saved code, its creation time and up to ten recent changes. OIDC-managed accounts recover at their identity provider. With a valid directory session, `POST /v1/auth/recovery-code` with `currentPassword` rotates the code and displays it once. With two-step authentication disabled, set `disable:true` to revoke it without a replacement. A two-step account must retain a recovery code. Reissuing the code requires a key-verified session less than five minutes old. Store the code privately outside the application. `POST /v1/auth/recover` accepts `username`, `code` and `newPassword`. The successful transaction consumes the code and revokes sessions. Sign in again and issue a new saved code. Rate limiting is independent of normal login. Local music passwords and membership grants remain separate.

## DuoMusic 1.11 additions

The [interactive contract browser](https://duomusic.net/desarrolladores) describes request and response fields. The following capabilities are negotiated separately. A client must continue to support servers that omit them.

| Discovery | Routes or messages | User-visible behavior |
| --- | --- | --- |
| `passkeys` on the directory | `/v1/auth/passkey/{start,finish}` and `/v1/me/passkeys/{list,start,finish,remove,policy}` | Discoverable keys or password followed by a key. HTTP 202 from password login returns a challenge without issuing a session. |
| `inviteLinks` | Node `/owner/invitations` with `link:true`, then directory `/v1/invitations/inspect` and `/v1/invitations/redeem` | A one-use invitation is valid for 24 hours. Inspect it, display server and owner, and explicitly confirm the server ID. Wait for node synchronization. |
| `jam` | [Connect Jam protocol](CONNECT.md#duomusic-111--listening-rooms-jam) | Either one selected speaker or a synchronized group. No stream goes over the control socket. |
| `listeningHistory` | `/library/listening`, `/library/listening/events` and `/owner/listening` | Private user history, opt-in 30-day owner summary and paginated export. The older hosted service's `history` field is separate. |
| `smartPlaylists` | `/library/smart` and `/library/smart/{listId}` | Save up to 64 personal rules. Preview with `preview:true`. Updates require the last revision. |
| `collaborativeLists` | `/library/shared` and `/library/shared/{listId}` | Create explicit shared copies. Current grants are re-applied on every access. |
| `metadataEditor` | `/owner/metadata` | Local metadata overrides and duplicate review. Edits do not rewrite originals. |
| `pluginCatalog` | `/owner/plugins`, `/owner/sources/probe` | Install a connector descriptor from an approved catalog. The package digest and inventory revision must match. |
| `operations` | `/owner/operations` and `/owner/stop-session` | Read metrics or stop one playback using both session ID and connection timestamp. |
| `maintenance` | `/owner/maintenance` | Create and verify node-local snapshots, opt in to daily rotation and check the availability of the signed upgrade service. |

New music paths in this table are relative to `/api/v1` of the selected music server. The local administrator uses `/admin` instead of `/owner`. Directory paths begin at the account origin. A web client may use the selected gateway only after user confirmation.

Consuming a saved recovery code clears the registered keys and the two-step requirement. A password-only reset by mail leaves the second factor in place. Shared links, sessions and recovery codes are excluded from account snapshots. Restore older snapshots with version 1.11.1 or later and issue a new recovery code after signing in.

## Remote playback

An optional [music gateway](https://duomusic.net/desarrolladores#cuentas) can publish an effective `origin` for each linked server. Read `relayed` and `relayRequired` on the membership. If `relayRequired` is true, the private server cannot be reached through this directory right now. Refresh the list before trying again. Never navigate to a loopback music address returned by an HTTPS directory.

If `relayed` is true, require the same `serverId`, `capabilities.relayed=true` and the expected linked issuer in discovery. Confirm the origin and server ID on the authorization reply as well. If the route changes, refresh the list and perform a new exchange. A relay session is rejected on the direct server and vice versa. A relayed origin accepts online exchange and blocks local passwords, setup and administration. Normal browser sessions use HttpOnly host cookies. Never copy a token or verifier to another origin.

### Route selection and paused queues

An active membership may return `directOrigin` when its owner opts in. Only probe a user-selected server. Check `GET /api/v1` without cookies, bearer tokens or redirects. Compare `serverId`, `accounts.origin` and `accounts.linked`, and require `relayed=false` and `preferDirect=true`. Fall back to the advertised gateway if the probe fails. Include the exact chosen `origin` in `POST /v1/servers/{serverId}/authorizations`. Retry discovery on `409 SERVER_ROUTE_CHANGED`. The codes and credentials issued for one route cannot be replayed on the other.

A successful music exchange can provide `session.queueScope`. Native apps may use it for the same verified user's paused queue. The playback scope must never serve as a credential. For browser handoff the directory accepts a random 32-byte base64url `queueDevice` and explicit boolean `rememberQueue` with a cookie-bound authorization. Passing false with the same device clears that copy on exchange. The directory receives no track list.

The consenting browser's music session advertises `session.rememberQueue`. Use `PUT /api/v1/library/route-queue` with `{ids,index,position}` for one to 100 track IDs, a zero-based index and a position in seconds. `GET` resolves the current tracks under the grant and returns `items`, `index`, `position` and `updatedAt` or an empty list. `DELETE` forgets the queue. Restore in the paused state. The server keeps up to ten queues per grant, stops serving entries after seven days and invalidates stored queues on grant changes.

## Models and catalog

IDs are opaque, complete strings in the form `source:id`. The local source uses `local:t_...` for tracks, `local:a_...` for albums, `local:r_...` for artists, and `local:p_...` for file playlists. Configured modules use their own namespaces, such as `personal:track-123`. Encode an ID as a single path segment when building URLs; do not shorten or replace it.

A track:

```json
{
  "id":"local:t_0123456789abcdef0123456789abcdef",
  "provider":"local",
  "title":"Song",
  "artist":"Artist",
  "artistId":"local:r_0123456789abcdef0123456789abcdef",
  "artists":[{"id":"local:r_0123456789abcdef0123456789abcdef","name":"Artist"}],
  "album":"Album",
  "albumId":"local:a_0123456789abcdef0123456789abcdef",
  "track":1,
  "disc":1,
  "duration":180.5,
  "coverUrl":"https://music.example.com/api/v1/catalog/artwork/local%3At_0123456789abcdef0123456789abcdef",
  "codec":"flac",
  "bitrate":850,
  "sampleRate":44100
}
```

Duration is measured in seconds, bitrate in kbps, and sample rate in Hz. Library and session timestamps are Unix milliseconds. Actual filesystem paths remain inside the server.

| GET under `/api/v1` | Response |
| --- | --- |
| `/catalog/featured` | Shelves named `albums`, `artists`, `playlists`, `pools`, and `followed`, each with `title` and `items`. |
| `/catalog/search?q=text` | `{tracks,albums,artists,playlists}`, up to 200 per type; case-insensitive and accent-insensitive. |
| `/catalog/albums` | `{albums,items,total,limit,offset}`. |
| `/catalog/artists` | `{artists,items,total,limit,offset}`. |
| `/catalog/tracks` | `{tracks,items,total,limit,offset}`. |
| `/catalog/albums/{id}` | Album with `id,title,artist,artistId,year,coverUrl,trackCount,tracks`. |
| `/catalog/artists/{id}` | `{artist,albums,singles,tracks,playlists,playlistsStatus}`. |
| `/catalog/artists/{id}/tracks` | `{artist,tracks,items,total,limit,offset}`. |
| `/catalog/artists/{id}/playlists` | `{artistId,status:"empty",playlists:[]}`. |
| `/catalog/tracks/{id}` | Track. |
| `/catalog/tracks/{id}/motion` | `{id}`; clients use the static artwork. |
| `/catalog/playlists` | `{playlists,items,total,limit,offset}`, with playlist summaries from the selected source. |
| `/catalog/playlists/{id}` | Playlist with its `tracks`. |
| `/catalog/daily`, `/catalog/discovery` | `{generatedAt,shelves:[{title,items}]}` containing playlists from the selected source. |
| `/catalog/artwork/{id}` | Artwork image; also supports HEAD. |
| `/sources`, `/providers` | `{defaultSource,configuration:{library:{enabled},external:{enabled}},items:{id:{id,name,type,available,capabilities?,error?}}}`. Lists active sources only. |

Paginated lists accept `limit` from 1 to 500, defaulting to 200, and a nonnegative `offset`, defaulting to 0. They accept `source=ID` and use the default source when omitted. To enumerate all sources, paginate each one separately. Search, featured content, and shelves also use the default source, which is the local library when configured unless explicitly overridden. Connecting modules does not add network calls to local browsing. `source=ID` selects an extension; `source=all` combines sources for search and featured content, with per-source availability in `sources`. `provider` is accepted as an alias for `source`. `featured` includes up to 200 albums and artists; use paginated endpoints for larger libraries.

Local albums use album artist, title and available MusicBrainz release IDs. A distinct release ID can disambiguate editions. Individual track credits are retained separately. Tracks are ordered by disc, track number, normalized sort key and stable ID.

## Server-side audio

`GET` or `HEAD /api/v1/audio/{id}`. The ID selects the source: the local library processes the file with FFmpeg, while modules prepare their own audio and DuoMusic Server streams it with the same authentication, HEAD, and range behavior. Responses contain audio bytes and support a single `Range: bytes=start-end`, open-ended ranges, and suffix ranges. They return `206` with `Content-Range`, or `416` for an invalid range. `Content-Length`, `Accept-Ranges`, `ETag`, and `If-Range` support preloading and seeking without scanning the entire track.

| Parameter | Values | Behavior |
| --- | --- | --- |
| `quality` | `original`, `320`, `192`, `128` | Defaults to `original`. Numeric values request server-side conversion to that bitrate. |
| `layout` | `1`, `2` | `2` selects fMP4 with a `sidx` index unless `format` is explicitly set. |
| `format` | `original`, `mp4`, `mp3` | When omitted: original for original quality and a layout other than 2; MP4 otherwise. |

For local audio, `format=original` requires `quality=original` and returns the file unchanged. MP4 at original quality preserves AAC, ALAC, FLAC, and Opus; other codecs are converted to AAC at 320 kbps. Numeric MP4 qualities always produce stereo AAC at 48 kHz. MP3 is converted to the requested bitrate, or 320 kbps for `original` quality.

`layout=hls` returns the indexed fMP4 stream as a native HLS VOD playlist
(`application/vnd.apple.mpegurl`) with byte ranges of the same audio route
(segments reference the same path with `layout=2`), so native players such as
AVPlayer on iOS consume it directly without an on-device loader. It requires a
stream that carries a fragment index (`sidx`); otherwise the route answers
`422 AUDIO_NOT_SUPPORTED`. `HEAD` serves the playlist without a body.

Additional presentation options sent by a client do not change local file selection. The actual format and codec are reported in `Content-Type`, `X-Audio-Codec`, `X-Audio-Bitrate`, `X-Audio-Sample-Rate`, and `X-Audio-Duration`. Clients may need to read these headers to display playback quality. External modules implement the requested combinations themselves or return `422` when unsupported.

Mobile client example:

```http
GET /api/v1/audio/local%3At_0123456789abcdef0123456789abcdef?quality=192&layout=2
Authorization: Bearer TOKEN
Range: bytes=0-65535
```

For the local source, conversion finishes on disk before the response is served; a HEAD request can also prepare a variant. Allow enough proxy response time for the first conversion. Later requests reuse the cache. The selected codec must be supported by the client's native player.

`POST /playback` accepts `{trackId,quality?,format?,layout?}`. The native endpoint returns `{trackId,kind:"progressive",audioUrl,format,delivery,info}`. Delivery is `direct`, `remux`, `transcode` or `module`. Resolve the audio path only against the verified music origin. The URL uses the same session and contains no credentials. With `transcode:false` request the original bytes. Use `download=1` for managed exports. A denied export returns 403. Streaming cannot prevent someone from retaining an already delivered file.

### Downloads and background preparation

The native discovery response includes `capabilities.downloads`. Check the user grant and the source's `capabilities.download` before showing a download action. `GET` or `HEAD /audio/{id}?download=1` returns a server-generated `Content-Disposition` with a UTF-8 filename and a safe ASCII fallback. A denied grant returns `403 DOWNLOAD_FORBIDDEN`. Modules must opt in or the core returns `403 SOURCE_DOWNLOAD_FORBIDDEN`. For partial copies require byte continuity, matching length and a strong ETag. Send `If-Range` when resuming and replace partial data on 200.

When `capabilities.prepareNext` is true, the player may request `HEAD /audio/{id}?quality=192&format=mp4&prepare=1` for an upcoming converted local track. The server reserves a conversion slot for immediate requests and may return `503 MEDIA_BUSY`. Preparation is incompatible with downloads, original quality and modules. Ordinary playback can retry.

## Lyrics

`GET` or `HEAD /lyrics/{id}` returns TTML with `Content-Type: application/ttml+xml` and `X-Lyrics-Source: local` for the local source. Missing lyrics return `204`. Local sidecar priority is `.ttml`, then `.lrc`, then `.txt`, next to the track with the same base filename. For modules, the module's lyrics route provides the content and `X-Lyrics-Source` contains the source ID. LRC retains its timestamps and `offset`; plain text has no timing information.

## Per-account library

| Method | Route under `/api/v1` | Body / result |
| --- | --- | --- |
| GET | `/library` | `{rev,favorites,playlists,savedAlbums,savedPlaylists,following,catalogRev}`. |
| PUT | `/library/favorites/{id}` | `{track:{id}}`. |
| DELETE | `/library/favorites/{id}` | Remove a favorite. |
| POST | `/library/playlists` | `{name,tracks:[{id}]}`; returns `{rev,playlist}`. |
| GET | `/library/playlists/{id}` | `{rev,playlist:{id,name,createdAt,updatedAt,tracks}}`. |
| PATCH | `/library/playlists/{id}` | `{name}`. |
| DELETE | `/library/playlists/{id}` | Delete a playlist. |
| POST | `/library/playlists/{id}/tracks` | `{tracks:[{id}]}`; returns `{rev,added}`. |
| DELETE | `/library/playlists/{id}/tracks/{trackId}` | Remove a track. |
| PUT | `/library/playlists/{id}/order` | `{trackIds:[...],expectedRev?}`; a complete permutation. |
| PUT / DELETE | `/library/saved-albums/{id}` | Save or remove an album. |
| PUT / DELETE | `/library/saved-playlists/{id}` | Save or remove a catalog playlist. |
| GET | `/following` | `{rev,items}`. |
| PUT | `/following/{artistId}` | `{}`; the server loads the artist's canonical metadata from its source. |
| DELETE | `/following/{artistId}` | Unfollow an artist. |
| POST | `/library/import` | `{source,deviceId,favorites:[{id}],playlists:[{id,name,tracks:[{id}]}]}`. |

Metadata received in write requests is replaced by canonical metadata from the relevant source. Favorites and personal playlists can combine tracks from configured sources. Clients may send complete snapshots. Saved tracks are returned as `{track,addedAt}`. Personal playlists use `u...` IDs and belong exclusively to their account. Imports accept `source` values `ios`, `android`, or `web` and are idempotent per account, source, and device; all IDs must exist in a configured source.

Writes return `rev`. Idempotent operations keep the revision unchanged. `GET /library?rev=N&catalogRev=HASH` or the matching `If-None-Match` returns 304 when nothing visible has changed. Local saved playlist metadata is refreshed from indexed summaries. A conditional read can reuse an HTTP add-on summary for 15 seconds. An unconditional GET rechecks availability. Account-specific snapshots survive temporary outages.

Playlist creation accepts an optional canonical UUID `requestId` and an optional `accountId`. Within an account, retrying a request with the same name and ordered distinct track IDs returns the existing playlist. Reusing the ID for other content returns 409. Deleting the playlist removes its request mapping. Import retries are identified by account, source and device. An already completed import can be acknowledged even if a source is now offline.

## Administration

The routes below require a local administrator. The scan endpoint also accepts an authenticated linked owner.

| Method | Route under `/api/v1` | Purpose |
| --- | --- | --- |
| GET | `/admin/users` | Accounts and item counts. |
| POST | `/admin/users` | `{username,password,role?}`. |
| POST | `/admin/users/{username}/password` | `{password}`; revokes sessions. |
| POST | `/admin/users/{username}/revoke` | Revoke all sessions. |
| DELETE | `/admin/users/{username}` | `{confirm:username}`; cannot delete the current account. |
| POST | `/admin/scan` | Use optional `source=ID` for one library. A local administrator can approve an intentionally empty result with `allowEmpty=true` or pass the exact `review.confirmation` as `confirmChanges` with one source to review a partial removal. |
| GET | `/admin/scan` | `{scanning,lastScan,error,libraries}` with details per root. |

Usernames contain 4 to 64 characters from `A-Za-z0-9_.-`. Passwords contain 8 to 1024 characters. The first owner starts the link in a direct administrator session. A linked owner can invite and manage members. Local account management, ownership confirmation and unlinking require local authentication.

| Method | Route | Meaning |
| --- | --- | --- |
| GET | `/admin/link` | Read the link state and any owner approval |
| POST | `/admin/link/start` | Generate a five-minute link code |
| POST | `/admin/link/confirm` | Confirm the inspected `{owner,subject}` |
| DELETE | `/admin/link` | Send `{confirm:serverId}` to disable the link and revoke online sessions |
| POST | `/admin/link/sync` | Reconcile memberships now |
| POST | `/admin/invitations` | Send `{username,sources,connect,transcode,download}` |
| GET | `/admin/members` | Read grants and pending invitations |
| PATCH | `/admin/members/{grantId}` | Replace the source list and all three permission flags. A change expires existing sessions |
| DELETE | `/admin/members/{grantId}` | Stop local access even when the directory is offline |

The application starts a link by showing the operator the code. The account browser calls `POST /v1/links/inspect` with `{code}`, displays the server name and address, then sends `{code,serverId,origin}` to `POST /v1/links/approve`. Approval is followed by local confirmation. See [the complete directory API](https://duomusic.net/assets/api/accounts-openapi.json).

## Live administration

Use the direct native server origin. The management endpoints below require a local administrator session. A linked owner can also view the overview without the change history. The [OpenAPI document](openapi.json) defines the payloads and responses.

| Method | Path under `/api/v1` | Operation |
| --- | --- | --- |
| GET | `/admin/overview` | Read scan, cache, session and Connect counts, uptime, remote state and recent events. |
| PATCH | `/admin/server` | Supply `current` and `name`. Set `name` to null to restore the environment value. |
| DELETE | `/admin/cache` | Supply `confirm` with the server ID to clear generated cache files. |
| GET | `/admin/folders` | Get opaque keys and display names of approved library roots. |
| GET | `/admin/sources` | Read active, disabled and blocked sources and the administration revision. |
| POST | `/admin/sources` | Add a local folder by key or an approved HTTP module with a write-only token. |
| PATCH, DELETE | `/admin/sources/{sourceId}` | Change settings or remove a API-managed source. |
| POST | `/admin/sources/probe` | Test an existing module or an approved origin and token without saving. |
| POST | `/admin/sources/reload` | Re-read the operator file and its mounted tokens. |
| GET | `/admin/remote` | Read the local connection phase and retry time. |
| POST | `/admin/remote/test` | Send `{}` to discover the gateway and check its inbound application route. |
| PUT | `/admin/remote` | Activate the offered `origin` with `confirm` equal to the server ID. Optionally permit verified direct selection with `preferDirect:true`. |
| POST | `/admin/remote/confirm` | Record a recent listening test by sending `{origin,confirm,network}` with the server ID and declared network (`local`, `mobile` or `other`). |
| DELETE | `/admin/remote` | Supply `confirm` with the server ID to close the route and revoke gateway sessions. |

Only the local administrator who completed linking can test, enable or disable the gateway. A failed check does not reset a previous choice. State changes are asynchronous. Verify `connected` and the actual public URL before inviting remote clients.

Pass the current administration `revision` on each source mutation, including reload and deletion. A stale write returns `409 SOURCE_REVISION_CHANGED`. Retrieve a new inventory before retrying. To check for changes in a player, pass the separate `revision` returned by `GET /sources` as a query parameter. A matching revision returns `304` without running availability probes. Omit the query parameter to check live availability.

Scan responses can expose `review` with previous, proposed, moved, added and removed counts plus a confirmation fingerprint. Large partial removals keep the prior index intact until confirmed. The fingerprint must match both the current review and the new scan. Check `LARGE_CHANGE_CONFIRMATION_REQUIRED` and `STALE_SCAN_REVIEW` before resubmitting.

The remote test returns current channel counters, optional monthly HTTP payload totals and the last operator-reported listening test. Confirmation requires recent audio traffic on the verified route within 15 minutes. HTTP demos can only confirm a local test. The network label is a human report, independent of channel verification.

## Connect

WebSocket at `/api/v1/connect`, using the same Bearer and origin. Clients first send `{type:"hello",version:1,role:"player",platform:"ios"|"android",deviceKey:"stable-device-key",name:"My phone",capabilities:["playQueue","queueControl"]}`. The device key contains 8 to 128 characters from `A-Za-z0-9_-`.

The server responds with `ready`. Players publish `{type:"state",state:{track,position,duration,playing,buffering,canNext}}`. Here, `track` contains `{id,title,artist,album,artistId,albumId,coverUrl,duration}`. Times are measured in seconds.

Controllers start with `{type:"hello",version:1,role:"controller"}` and receive `devices`. They send `{type:"command",id:"command-id",deviceId,action,trackId?,position?}`. Actions are `play`, `pause`, `next`, `previous`, `seek`, `transfer`, `playQueue`, and `queueEdit`. `playQueue` includes `{queue:[track],index,shuffle}`. The player executes the command and acknowledges it with `{type:"ack",id,ok}`; a transfer also includes `snapshot:{queue,index,position,repeat}` after pausing. The controller receives `result`.

The optional `queueControl` capability adds revisioned queue events and incremental edits: append/next/remove/move/clear/jump, shuffle, repeat, player volume and mute. Full queues travel only when changed or when a controller connects; progress reports stay compact. Queue edits require the current track and queue revision and a newer player state before a successful ACK. See the complete [Connect protocol](CONNECT.md) for payloads, limits, errors and mobile client requirements.

Presence is kept only in memory and is scoped to each account. Web controllers sending `Origin` must be allowed by `ALLOWED_ORIGINS`; native clients use Bearer authentication. Connect tests cover reconnection, expiration, acknowledgements, and queue transfers.

## Errors

```json
{"error":"NOT_FOUND","message":"Resource not found.","requestId":"uuid"}
```

Clients must preserve session tokens and local library mirrors on network failures, `429`, or `5xx` and respect `Retry-After`. These errors do not mean the session expired; confirm authentication rather than sending the user to login.

Main statuses: `400` invalid request, `401` invalid session, `403` insufficient permissions, `404` missing resource, `409` order or revision conflict, `413` limit exceeded, `416` invalid range, `422` unsupported file or format, `429` rate limit, and `503` a full conversion queue.

Unavailable modules produce `503 SOURCE_UNAVAILABLE`; module responses that violate the contract produce `502 SOURCE_INVALID_RESPONSE`. The core does not forward private module errors or credentials. See [MODULES.md](MODULES.md) to configure sources and develop modules.

Configuration independently controls `library.enabled` (default `true`) and `external.enabled` (default `false` unless `ADDON_ORIGINS` is configured). The local administration API can reload the configuration file and apply changes immediately. Disabling a feature preserves user data but removes that feature's sources from catalog and audio routing; inactive source IDs return `404 SOURCE_NOT_FOUND`. With both disabled, the core keeps accounts and personal libraries available, returns empty catalog lists, and publishes `defaultSource: null`. Contracts and `/health` remain available.
