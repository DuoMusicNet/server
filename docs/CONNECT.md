# Connect v1: playback and remote queues

DuoMusic Server supports optional `queueControl` support without changing protocol version 1. Players remain responsible for playback. The core authenticates, validates and forwards commands; it never plays a remote queue on another device by itself.

## Connection and account boundaries

Use the server origin with WebSocket scheme and `/api/v1/connect`, without query parameters. Native clients send their session token in `Authorization: Bearer TOKEN`. Browser controllers use the HttpOnly `doublemusic_session` cookie and an `Origin` permitted by `ALLOWED_ORIGINS`. Device IDs, presence, queues and commands belong to the authenticated account.

Send a hello within five seconds of connecting:

```json
{"type":"hello","version":1,"role":"player","platform":"android","deviceKey":"stable-installation-id","name":"My phone","capabilities":["playQueue","queueControl"]}
```

Controllers send `{"type":"hello","version":1,"role":"controller"}`. The server replies with `{"type":"ready","version":1,"deviceId":"ephemeral-id","serverTime":1793174400000}`. A player uses `platform: "ios"` or `"android"`; `deviceKey` contains 8–128 characters from `A-Za-z0-9_-`. Reconnecting the same installation replaces its old socket. The account-scoped `instanceId` lets a controller recognize that installation after replacement; it is not an access credential.

Capabilities are optional. Advertise `playQueue` only if complete queue replacement is implemented, and `queueControl` only when all operations below are implemented. Controllers must inspect each live device's capabilities. Older players continue to support their existing controls; unsupported queue commands return `UNSUPPORTED_COMMAND`.

## Connect over the music gateway

Use the effective origin returned by the directory and the session issued for that origin. A remote controller and a direct player can communicate if they represent the same account on the same server. Devices and queue state remain on the music server. The browser uses its gateway cookie and matching Origin. Native clients use the music Bearer token. Never send directory credentials in the WebSocket request.

The [optional gateway](https://duomusic.net/desarrolladores#cuentas) accepts an ordinary WebSocket upgrade and carries the stream over the existing server channel using [HTTP/2 extended CONNECT](https://www.rfc-editor.org/rfc/rfc8441.html). Disabling remote access closes the gateway sockets. Direct peers stay connected. If the published origin changes, select the server again and request a new authorization.

## Live source changes

When discovery reports `capabilities.liveSources`, include `"watchSources":true` in `hello` to receive `{"type":"sourcesChanged"}` after a successful source configuration change or a change in observed HTTP module availability. No names, identifiers, module credentials or membership data are included. Fetch `GET /api/v1/sources?revision=...` with the current user's music session. Treat 304 as unchanged. Recheck on reconnect in case a notice was missed. Ordinary clients that omit the option receive no new message type.

While authorized clients watch the inventory, the native server rechecks their visible HTTP modules about every 30 seconds with at most four concurrent probes. Unconditional inventory reads also refresh availability. A revision includes the observed capability and availability state for that session.

Nodes advertising `playbackResume` use the account-level rules below for single playback. In independent mode, players can opt into device-specific route continuity. If the owner offers a direct route and a gateway, closing one connection requires a fresh music authorization for the next origin. Native clients can reuse the playback scope returned by a successful exchange. A consenting browser can use `/api/v1/library/route-queue` on the music server. Restore in the paused state. Never copy a token, local filename or offline audio between origins, or send them in a Connect queue.

## Dual role and idle players

A server advertising `capabilities.connectRoles` containing `both` accepts a single WebSocket for playback and control. Supported platforms are `ios`, `android`, `web` and `desktop`. Web and desktop clients should check capabilities before using the extension. A peer never appears as its own target.

```json
{"type":"hello","version":1,"role":"both","platform":"desktop","name":"Studio","deviceKey":"stable-installation-id","includeIdle":true,"capabilities":["playQueue","queueControl","idle","remoteInput"]}
```

The player must advertise `idle` and the controller must opt in with `includeIdle:true` to include a waiting player with null state. An idle device accepts `playQueue` or supported `remoteInput` commands. Existing controllers still see only live playback. When a device advertises `remoteInput` and its user enables it, send `action:"remoteInput"` with one `key` from `home`, `back`, `up`, `down`, `left`, `right` or `select`. The command carries no arbitrary text.

Use the session of the selected music server. General account tokens are invalid here. Online grants may forbid Connect. Playback state, new queues and edits must refer only to granted sources. Switching servers closes the former socket and invalidates pending commands before the next instance is selected. Revoking a grant or changing its permissions expires the sessions and the coordinator drops their peers.

## Player state

Publish state after `ready`, after local or remote changes, and approximately every five seconds while connected. Positions and durations use seconds; `serverTime`, `updatedAt` and `expiresAt` use Unix milliseconds.

```json
{
  "type":"state",
  "state":{
    "track":{"id":"local:t_song","title":"Song","duration":180},
    "position":42.5,"duration":180,"playing":true,"buffering":false,"canNext":true,
    "queueRevision":"revision-1","queueIndex":0,
    "shuffle":false,"repeat":"off","volume":0.7,"muted":false,
    "queue":[
      {"id":"local:t_song","title":"Song","duration":180},
      {"id":"local:t_next","title":"Next song","duration":200},
      {"id":"local:t_song","title":"Song","duration":180}
    ]
  }
}
```

Without `queueControl`, publish the basic fields through `canNext` and omit queue fields. A capable player can also fall back to basic state when its complete queue cannot fit within the limits. To hide a player that has no current track, publish `{"type":"state","state":null}`.

`queue` is the effective playback order, including history, duplicates and the order chosen by shuffle. `queueIndex` is an array index, not a lookup by track ID. Its entry must match `track.id`. `queueRevision` is an opaque 1–64 character `A-Za-z0-9_-` identifier for this queue state. Issue a new revision when contents, order, current index, shuffle or repeat changes; do not change it merely because playback time advanced. Never reuse one revision for different contents.

Send the full array after every connection and whenever the revision changes. Periodic progress reports omit the array while retaining the revision, index and playback controls. A reconnect must resend the full array even if the revision has not changed. `repeat` is `off`, `all` or `one`; `volume` is a finite number from 0 to 1 and controls player gain; `muted` and `shuffle` are booleans.

Only catalog track metadata is relayed: IDs, title, artist, album, artist/album IDs, cover URL and duration. Keep complete `local:` or configured source IDs. Artwork must belong to this DuoMusic Server server's catalog. Audio URLs, session tokens, private module credentials and arbitrary metadata are discarded.

## Controller events

Controllers receive `devices` with live account devices and their compact states. Each state includes a monotonically increasing player `sequence` and its measured `updatedAt`. Full queues are separate events:

```json
{"type":"queue","deviceId":"ephemeral-id","revision":"revision-1","queue":[{"id":"local:t_song","title":"Song","duration":180}]}
```

The server sends these events when a queue revision changes and when a controller connects. Periodic position updates do not resend full arrays. Use an event only when its device is live and its revision matches `device.state.queueRevision`. Discard cached queues after disconnect or account change. A paused player remains visible while it publishes fresh state.

## Commands and confirmations

Controllers send an account-local command ID of 1–64 `A-Za-z0-9_-` characters. The server generates a separate ID for the forwarded player command and sets a five-second `expiresAt`. Players must validate expiration, current track, revision and account/socket generation immediately before applying a command.

Basic actions are `play`, `pause`, `next`, `previous`, `seek` and `transfer`; include `trackId` for the current song, plus `position` for seek. `playQueue` starts another complete selection and takes `queue`, `index` and boolean `shuffle`; it requires the `playQueue` capability and is independent of an earlier current-track snapshot.

After applying an operation, publish the actual resulting state before `{"type":"ack","id":"forwarded-command-id","ok":true}`. On failure, acknowledge with `ok:false`. For asynchronous seek, wait for the playback engine's completion and publish its measured position; do not fabricate the requested position. Discard a late completion if the song, session or command changed.

The controller receives `{"type":"result","id":"controller-command-id","ok":true,...}`. Successful seek, queue replacement and queue edits include the measured `device` and `serverTime`. A queue edit acknowledged without a newer player state returns `COMMAND_FAILED`. A transfer additionally requires a snapshot with `queue`, `index`, `position` and `repeat`, and confirmation that the source player has paused.

## Incremental queue controls

Use `queueEdit` to change the existing remote queue or playback preferences:

```json
{"type":"command","id":"append-1","deviceId":"ephemeral-id","action":"queueEdit","trackId":"local:t_song","queueRevision":"revision-1","operation":"append","track":{"id":"local:t_next","title":"Next song","duration":200}}
```

| Operation | Additional fields | Player behavior |
| --- | --- | --- |
| `append` | `track` | Append to effective playback order without interrupting audio. |
| `next` | `track` | Insert immediately after the current index, including in shuffle. |
| `remove` | `from` | Remove a pending entry; its index must be greater than `queueIndex`. |
| `move` | `from`, `to` | Move to the final index indicated; both indices must be after the current entry. |
| `clear` | none | Remove only entries after the current entry. |
| `jump` | `from` | Start the selected array entry from its beginning. |
| `shuffle` | boolean `value` | Set shuffle while preserving the current track and position. |
| `repeat` | `value`: `off`, `all`, `one` | Set repeat mode. |
| `volume` | numeric `value`: 0–1 | Set player gain, rather than system volume. |
| `mute` | boolean `value` | Mute or restore the previous gain. |

The core checks live presence, account, capability, current track and queue revision. `QUEUE_CHANGED` means the supplied revision is stale; `TRACK_CHANGED` means the song changed. Invalid indices, operations, values, track IDs or queue lengths return `INVALID_QUEUE`. While a queue edit or transfer is pending, conflicting commands return `DEVICE_BUSY`.

Serialize rapid append/next actions and use the latest confirmed revision for each. Index operations stay bound to the revision on which the user selected them. Stop pending edits after rejection, timeout, account or output changes. Do not automatically replay an operation after losing an ACK: the player may already have applied it. Queue edits should use the playback engine's incremental operations and preserve current audio; complete replacement is reserved for `playQueue`.

## Limits and recovery

- At most 1,000 queue entries; duplicate IDs are allowed and meaningful.
- State containing a queue must fit within 2 MiB minus 1,024 bytes. Basic state is limited to 16 KiB. WebSocket messages and per-connection outbound buffering are capped at 2 MiB.
- All retained queue JSON shares a 16 MiB global budget. Exceeding it closes the publishing connection. A player with a larger queue should publish basic state rather than truncate the queue or stop playback.
- At most 512 connections globally, 16 per account, 40 messages per second per connection and eight pending commands per controller.
- Missing hello, stale state and missing pong expire presence; successful ping/pong alone does not prove current playback state. Presence, live devices and pending commands disappear after a server restart. See the separate paused snapshot below.
- `4001` means an expired/revoked session. `4000` means a replacement connection. `1008` means an invalid message or limits violation. `1012` requests reconnection after maintenance; preserve the session and reconnect with backoff, then resend full state.
- Network failures, `429` and HTTP `5xx` are recoverable errors, not proof of an expired session. Preserve tokens and the account's library mirror, respect `Retry-After`, and retry appropriately. A genuine authentication `401` invalidates the session.

Tests exercise this contract against both Rust and Node, including duplicate entries, late controllers, incremental commands, stale revisions, metadata sanitization and account isolation. Playback-engine behavior, background operation and system interruptions still require testing each mobile client on its devices.

## DuoMusic 1.9 playback policy and handoff

The policy belongs to one music server. The server maps the authenticated directory subject to a stable local identity, also used by its local owner. `GET /api/v1/auth/me` returns `playbackMode`. A single-output node can serve many accounts concurrently.

* Use `GET /api/v1/owner/playback-policy` as the linked owner or `GET /api/v1/admin/playback-policy` as a local administrator. PUT to the same route with `{"scope":"server","mode":"single"}` or `{"scope":"user","memberId":"…","mode":"multiple"}`. Use `inherit` to remove an override. Only local administrators can set a `userId` for a local account.
* On nodes advertising `playbackPolicy`, a browser with capability `output` uses a per-page random 32-hex `deviceKey`. Claim `POST /api/v1/playback/output` with `action=claim`, `deviceId` equal to that key and `trackId` before assigning the media URL. Append the same device ID as `output` on authenticated audio requests. The ID carries no authorization. Range reads, retries and seeks share the grant. Prepared HEADs and permitted file downloads remain separate.
* In single mode, simultaneous claims are serialized. A conflict returns HTTP 409 with `PLAYBACK_IN_USE` and the current `turn`. Prefer a confirmed Connect transfer. If remote controls are unavailable, a user may explicitly choose `take` with the observed turn. Pulse and release require the current device ID, turn and track. A stale release cannot clear a newer selection.
* Live WebSocket samples refresh the output. A listener without Connect can use `pulse` with `wait=true` to watch its own output for up to 12 seconds. Replacement wakes that request with HTTP 409. It grants no permission to list, inspect or control another device. Unattended reservations expire after 20 seconds. Existing streams recheck the session and lose their permit on replacement. Previously downloaded offline data is outside the live protocol.
* `ready` and `devices` advertise the effective mode. In single mode, follow the other device indicated by `activeDeviceId`, including a paused session. In multiple mode each device plays independently until its user selects a remote controller. A `playbackLost` message tells an output-aware client to pause. Older clients receive a pause command.
* `handoff` identifies players that accept an ordered `playQueue` with `handoff=true`, `position`, `playing`, `repeat` and `shuffle`. Transfer the actual queue order and index, including duplicates. Do not shuffle a transferred queue a second time. The old player first publishes a pause and acknowledges the transfer, then the destination starts at the confirmed media position.

## DuoMusic 1.10 paused playback

A native node advertises `capabilities.playbackResume`. The music session replies to login, exchange and `/auth/me` include `playbackResume` and the effective `playbackMode`. A user override takes precedence over the server default.

* In `single` mode discard device-specific queue, playhead and automatic reload state for this identity. If `devices.activeDeviceId` identifies a live player, follow it. Wait for a deliberate transfer before starting another stream. After an explicit empty focus or a fresh session without a receiver, request `GET /api/v1/playback/resume` from the authenticated music route. A dropped socket alone does not release a live output.
* The response includes `playbackMode` and `snapshot`. A null snapshot means there is no available resume point. Otherwise the snapshot supplies the ordered `queue`, `index`, `position` in seconds, `repeat`, `shuffle`, `updatedAt` and `playing: false`. Build the artwork and stream URLs for the active route. Display the selection in pause without fetching the audio. Ignore late replies if the user, route, mode, selection or output has changed.
* The node retains one snapshot per stable local identity. Only accepted state from the current output can update it. A queue revision change writes bounded metadata. Playhead updates use a small separate row. Pauses, seeks, play order changes and track changes are checkpointed promptly. Normal playback uses periodic samples. Optional `position` and `track` on a valid `pulse` or `release` support a browser without a live socket. A basic state or restricted report can preserve the current song alone.
* On pagehide, send the last sample before releasing the output. Suppress further publications until pageshow. In particular, a later visibilitychange must not cancel the authenticated release by publishing a null state on the closing socket.
* The browser never supplies another listener's identity. The endpoint applies that session's current sources and excludes disabled sources. Grant changes, membership removal and the transition to independent playback remove the applicable snapshot. This state is excluded from portable backups, public discovery and activity reports. Existing history and separately managed offline copies have their own storage.
* In `multiple` mode continue using independent per-device queues. Older servers support the previous behavior. Do not upload a pre-existing device queue to seed a new shared snapshot. The first accepted playback after upgrading creates it.

## DuoMusic 1.11 · listening rooms (Jam)

The music server owns an in-memory room, playback clock and ordered queue. Room traffic uses the authenticated Connect socket. Each audible device uses its own music session to request media. The directory does not issue Jam invitations or decide who can play a track.

1. Check `capabilities.jam`, authenticate and send `hello` with `role: "both"` and `"jam"` in `capabilities`. Keep the existing output reservation flow. New nodes confirm support in `ready.jam`. A Jam does not replace the per-account playback policy.
2. To create a room, send the initial ordered queue and an index. Track IDs may repeat. The default UI uses one speaker, the host, with guest controls off.
3. Share the 12 hexadecimal characters or a link built from the trusted web origin and the fragment `#jam=CODE&server=SERVER_ID`. Strip the fragment before showing a confirmation dialog. Require a valid membership on that exact server and permission to use Connect. Leave the room only by explicit request or after a disconnect. Never log the invitation or the reconnect token.
4. To join, send `{"type":"jam","action":"join","code":"ABCDEF123456"}` using a real code. The receiver obtains a complete state. A subsequent `room` event may omit an unchanged queue. If an event arrives without the expected queue, request `sync`. Discard revisions older than the current revision for that room.

```json
{
  "type": "jam",
  "action": "create",
  "mode": "speaker",
  "openControls": false,
  "queue": [],
  "index": 0,
  "position": 0,
  "playing": false
}
```

### Verified route change in 1.12

For a player changing routes on the same music node, retain the device ID and validate the new TLS origin, server ID, issuer and current identity first. The destination must be explicitly permitted. A relay requires a user choice. Never retry a failed queue operation or upload on another route.

- With `capabilities.routeMove`, a successful claim or takeover supplies a private `moveProof` in addition to the conflict turn. Keep the proof in memory. An ordinary conflict never supplies it.
- POST `/api/v1/playback/output` to the verified session with `action=move`, `deviceId`, `turn`, `trackId` and `moveProof`. The node rebinds the existing slot atomically, retaining progress and the listening record. New requests on the old slot expire. A retry in the destination session can recover a lost success response. A stale proof for a different slot cannot claim an output.
- A live Jam socket receives an independent `moveProof` scoped to that peer. The replacement socket presents it as `jamMove` in its hello while the old socket is still live. The node checks account, device, Connect permission, playback focus and every source before returning `jamMoved=true` and the new frame. Keep the room clock and queue. A genuine host disconnection still pauses the room and uses the normal grace interval.

### Output and clock

The server supplies `startAt` and `serverTime` as Unix milliseconds, `position` and `duration` as seconds. Use `clock` with a local `sent` timestamp, measure the round-trip time and estimate the offset from the midpoint of the best recent sample. In a playing room the expected position is `position + max(0, serverNowMs - startAt) / 1000`. Cap it at the known duration. Wait until the scheduled start and compensate for buffering on startup. The web player makes small rate corrections and seeks for larger drift. Browser autoplay rules and physical output delay still apply.

In `speaker` mode only the member matching `speaker` may render audio. A passenger stops any decoder, releases the active turn and renders the shared progress from the clock, with no background prefetch. In `together` all members listen, but only the designated speaker signals `ended` for the current epoch. Stale or duplicate end events do not advance the queue twice.

### Commands after joining

Send `type: "jam"`, `roomId`, `epoch` and `playlist` using the latest values from the server. An epoch changes on a transport discontinuity. A playlist revision changes on a queue replacement or edit.

| Action | Fields | Who |
| --- | --- | --- |
| `append`, `nextUp` | `track` | Members. Without control permission, a request to play next is appended instead. |
| `play`, `pause`, `next`, `previous`, `seek` | `position` for seek | Host and members with control permission |
| `replace`, `jump`, `move`, `remove`, `clear` | Ordered `queue` and `index` for replace. Index `from` and optional `to` for structural edits. | Controllers |
| `repeat`, `shuffle` | Cycle repetition or toggle shuffle | Controllers |
| `options` | `mode`, `target` member ID and `openControls` | Host |
| `kick`, `host` | `target` member ID | Host. Passing ownership rotates the invitation and recovery token. |
| `rotate`, `end` | Current room | Host |
| `sync`, `leave` | Current room | Members. Leaving as host ends the room. |

The server checks all participants' grants at join and for new tracks. Membership changes are reconciled during broadcasts. An expulsion blocks that account in the room. Clients should explain `JAM_SOURCE` without revealing names of private libraries. On `JAM_CHANGED`, use the new queue before retrying. An invitation is limited to 10 join attempts per minute per account. Rooms allow at most 24 participants and 500 tracks within 512 KiB, and expire after 12 hours. The node caps concurrent rooms at 64.

A disconnected host pauses the room and may rejoin for 25 seconds with `{"type":"jam","action":"rejoin","roomId":"…","reconnect":"…"}`. Only that account may use that proof. A successful rejoin rotates the proof. A room ends on a node restart. Clients must clear the room and release the output on `left`, logout or a server switch.

The [interactive contract](https://duomusic.net/desarrolladores#musica) includes `JamRequest` and `JamEvent` under the Connect endpoint. Exercise the protocol with `test/jam.test.js` and the isolated two-account browser scenarios.
