# Architecture

TorrStream Lite is one Rust process: an HTTP server ([axum](https://github.com/tokio-rs/axum)) in front of a modified [librqbit](https://github.com/ikatson/rqbit) torrent engine whose only storage is a fixed RAM cache. The Mac app is a Swift window with a WKWebView. It starts the server on a free loopback port and shows its control page, which is static HTML/CSS/JS compiled into the server binary.

```mermaid
flowchart LR
  subgraph Mac["Mac app (macos/App.swift)"]
    Page["WKWebView<br/>control page (ui/)"]
  end
  subgraph Server["torrstream-lite (src/)"]
    HTTP["server.rs<br/>native and TorrServer API"]
    TV["network.rs<br/>TV access listeners"]
    Cache["cache.rs<br/>RAM cache"]
    Engine["librqbit<br/>(vendor/rqbit)"]
  end
  Page -- "HTTP, 127.0.0.1" --> HTTP
  Player["VLC / IINA"] -- "range requests" --> HTTP
  Lampa["Lampa on a TV"] -- "HTTP, LAN :8090" --> TV
  TV --> HTTP
  HTTP --> Engine
  Engine --> Cache
  Engine --> Swarm["trackers, DHT, peers"]
```

## Rust modules

| Module | Responsibility |
| --- | --- |
| `main.rs` | Command-line options, the engine session (upload off, DHT without persistence, connection limits), server start and graceful shutdown |
| `serve.rs` | Serves the routes on a listener, in place of `axum::serve`: the time a connection gets to send a request, how many connections a listener serves at once, and keeping a socket until its client has read what was sent |
| `server.rs` | Routes and browser-origin checks, adding and stopping the one active torrent, range streaming, preload, the TorrServer-compatible routes, releasing an idle torrent |
| `cache.rs` | `RamFactory` and `RamStorage`: one anonymous memory mapping split into piece slots, reserved before network requests, least-recently-used eviction |
| `network.rs` | TV access (in the app: **Home network → Allow other devices**): finds the Mac's private LAN addresses and runs one listener per address on the TV port, checked again every 3 s |
| `range.rs` | Parses a single HTTP byte range |
| `memory.rs` | The server's memory for the app: the physical footprint on macOS, as Activity Monitor shows it, and the resident size. And for measuring a run from outside: its peak, and the processor time used |
| `tls.rs` | Root certificates for HTTPS torrent URLs and trackers: the system's, or on Linux, when the system has none, the built-in list |

Options: `--listen` (default `127.0.0.1:8090`; the Mac app passes port 0), `--cache-mib` (96; Settings → Cache changes it for the next torrent, see `POST /api/cache`), `--peers` (20), `--idle-seconds` (300, 0 turns it off), `--tv-port` (8090, the port TorrServer apps expect), `--allow-origin` and `--allow-host` (both repeatable, see [Security](#security)), `--no-dht`, `--ipv4-only` (a system that can't open an IPv6 socket gets it by itself: the engine's sockets otherwise take both protocols, and the session wouldn't start), and `--exit-on-stdin-close` (the Mac app's: exit when standard input closes). The server prints `TORRSTREAM_LISTEN=http://…` once it listens; the Mac app reads that line.

The engine's local changes are listed in [vendor/UPSTREAM.md](../vendor/UPSTREAM.md). They only apply when the storage is the RAM cache.

## Memory

- One shared, anonymous RAM mapping, **96 MiB by default**; the Mac app offers 192 and 256 MiB too. No video files, disk cache, session database or DHT persistence.
- The readers' window is one range of pieces per reader, not a list, and the next piece to download is found by skipping downloaded ones a word of bits at a time. Nothing builds a set for each new piece; eviction still looks at each cached piece once. This matters with small pieces: a 96 MiB cache of 16 KiB pieces has 6,144 slots, and it all runs under the engine's lock for every piece.
- A reusable piece slot is reserved **before any network request**. Every connected peer can download a wanted piece at the same time; the readers' window bounds how many. No payload allocation grows with torrent size.
- Only the windows that active HTTP readers request are downloaded. There's no background whole-file download.
- Readers' windows and pieces being verified are protected from eviction. Eviction clears the engine's HAVE and per-file counters, so backward seeks download again correctly.
- After a seek, obsolete requests are cancelled and late replies are discarded safely. Slots are reused after their writers finish. Reads and eviction coordinate through the same engine lock.
- A piece readers want moves to the next peer that asks when its peer has sent nothing at all for 5 s since taking it (it choked us or stopped; a slow peer's new piece waits behind its earlier requests, so any chunk counts), or has had it 10 times longer than the asking peer's average piece time (3 times for the piece a reader is at, or when there's nothing new to download). The chunks already received stay, and a piece taken over doesn't count toward the new peer's average. Peers often choke a client that doesn't upload, and without this one peer could hold back the piece a player is waiting for.
- At most 20 connected or connecting peers by default, 16 outstanding block requests per peer, 256 discovered peer candidates, and for a magnet link's details 16 connections at a time, of which four may be receiving them (up to 2 MiB each); most peers a tracker or the DHT gives never answer, and each takes seconds to fail. Peers stay connected while the torrent is loaded, also between a player's requests, so a seek doesn't wait for reconnections: RAM storage selects no files, so the engine must never treat it as finished, and it tells trackers the torrent's size less what's cached as what's left, so they don't take it for a seeder (many send seeders no other seeders). Before a magnet link's details arrive the size isn't known, and trackers hear 16 KiB left, as from libtorrent.
- Once a reader's window is cached, or the player pauses, peers have nothing to send, and seeders send a keep-alive only every couple of minutes. Between messages an unchoked peer that has sent its bitfield and owes nothing may stay quiet. A request during this quiet period starts its own 15 s allowance. If the running read timer expires first, the server waits out the remaining allowance. Later requests in the same batch do not extend it. A partial message or a choked peer still times out. Before, every seeder was dropped this way, and the reconnect backoff (10 s, then a minute, then six) left a seek with no one to download from. Our keep-alives go out every 5 s, so peers don't drop us for silence.
- Peers still close a connection that asks for nothing: qBittorrent's engine does 60 s after it unchoked us (libtorrent's `timed_out_no_request`), others after a few minutes without data. A paused player asks for nothing, and so does a peer the read-ahead doesn't need. That's no failure of the peer's, so it isn't counted as one: the peer is set aside with its backoff cleared, and nothing connects to it while nothing is wanted, since it would only close the connection again. When a wanted piece has waited two scheduler ticks (100 to 200 ms) with no connected peer free to take it, or to take it over from a peer that stopped sending, one peer comes back per tick, the one that downloaded its pieces fastest first, so as many return as playback needs; a new stream, as after a seek, brings back all of them at once. Before, each such close moved the peer up the backoff (10 s, a minute, six, 36, then an hour), and after a pause of a few minutes there was nobody to download from until the torrent was loaded again. Seen on the router with three qBittorrent peers: all three closed 63 s after the downloads stopped. A peer must have sent a bitfield and unchoked us on that connection, and have no outstanding requests or pieces when it closes. It can reclaim its upload slot with Choke before closing or going silent. Peers that send bad data still back off. The scheduler retries a peer that delivered a verified piece immediately on demand. If it delivered none, attempts are spaced at least 10 s apart.
- The HTTP producer reserves space in its one-chunk queue before starting the next torrent read. The five-minute data timeout cannot run while that queue is full. When the player accepts the next chunk after at least ten seconds, the server queues standby peers as it would for a new range, unless the remaining range is already verified. This lets peers reconnect before the player reaches the next piece boundary.
- A RAM peer has the connection budget (5 s) to connect and advertise its first pieces. Each peer that has delivered verified video gets one retry after 1 s on a transport failure, including a refused or silent handshake. Further failures use the usual backoff until a new piece verifies. A protocol or verification error skips the quick retry. Connected peers retain their full 15 s reply allowance.
- For RAM streams, the connection queue chooses the next candidate after a permit becomes available. A peer that has delivered a verified piece ranks ahead of untried peers. Lower average piece times win within that group. Equal priorities keep queue order. The existing peer and address limits apply.
- Recovery requires an actual blocked read, identified by a registered stream waker on the missing piece. With replacements queued, an unassigned piece can displace an idle connection after 2 seconds. A stalled owner gets the existing 5 seconds and at least two more ticks for a normal takeover before disconnection. Without a replacement the normal 15-second read allowance applies. A connection that delivered verified data can then retry once without backoff. At most one connection is rotated every 2 seconds. A full HTTP send queue alone cannot trigger this.
- After 8 seconds of unresolved demand without a queued or connecting replacement, a public torrent can request another DHT lookup if DHT is enabled and there is room in the candidate table. It makes no announcement, takes at most 32 results over 8 seconds, respects a one-minute cooldown and is cancelled on stop. Trackers keep their existing intervals.
- Up to four simultaneous HTTP requests for one playback session, fewer when pieces are large. Each response has one 64 KiB queued chunk and a bounded producer buffer.
- Each listener serves at most 64 connections at once; more wait in the system's queue. A connection that's idle, or hasn't finished sending a request's headers, is closed after 30 s, so the connections of devices that went away don't pile up.
- A response starts at the requested position (a stream created at 0 and then moved would first ask peers for the start of the file) and waits for a slow torrent, ending only after five minutes with no data, so the player decides how long to wait: ending it early sends TV apps back to their menu. A preload waits as long, and playback clears it.
- Stop cancels slow readers and unmaps the cache. The idle clock uses monotonic time and starts at load or when the last stream or preload ends. An open reader prevents release even when a paused player stops reading. After five idle minutes the engine and video cache are released. For one torrent the server keeps its hash, its original link if available and up to 2 MiB of resolved torrent metadata in RAM. A new range by hash can then skip the magnet lookup or a second URL fetch. If the reconstructed metadata exceeds the cap, the original link is used. Overlapping ranges can wait up to two seconds for the same restore. Normal range, origin and cross-site checks still apply.

The cache limit is **not a cap on total memory**. Torrent metadata, network buffers, DHT, TLS, runtime threads and the OS need memory too. The target for the whole server is under 192 MiB; confirm it with real swarms and on the router.

Pieces must be at least 16 KiB, and the cache must hold at least three pieces: with 96 MiB, pieces up to 32 MiB fit. A torrent with larger pieces gets a clear error instead of going over the budget. The engine rejects zero piece sizes and totals that overflow its counters before computing any file ranges. Metadata is limited to 2 MiB, 131,072 pieces, 4,096 files and 512 GiB of content.

## HTTP API

### Playback diagnostics

`src/playback.rs` tracks only actual HTTP body producers. The longest range represents playback when several overlap, with the newest winning ties. The next unread file offset maps to the torrent's absolute piece offset. Count the consecutive verified HAVE bits there, subtract the already consumed part of the first piece, and cap at the file and range ends. This excludes unverified reservations, bytes in HTTP buffers and later cached regions separated by a gap.

Each producer keeps at most 13 samples of completed HTTP handoffs roughly one second apart. The estimate skips the initial sample and needs at least four seconds of remaining observations. A two-second gap discards the old rate. The same threshold distinguishes waiting for a torrent read from waiting to send to a player. The event log records player waits only after ten seconds so normal bursts of reads do not displace longer pauses. The clock uses monotonic time. The server samples aggregate peer presence and recovery counts each second even when the page is closed. Up to 32 events survive an idle release with the resume data. Events have a fixed description and relative time only. A Lampa drop keeps the events with the link for diagnosis after the player closes. Stop, Remove and replacement clear them.

The native status response includes `torrent.standby_peers` and `torrent.recovery` counters for queue promotions, rotations, extra DHT lookups and piece takeovers. The optional `torrent.playback` has the one-based file number, next unread position, state, `ready_bytes` and nullable `estimated_seconds`. There is no playback object during preload or when the player has closed the stream.

### Native API

| Request | Behavior |
| --- | --- |
| `GET /api/status` | Memory (`memory_bytes`, the footprint on macOS, and `resident_bytes`), cache accounting and the torrent's progress, without its files. For measuring a run: `peak_resident_bytes`, the most memory resident since the server started, and `cpu_seconds`, the processor time it has used |
| `GET /api/files` | The torrent's files; the page reads them once per torrent |
| `GET /api/peers` | Connected peers' counters, the torrent session ID, monotonic sample time and `events` in newest-first order |
| `GET /api/network` | TV access: addresses, port, and whether the caller may change it |
| `POST /api/network` | Loopback only: `{"enabled":true,"port":8090}`; the torrent keeps playing |
| `POST /api/cache` | Loopback only: `{"mib":192}` (4 to 256), the size of the next torrent's cache; a loaded torrent keeps its own. `/api/status` reports it as `cache_setting_mib` |
| `POST /api/torrents` | `{"link":"magnet:?..."}` or a torrent URL |
| `POST /api/torrents/file` | Raw `.torrent` bytes |
| `DELETE /api/torrents` | Cancels playback and releases the torrent |
| `GET/HEAD /api/stream/{file}` | Streams a **1-based** file index, with one HTTP byte range |
| `GET /licenses/app`, `GET /licenses/third-party` | The MIT license, and `THIRD_PARTY_NOTICES.txt`: the licenses and copyright notices of the crates compiled into the server |

TorrServer-compatible subset, used by Lampa: `/echo`; `POST /torrents` with the actions `add`, `list`, `get`, `set`, `rem` and `drop`; `POST /settings` action `get`; `POST /cache` action `get` (a summary, with empty per-piece and reader details); `POST /viewed` actions `list`, `set` and `rem` (for the current torrent, in RAM only); and `/stream?link=<hash-or-magnet>&index=1&play`. Lampa gives `add` 30 s and then asks `get` every 2 s until `file_stats` is there, because TorrServer answers at once. So `add` with a magnet link answers right away with the hash and `stat` 1 ("Torrent getting info", no `file_stats`), and a task resolves the link in the background, holding the add/stop lock; `get` and `list` show it meanwhile, and `drop`, `rem` and Stop cancel it. A lookup gives up after 85 s (`--lookup-seconds`), before Lampa's 45 tries end. Lampa shows only its own timeout, so the reason goes to the window: `/api/status` has `lookup` while one runs (peers found, asked and failed so far, the trackers that answered, the trackers that refused, and `tracker_error`: the reason they gave), and `add_error` after a torrent Lampa added didn't load. That says whether no peers were found or none answered, and what the tracker answered: a tracker that says the torrent isn't registered no longer has it, usually because it was replaced with a newer one, so only stale addresses are left in the DHT and on open trackers. Those answer for any torrent, so their answers don't hide the refusal; the message then calls it one tracker's word. The tracker's text is shown as it came, cut to 120 characters. The next add clears it; the window's own add gets the same reason in its reply. Lampa also adds the next torrent before it drops the last. Its `add` can replace the loaded torrent on the same device, while the app's own add still asks for Stop first.

While a video response is open, including a paused one, another client IP gets HTTP 409 for a conflicting Lampa `add`, `drop` or `rem`. The server compares the actual connection addresses, treating IPv4 and its mapped IPv6 form alike. The address lives only with the open stream and never enters history or status. The check and cancellation share the lock used to register readers. Requests for the same torrent can share it. A HEAD request or a preload by itself does not reserve the torrent. The control page's Stop always applies. This prevents accidental interruption on a shared LAN. It does not authenticate devices.

`drop` releases the torrent and keeps the original link and generic playback events in memory. A later `/stream?link=<hash>` can add it again. The idle timer also preserves metadata for the last torrent as described above. Stop, `rem` and loading another torrent forget it. Any other bare hash becomes a magnet link for DHT. `/stream` also supports `stat`, `m3u` and an asynchronous `preload`. Preload warms up to 8 MiB or a quarter of the cache, whichever is smaller, using the existing cache and one 64 KiB read buffer. Playback or Stop cancels an unfinished preload.

Not supported: the full TorrServer UI and settings API, a persistent library or view history (`save_to_db` isn't stored), `torrs://`, DLNA, search providers, transcoding, seeding and more than one active torrent. BitTorrent v1 (`btih`) is the supported protocol; pure v2 torrents aren't. Peers are reached with outgoing TCP connections.

Lampa's jQuery requests carry JSON but can label it as form data. The compatibility routes accept that, within the same 2 MiB request limit; native routes require real JSON.

Header names go out capitalized (`Content-Range`, not `content-range`), unlike the HTTP library's default (`serve.rs`). They mean the same in either case, but the player of a Samsung TV (`samsung-agent/1.1`, seen on Tizen 5.5), which plays the stream for Lampa there, looks for them in this case. Given lowercase names it took the stream for one that can't be searched, and answered every seek by asking for the file from its start again. With capitalized names it reads the index at the end of the file first, then asks for the position it wants.

## Security

- The Mac app binds the server to `127.0.0.1` on a random port. The standalone server's default is `127.0.0.1:8090`.
- **Host names.** A request whose `Host` isn't an IP address, `localhost` or a name passed with `--allow-host` is refused, and so is a malformed one (a port that isn't a number, or a Host longer than any real one). `.local` names work only on listeners that face the home network: any device there can answer for one and point it at the Mac's loopback server. A web page that rebinds its own domain to the server's address (DNS rebinding) still sends that domain, so it can't get through.
- **Browser origins.** A request with an `Origin` header is refused unless it's the same origin, an origin passed with `--allow-origin`, or, on the TorrServer-compatible routes only, Lampa's web origins: `https://lampa.mx` and `https://lampa.app` anywhere, and their plain `http://` forms only on listeners that face the home network, since plain HTTP can be faked on the way.
- **The origin of TV apps.** A TV app with Lampa's pages built in has no web address. It sends `null`, or `file://` from older engines: Lampa on a Samsung TV with Tizen 5.5 sends `file://` with every POST, and no origin at all with a GET. Both are accepted on the compatibility routes only by listeners that face the home network: the TV access listeners, and `--listen` on a non-loopback address (the router build). Any web page can send `null` from a sandboxed frame, and a page saved to a computer and opened there sends one of the two, so the Mac app's loopback server refuses both. While TV access is on, a web page open on a device in the home network can therefore still reach the TV address, like the TV itself.
- **Adding torrents.** `GET /stream?link=` adds a torrent that isn't loaded yet, as in TorrServer. A browser request marked `Sec-Fetch-Site: cross-site` or `same-site` (an `<img>` or `<video>` tag on another site sends no `Origin`) may only stream the loaded torrent, never add one. Players and TV apps' native code send no such header.
- **`/api/*` from other sites.** Requests marked `Sec-Fetch-Site: cross-site` or `same-site` are refused there, so another site's `<video>` or `<img>` can't take a reader slot or learn what's playing.
- **Frames.** Every response says `X-Frame-Options: DENY` and `Content-Security-Policy: frame-ancestors 'none'` (and `X-Content-Type-Options: nosniff`), so no site can show the control page in a frame and steer a click onto its switches.
- Approved preflights get the private-network header; browser and OS permission prompts still apply.
- `POST /api/network`, which turns TV access on or off, accepts loopback connections only.
- TV access listens only on private IPv4 addresses, skipping loopback, VPN, tunnel, container, Internet Sharing and virtual machine interfaces. By design it has no password.
- **Connections.** A client has 30 s to send a request's headers, counted from the connection's start or from the end of the response before, so an idle connection is closed too; clients open a new one for their next request. A listener serves 64 connections at once, and the TV access listeners and the loopback server each have their own 64, so devices in the home network can't use up the window's. A response in progress has no time limit, because a paused player may wait for hours, and neither has a request's body (2 MiB at most). A response is finished for the server once its last byte is in the system's buffer, which can be long before a paused player reads it, and the system throws away what a closed socket couldn't deliver within a few minutes. So a connection that ends while its client hasn't taken everything keeps its socket, and its place among the 64, until the client has, has closed, or the server stops; it only says that no more requests are answered there.
- **Outgoing HTTPS.** Torrent URLs and trackers are checked against the system's root certificates: the Keychain on macOS, and on Linux the files OpenSSL uses (`SSL_CERT_FILE`, `SSL_CERT_DIR`, or the usual places). A router may have none, and the server then didn't start; so on Linux, when the system has no root certificates, it uses Mozilla's list from the `webpki-root-certs` crate, built into the binary, and logs that. The Mac app doesn't include that list.
- The Mac app lets the page navigate only to the server's own origin, opens only the server's own stream addresses in a player, opens external links only from a fixed list of GitHub pages, and accepts native messages only from its own main frame (see [ui.md](ui.md#the-mac-window)). It starts the server with `--exit-on-stdin-close` and a pipe, so the server exits with the app even after a crash or Force Quit.

## Design decisions

- **One active torrent.** All playback shares one RAM budget, so adding another torrent requires stopping the current one.
- **No disk at all.** No files, no database and no DHT state. Quitting or stopping always returns the memory.
- **Bounded everything.** Every queue, buffer and table has a fixed limit, so a large or hostile torrent can't grow memory.
- **The cache is a single `mmap`.** Unmapping returns the pages to the OS at once instead of leaving them in an allocator's arenas.
- **Peer speeds are computed in the browser** from byte counters and a monotonic timestamp. There is no per-peer speed history on the server. Its separate playback event log never includes addresses.
- **No frontend framework or bundler.** `ui/` is served as it is, from inside the binary.
