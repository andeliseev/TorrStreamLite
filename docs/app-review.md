# TorrStream Lite review after 0.2.12

The running Keenetic server reported 0.2.12, a 96 MiB cache, a 20-peer limit and no active torrent. The original failure left no playback trace in that status response. The tests below reproduce three ways to run out of data after a pause. Any of them could explain the report. Identifying which happened on the TV requires a trace from that session.

## What changed

The TV can continue playing from its own buffer even when the server has stopped getting new bytes. The first useful check is whether the TV kept its HTTP request open. An open request keeps the server's reader alive. A player that closes its request can instead hit the five-minute idle release.

| Playback path | Cause in 0.2.12 | Change | Time to read 14 MiB before → after |
| --- | --- | --- | --- |
| Same request, peer closes | A peer that sent Choke before closing appeared to have refused downloads, even after serving the video. Reconnect backoff started at 10–20 seconds. | Remember whether it allowed downloads on this connection. Retry on demand when it owed nothing. A connection that never delivered a verified piece still has a retry limit. | 19.01 s → 0.20 s |
| Same request, peer stays | The running 15-second read timer could expire just after playback asked for more data. The only peer was disconnected before its reply arrived. | Give the first request after a gap its full allowance. Later requests in the batch cannot extend it. | 21.03 s → 3.04 s with a deliberate 3 s delay |
| New range after idle release | The server only remembered the link. Lampa requested the torrent by hash, which could require another magnet lookup or a fresh download of an expired URL. | Keep one resolved torrent in RAM, up to 2 MiB of metadata, and still release the video cache. Start the idle countdown when the last reader leaves. | 12.07 s → 0.06 s with a deliberate 12 s metadata delay |

These are individual local runs against a generated torrent, using a 6 MiB cache. They measure how long the simulated player took to read beyond the cache. They do not predict Internet download speed. The [Samsung TV observation](todo.md) was a retry after about ten seconds without data. Other players can behave differently.

The fixes are in [peer management](../vendor/rqbit/crates/librqbit/src/torrent_state/live/mod.rs), [the read loop](../vendor/rqbit/crates/librqbit/src/read_buf.rs) and [the HTTP server](../src/server.rs). Stop and Remove clear the remembered torrent even after release. Drop clears the metadata and keeps the original link and anonymous playback events. A late drop for another torrent is checked under the add/stop lock. A separate [metadata validation fix](../vendor/rqbit/crates/librqbit_core/src/lengths.rs) rejects zero piece lengths and overflowing sizes before calculating ranges.

## Peer recovery and diagnostics

The [recovery scheduler](../vendor/rqbit/crates/librqbit/src/torrent_state/live/recovery.rs) now considers the best queued peer when a slot becomes available. One test filled all 20 slots with peers that would not upload. A previously verified peer was waiting behind a new address. The server freed one slot, brought back the verified peer first and continued the same range. The longest wait was 2.13 seconds. With one slot and a peer accepting requests but sending only keepalives, the longest wait was 5.40 seconds. Both measurements used a local optimized build. A single slow peer with no replacement kept its connection through a six-second delay.

The [playback monitor](../src/playback.rs) distinguishes the two sides of the HTTP stream and records the last 32 events in RAM. The sidebar counts only contiguous verified bytes from the next read. **Download → Recent playback** remains useful after the TV drops the torrent.

## Verification

- **Long pause.** On macOS, one simulated Samsung-style range stayed open for 310 seconds with IPv4 only, 4 MiB pieces, 96 MiB of cache and three local peers. All three reclaimed their upload slots and disconnected. At 310 seconds there was still one reader. All three peers came back. The next 180 MiB matched byte for byte, with 26 cache evictions. The longest wait for a 64 KiB read was 1.11 seconds in the initial run and 1.01 seconds with playback diagnostics. At 310 seconds the second run reported 96 MiB reserved, 89.4 MiB ready, three peers on standby and no time estimate during the pause. Stop returned the cache allocation to zero.
- **Regression tests.** [The pause suite](../tests/pause.py) covers both HTTP paths, verified bytes past the cache, repeated pauses, seeks, stalled peers and cleanup. The local [Lampa](../tests/lampa.py), [streaming](../tests/e2e.py), [TV access](../tests/network.py) and [smoke](../tests/smoke.py) suites cover the API, origin checks, playback, corrupted data, cache teardown, 12 concurrent peers, IPv4 operation and shutdown. An initial LAN request timed out on both the unmodified and modified debug servers. The optimized server subsequently passed the LAN suite. The initial timeout remains unexplained.
- **Other checks.** App, engine and core unit tests, formatting, Clippy on the app, release helper, JavaScript syntax, peer rate tests, Swift type checking and router script syntax. The Keenetic artifact was cross-compiled and checked as a static ARM64 Linux executable. The archive's executable matched it byte for byte.
- **Limits.** No deployment, public swarm, physical TV playback, router execution of the new binary, or interactive macOS window test. The installed version was queried read-only. This local build still reports 0.2.12 until the release workflow assigns a version.

## Remaining findings

| Priority | Finding and impact | Recommended follow-up |
| --- | --- | --- |
| High for an untrusted network | [TV access](../src/network.rs) has no login. Other clients on a reachable home network can replace playback. [The router service](../scripts/router/S99torrstream-lite) inherits Entware's privileges. | Keep the listener on a trusted LAN. Test a dedicated service account and optional authentication with TV clients before changing the defaults. |
| Medium | [The control page](../ui/app.js) hides Stop whenever no torrent is active. That includes a pending lookup and the new idle metadata state. The API can clear an idle entry, but the window gives no way to do it. | Provide a clear action for the remembered torrent and cancellation for a native lookup. Keep the existing distinction between dropping and forgetting. |
| Medium | [The Mac file picker](../macos/App.swift) loads the entire file before enforcing the 2 MiB limit. A large file selected by mistake can consume memory on the main thread. | Read at most the limit plus one byte before sending data to WebKit. |
| Medium | [The HTTP listener](../src/serve.rs) limits header time and connection count. A slow request body or a vanished client can still occupy a slot for a long time. | Test bounded request-body time and dead-client detection independently of playback. A live paused player must retain its stream. |

## Checking an actual TV session

From the project directory, run `python3 tests/watch.py http://192.168.1.1:8090 --every 2` during playback, the pause and at least a minute after resuming. This reads counters only. Note the time playback resumes and the time it stops.

- In `player` the server is waiting for the TV to accept more data. In `buffering` it is waiting for data from the torrent. If the state stays `playing`, check whether peer count and speed recover once buffered data runs low. Zero speed during the pause alone is expected.
- If the state goes through `loaded` and `idle`, the TV released its reader. Check whether a new range starts playback or the server stays idle.
- If the server stops answering or its uptime resets, check the router's memory and service log. For a controlled reproduction, [debug logging](development.md#what-the-tests-cover) reports each range and why it ended.
