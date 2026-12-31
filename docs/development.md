# Development

Run the commands below from the repository root.

## Requirements

- Rust: tested with 1.99.1; `Cargo.toml` asks for 1.94 or later. `scripts/cargo.sh` uses a project-local toolchain under `.build/` when there is one, and the system's otherwise. Dependency versions are pinned in `Cargo.lock`.
- macOS with the Xcode Command Line Tools, for the Mac app. It's built for the Mac's own architecture and runs on macOS 12 or later.
- Python 3.11 or later, for the tests and the release helper. Node.js, only for `tests/peer-rates.cjs`.
- FFmpeg, only for the optional 4K video test.

## Build the Mac app

```sh
sh scripts/build-macos.sh
```

Open **`dist/TorrStream Lite.app`**. Quit and reopen the app after rebuilding, to load the new server. The build also updates the app's date and registers it with macOS, which keep Finder and the Dock from showing an old, cached icon. If the Dock still shows one, restart it with `killall Dock`. The files in `ui/` are compiled into the server, so rebuild after editing them too. The app is ad-hoc signed, not notarized. The window, the player and the video decoder use memory of their own, apart from the server memory the app shows.

Packaging a DMG (`sh scripts/package-macos.sh`, into `release-assets/`) and the Keenetic build and its archive ([router.md](router.md#build-it-yourself)) are separate steps.

To run only the server, for example to work on the control page in a browser:

```sh
sh scripts/cargo.sh run -- --listen 127.0.0.1:8090
```

Then open <http://127.0.0.1:8090>.

## Tests

Before you push:

```sh
sh scripts/cargo.sh fmt --all
sh scripts/cargo.sh clippy --locked --all-targets -- -D warnings
sh scripts/cargo.sh test --locked
python3 tests/release.py
node tests/peer-rates.cjs
python3 scripts/notices.py --check
```

The engine's own unit tests, in `vendor/rqbit`, aren't part of `cargo test`. They run in the engine's workspace, with its own `Cargo.lock` and the features the app uses. They cover librqbit, where all the local changes are, and stay on the local machine:

```sh
sh scripts/cargo.sh test --locked --manifest-path vendor/rqbit/Cargo.toml -p librqbit --no-default-features --features rust-tls,disable-upload --lib --target-dir target/rqbit-tests
sh scripts/cargo.sh test --locked --manifest-path vendor/rqbit/Cargo.toml -p librqbit-core --no-default-features --features sha1-ring --lib --target-dir target/rqbit-tests
```

When the engine's manifests change, update its lockfile with the same command without `--locked`, check that the change to `vendor/rqbit/Cargo.lock` is only what the manifests ask for, and commit it.

The streaming tests start a real server against a local BitTorrent peer that serves generated data. They use `target/release/torrstream-lite`, which `scripts/build-macos.sh` builds; after a debug build (`sh scripts/cargo.sh build --locked`), add `--binary target/debug/torrstream-lite`.

```sh
python3 tests/e2e.py --cache-mib 6 --size-mib 64
python3 tests/e2e.py --cache-mib 6 --size-mib 64 --corrupt-first --report test-results/corruption-recovery.json
python3 tests/e2e.py --cache-mib 6 --size-mib 64 --stalling-peer --report test-results/stalling-peer.json
python3 tests/e2e.py --cache-mib 16 --size-mib 48 --peers 12 --peer-mbps 10 --report test-results/many-peers.json
python3 tests/e2e.py --cache-mib 96 --size-mib 256 --rate-mbps 80 --report test-results/router-profile.json
python3 tests/pause.py
python3 tests/pause.py --large-pieces 2 --report test-results/shared-2.json
python3 tests/pause.py --large-pieces 2 --router-pause 30 --report test-results/pause-2.json
python3 tests/pause.py --large-pieces 4 --report test-results/shared-4.json
python3 tests/pause.py --large-pieces 8 --report test-results/shared-8.json
python3 tests/pause.py --large-pieces --router-pause 30 --report test-results/large-pause.json
# Also try a held Lampa range past the router's five-minute idle interval.
python3 tests/pause.py --idle-seconds 300 --pause 310 --idle-kick 60
# An hour with the Keenetic cache and piece sizes, using local peers.
python3 tests/pause.py --router-pause 3600 --report test-results/hour.json
python3 tests/lampa.py
python3 tests/network.py
python3 tests/smoke.py
```

`tests/smoke.py` is the short run the release gives the Keenetic binary on an emulated router processor (`--runner`, see [Releases](#releases-github-actions)); without options it runs the Mac's own build. Its `--https-url` adds the one request in these tests that leaves the machine: it fetches that address as a torrent URL, to see the root certificates accept a real site.

To try a real 4K video, generate one with FFmpeg and offer it to the app through a local peer:

```sh
ffmpeg -f lavfi -i 'testsrc2=size=3840x2160:rate=24' -t 12 -c:v libx264 -preset ultrafast -crf 22 -pix_fmt yuv420p -movflags +faststart -an /tmp/torrstream-lite-4k-test.mp4
python3 tests/serve_fixture.py --video /tmp/torrstream-lite-4k-test.mp4
```

Paste the printed torrent URL into the app. The test peer reads the video from disk; **TorrStream Lite itself still keeps everything it receives in RAM**.

### What the tests cover

The local peer speaks the real BitTorrent protocol and never contacts public swarms. The engine's DHT is turned off in these tests.

- Whole files larger than the cache, with every byte checked
- Backward and forward seeks, suffix ranges, overlapping head and tail requests, and pieces that span files
- Magnet metadata exchange, rejecting and recovering from a corrupted piece, and bounded allocation
- A second peer that unchokes the engine and then answers nothing, as a peer that chokes it mid-piece does: the other peer takes over its pieces, and no read waits 15 s or more
- A paused player with a full cache, so peers have nothing to send for longer than the 15 s read timeout: they stay connected, and the next seek starts at once. The test peers drop a connection that stays silent for 12 s, as real ones do after a few minutes, so this also checks the engine's keep-alives
- A long pause with peers that close a connection that asks for nothing, as qBittorrent does after 60 s (the test peers after 3 s): nothing connects to them again while the player is paused; playing on gets its data within seconds, from as many peers as it takes; and a seek after a second pause starts at once, with every peer back. Then the end of a file, where one peer takes a piece and sends nothing while the others have closed their connections: one of them comes back for it (`tests/pause.py`)
- The regular `tests/pause.py` run checks that peers share 2 and 4 MiB pieces and download 1 MiB pieces individually.
- `tests/pause.py --large-pieces 2` paces 312 MiB of verified video at 80 Mbps. The same test accepts 4 or 8 MiB. Omitting the number selects 8 MiB. Ten local peers supply 1 to 28 Mbps each, 96 Mbps combined. The 96 MiB cache holds 48, 24 or 12 pieces respectively. The report includes time to the first 256 KiB, throughput after startup, waits over 500 ms, cache usage, scheduler counts and, where available, server CPU time and peak resident memory. The test also covers a seek to a short final block, an unresponsive source, a corrupt shared piece and a mid-piece disconnect.
- A 4 MiB piece in progress during a 250 ms gap between two requests at the same offset. `tests/pause.py` checks block offsets for duplicates, verifies the resumed data and checks that reservations for abandoned pieces are released. The same test distinguishes a refused TCP connection, a wrong torrent, a missing bitfield, a closed or silent handshake and stalled peers. Tests run with DHT disabled and check that low-buffer demand does not start a search in that mode.
- `tests/pause.py` combines a working tracker with four distinct refusal messages and an HTTP 403. It verifies that the tracker summary contains no sensitive text, only PEX additions are considered, and TCP failures and retries fall into the expected network groups.
- A late seeder during preload. The tracker withholds its only peer for 16 seconds and the peer takes another four seconds to offer an upload slot. The first connection must fill the 8 MiB startup buffer without a rotation (`tests/pause.py`).
- Run with one slot taken by a silent peer, then with all 20 slots taken by peers withholding upload slots. The test checks that pausing never causes a rotation, the original serving peer gets in ahead of an untried address, and 16 MiB arrive in the same response. It checks standby counts, verified data ahead, the player's wait state, and recovery events.
- The only verified peer closes during a pause. On reconnect it either refuses the handshake or accepts TCP and stays silent. The same range must continue past the 6 MiB cache without hitting the simulated TV's 10 s read deadline. A separate case uses 8 MiB pieces, a 96 MiB cache and two refused handshakes. It verifies the next 160 MiB and both quick reconnects. The optional `--router-pause SECONDS` run uses a 96 MiB cache and twelve local peers. It defaults to 4 MiB pieces unless `--large-pieces` selects another size. It holds a single range open, rejects twelve handshakes after resume and checks the next 180 MiB byte for byte.
- The smoke tests check the default µTP fallback, the per-peer protocol and the `--no-utp` switch. The app tests cover repeated gaps at different offsets even when download and delivery rates match. The engine tests check the DHT cooldown, retry limits, TCP preference and outgoing µTP against a loopback peer with no advertised port on the client.
- `tests/network.py` holds a TV stream open on the LAN address while a second Lampa client on loopback tries to add, preload and poll a different torrent and to drop or remove the current one. The original response must deliver 12 MiB through a 6 MiB cache. `tests/lampa.py` checks that the same TV can still switch torrents before closing its previous request.
- `tests/pause.py` also exercises a peer that sends Choke just before closing, a first block delayed 6 s across a 15 s read deadline without another peer to take over, and a new Lampa range after an idle release. The last case loads a magnet, closes the player and verifies that the cache is gone. It then delays metadata beyond the simulated TV's 10 s timeout and reads 16 MiB through a 6 MiB cache. Stop after a second idle release must forget the torrent. The test shortens the idle interval to 10 s for these cases.
- Twelve peers limited to 10 Mbps each: they all send at once, faster than four could
- One torrent at a time, invalid ranges, and HEAD requests that download nothing
- Stop during a slow HTTP response, cache teardown, and no files written by the server
- TV access: a reachable LAN listener, range streaming and LAN playlist links, refusing settings changes from the network, the opaque `null` origin of TV apps (accepted there, refused on the loopback server), stopping TV streams without stopping Mac playback, invalid ports and port conflicts
- A magnet link whose details never come, because its only peer is gone, its tracker returns no peers, or its tracker no longer has the torrent: the window's status counts the peers found and failed, then says why the torrent didn't load, with the tracker's own reason; and before the details come, the tracker isn't told that nothing is left to download
- Lampa's sequence: ping, form-labelled JSON from Lampa's web origin, adding by torrent URL, file selection, delayed preload progress, cache statistics, playback and seeking, watched positions and teardown; and that Lampa can't change TV access and other browser origins are refused
- Requests addressed to unknown host names (DNS rebinding) are refused, and a cross-site stream URL can't add a torrent
- Connections (unit tests): one that sends no request, or half of one, is closed when its time is up, and so is one left idle after a response, while one that keeps sending requests stays open and a response that pauses for longer goes on; connections over a listener's limit wait for a free place; stopping the server lets a response finish; a connection that ends with data its client hasn't read keeps its socket and its place until the client has, and gives them up when the server stops
- The smoke run: the server starts with no root certificates on the system (on Linux, where it then uses its built-in list), refuses a torrent URL whose HTTPS certificate no authority signed, streams a torrent through a cache smaller than the file, ends cleanly on SIGTERM, and starts and streams again with `--ipv4-only`, as on a system without IPv6
- Decoding a generated 3840×2160 H.264 clip through the Mac server: all 288 frame hashes and a seek match the original

Machine-readable results go to `test-results/` (not committed). The native window, a physical TV and the router still need manual checks; the router's are in [router.md](router.md#first-run-checklist), with `tests/watch.py` to record a run from the Mac.

To see what a TV's player really asks for, start the server with `RUST_LOG=torrstream_lite=debug`: every stream request is logged with its range and with how it ended (how many bytes went out, after how long, and who closed it), and `torrstream_lite=trace` adds all the headers of each request. A server run by hand on the Mac's address in the home network can stand in for the app or the router while you look: `target/release/torrstream-lite --listen 192.168.1.35:8091`, with that address entered in Lampa. That is how the two faults with a Samsung TV were found: its Lampa sends `file://` as its origin, and its player needs capitalized header names to seek.

### Measurements

On an Apple Silicon Mac, November 8, 2026, with the local peer:

| Test | Result |
| --- | --- |
| 256 MiB at 80 Mbps, 96 MiB cache | 110.81 MiB peak server memory |
| The same, after Stop | 14.59 MiB; cache released |
| 32 MiB with a 6 MiB cache | 19.02 MiB peak; never over the cache budget |
| Generated 4K clip through the bundled server | 288 matching decoded frames; the seek matched |
| Control page: add a torrent, then Stop | Server memory from 98 to 16 MiB |

These are a Mac's figures with local test peers, not a guarantee for Internet swarms, and there's no measured comparison with TorrServer yet.

On a router there is one run so far, recorded with `tests/watch.py` on 2026-11-11: a Keenetic Ultra (KN-1811: MediaTek MT7622B, two Cortex-A53 cores at 1.35 GHz, 512 MB RAM, kernel 4.9-ndm-5) with a build of the sources after 0.2.9, the default 96 MiB cache and 20 peers. It played a 4K film (21 GB, HEVC) from an Internet swarm to Lampa on a TV for 13 minutes, with four seeks:

| Reading | Result |
| --- | --- |
| Server memory, idle | 6.4 MiB |
| Server memory, playing | 112.5 MiB at its peak |
| Server memory after the film was closed in Lampa | 14.6 MiB; cache released within five seconds |
| Download while playing | 30 Mbps on average, 24 between the seeks, and up to 181 Mbps right after a seek |
| Processor while playing | 9% of one core on average, 37% at the fastest download |
| Peers | 10 to 15 |

Every status reading was answered while the server ran (also after the router was restarted, where the start script brought it back within a minute), the server logged nothing but its three starting lines, and by the viewer's account the film played and seeked without trouble; nobody timed the seeks. That router had root certificates and IPv6 of its own, so the built-in certificate list and the IPv4-only mode weren't used. Not measured yet: the router's own free memory and load while it plays, and a long run next to the home's other traffic.

A pause on the same router, 2026-11-27, with a build of the sources after 0.2.11 that sets aside the peers that close an idle connection (see [Memory](architecture.md#memory)); a film with 4 MiB pieces from an Internet swarm, read every 5 s from `/api/status`, `/api/peers` and Lampa's `get`:

| Reading | Result |
| --- | --- |
| Playing, the minute before the pause | 9 to 10 peers, 4.7 MB/s on average |
| During a pause of 4 min 57 s | Three peers closed their connections after about 35 s, three more within the first minute, and two were left at the end. Lampa's `total_peers` was 10 then: those two and the eight set aside |
| The first 5 s after playing on | 10 peers again, the eight that had left each on their second connection; 6.9 MB/s |
| The next 5 s | 10 peers, 8.0 MB/s; 60 MiB in those 10 s |

The download then stopped again, with the film paused, so nothing after those ten seconds was seen. A few hours earlier, with the build before this change and three qBittorrent peers connected, all three closed 63 s after the downloads stopped and came back 10 to 20 s later; the film was closed then.

On a Keenetic running 0.2.13, a paused stream had 90 MiB ready in a 96 MiB cache. Preloading a different torrent on a second TV closed the first stream even though playback never started on the second TV. The original torrent came back with no video reader. The next video request was for the following file. The server stayed up throughout.

## Third-party notices

[`THIRD_PARTY_NOTICES.txt`](../THIRD_PARTY_NOTICES.txt) holds the license texts and copyright notices of every crate compiled into the server, for the Mac app (`aarch64-apple-darwin`) and the Keenetic build (`aarch64-unknown-linux-musl`). The server shows it in **Settings → Third-party notices** (`/licenses/third-party`), and the Mac app and the router tarball include it. It's generated; don't edit it by hand. After changing dependencies, write it again and commit it with the change:

```sh
python3 scripts/notices.py
```

[`scripts/notices.py`](../scripts/notices.py) runs [cargo-about](https://github.com/EmbarkStudios/cargo-about) 0.9.3 with [`about.toml`](../about.toml) to find each crate's license files, and `cargo tree` for both targets to keep only the crates linked into the server: not the procedural macros and build scripts that only run during the build. It writes each license text once, under the crates it covers. It needs network access for the crates' sources, and cargo-about, once:

```sh
sh scripts/cargo.sh install cargo-about --locked --version 0.9.3 --features cli
```

The Release workflow runs `python3 scripts/notices.py --check`, which fails when the file isn't what the script would write. The script also stops when a linked crate has no license text of its own, which would leave out its copyright notice:

- **A license file the scanner misreads** (cargo-about falls back to the license's standard text): add a clarification for that file to `about.toml`, with the SHA-256 of the text it uses (`shasum -a 256 <file>` for a whole file; the part between `start` and `end` when it uses one). The checksum makes the clarification stop applying when a new version of the crate changes the file; check the file again then.
- **A crate that ships no license file:** take it from the crate's repository, at the commit in the published crate's `.cargo_vcs_info.json`, put it in `licenses/` and add it to `MISSING_LICENSES` in the script. The vendored engine's crates use upstream's notice, `vendor/rqbit/LICENSE`, and the Apache-2.0 text in `licenses/Apache-2.0.txt`.
- **A license that isn't in `accepted`** in `about.toml`: decide whether the app can include that crate. The list is in order of preference, so a crate that offers several licenses is listed under the first one it offers.

## Project layout

| Folder | Contents |
| --- | --- |
| `src/` | Rust server: HTTP API, RAM cache, TV access |
| `ui/` | Control page; compiled into the server |
| `macos/` | Native Mac window and `Info.plist` |
| `scripts/` | Mac build and DMG, Keenetic build, archive and start script (`router/`), Rust toolchain helper, release helper, app icon, screenshots |
| `tests/` | Local torrent peer, streaming, memory, network, Lampa, smoke and release tests, and `watch.py`, which records a running server's speed, memory and processor load |
| `vendor/` | The pinned librqbit engine with local changes ([UPSTREAM.md](../vendor/UPSTREAM.md)) |
| `licenses/` | License texts that crates don't ship themselves, for the [third-party notices](#third-party-notices) |
| `docs/` | These notes |
| `.github/workflows/` | The Release workflow |

`.build/` and `target/` hold the local toolchain and build caches. `dist/`, `release-assets/` and `test-results/` hold generated files. All of them are ignored by Git.

## App icon

The icon is drawn in [`app-icon.svg`](../app-icon.svg), built like Unified Mail's: a white play mark with three motion lines on a green tile with a wide rim. The same drawing is the sidebar logo in `ui/index.html`; change both together. To regenerate `macos/AppIcon.icns` (needs macOS 14 or later, which reads SVG):

```sh
xcrun swift scripts/make-icon.swift
```

## Screenshots

The README and the website show [`docs/images/screenshot-light.png`](images/screenshot-light.png) and [`screenshot-dark.png`](images/screenshot-dark.png). They're the real `ui/` files rendered in WebKit, like in the Mac app, with the sample data in `scripts/screenshots/mock.js`. After a visible change to the UI, render them again and copy them to the website's `torrstream-lite/` folder (see [Website](#website)):

```sh
python3 scripts/screenshots/make.py
```

With Pillow installed (`pip install pillow`) they're reduced to 256 colors, about a third of the size.

## Website

The home page, privacy policy and support page are at <https://andeliseev.github.io/torrstream-lite/>. They're in their own repository, [andeliseev/andeliseev.github.io](https://github.com/andeliseev/andeliseev.github.io), in `torrstream-lite/`, next to Unified Mail's pages, and GitHub Pages serves it. Clone it next to this one. Its README and CLAUDE.md say how to change and publish it: commit and push `main` (commit messages there are public).

If what the app connects to or keeps changes, update `torrstream-lite/privacy.html` there and its effective date.

## Code formatting

Rust uses `cargo fmt`, Swift uses Xcode's `swift-format`, and the control page uses Prettier 3.6.2. Prettier is only a formatter: nothing in the build needs Node.

```sh
sh scripts/cargo.sh fmt --all
xcrun swift-format format --in-place macos/App.swift
```

## Releases (GitHub Actions)

[`.github/workflows/release.yml`](../.github/workflows/release.yml) tests, builds and publishes a release in one click. It needs no secrets: it uses the repository's built-in `GITHUB_TOKEN`. Repository rules must let GitHub Actions push to `main`, for the release commit.

**To release:** **Actions → Release → Run workflow**, choose what to raise and what to build, and run it:

| Choice | From 0.2.2 | Use for |
| --- | --- | --- |
| `patch` (default) | 0.2.3 | Fixes |
| `minor` | 0.3.0 | New features |
| `major` | 1.0.0 | Big changes |

Or type an exact version (e.g. `0.3.0`) in the second box; it wins over the choice. Versions are plain `X.Y.Z`.

The third box picks the downloads: **macOS** (default), **macOS and Keenetic**, or **Keenetic**. The README's Download link points to the latest release, so after a one-platform release the other platform's file isn't there until a release includes it again. Older releases still have it.

To see what a run would release:

```sh
python3 scripts/release.py next --bump patch
```

It prints the last release and the next version. The last release is the highest `vX.Y.Z` tag on GitHub (`git ls-remote --tags origin` lists them). The run is named "Release (patch, macOS)" or "Release (0.3.0, macOS)" in the Actions list, and its summary page names the version.

The workflow then:

1. **Tests:** formatting, Clippy, unit tests, the release helper and peer speed tests, the [third-party notices](#third-party-notices) and the engine's own tests, then the streaming, Lampa, TV access and smoke tests against a local peer, on Linux. If anything fails, nothing is committed or built.
2. Works out the version with `scripts/release.py next`. It stops if that isn't newer than the last release, or is lower than the version already in `Cargo.toml`.
3. Sets it in `Cargo.toml`, `Cargo.lock` and `macos/Info.plist` (`scripts/release.py set`). Each job does this in its own checkout; nothing is committed yet.
4. Moves the **Unreleased** lines of [`CHANGELOG.md`](../CHANGELOG.md) under `## X.Y.Z (date)` (`scripts/release.py changelog`), leaving an empty Unreleased section for the next changes. With nothing under Unreleased, the run shows a warning and the release has no "What's new".
5. Creates a draft release `vX.Y.Z` whose text starts with **What's new** (those changelog lines), replacing a draft left by a failed run.
6. Builds the chosen platforms in parallel, with the new version, and uploads them to the draft, each with a `.sha256` file:
   - **macOS:** builds the app on an Apple Silicon runner, verifies its signature, runs the Lampa test against the server inside the app, and packages `TorrStream-Lite-X.Y.Z-macos-arm64.dmg`.
   - **Keenetic:** cross-compiles a static ARM64 Linux binary with `cargo-zigbuild` and checks that it's static ARM64. The build machine can't run it, so QEMU does, as a Cortex-A53, the processor of ARM64 routers (`qemu-aarch64 -cpu cortex-a53`): `tests/smoke.py` checks that it prints its version, starts without the system's root certificates, answers `/api/status`, streams from a local peer, also with IPv4 only, and accepts GitHub's HTTPS certificate with its built-in list. QEMU runs the program on the build machine's kernel, so this says nothing about a router's kernel or speed. Then `scripts/package-router.sh` packs `TorrStream-Lite-X.Y.Z-linux-arm64.tar.gz`: the binary, the start script, `LICENSE` and `THIRD_PARTY_NOTICES.txt`.
7. Only if every build succeeded: commits the version and changelog changes as "Release vX.Y.Z" to `main`, authored by whoever ran the workflow (with their GitHub noreply address, so no bot appears among the contributors), and publishes the release with its `vX.Y.Z` tag on that commit. Run `git pull` afterwards, before you commit locally.

**If a run fails,** fix the cause and run it again with the same choice. A failed test or build leaves `main` as it was, and the tag doesn't exist yet, so the same version comes out and its draft is replaced. If something was pushed to `main` while the release ran, the last step stops rather than release a commit that wasn't built; run it again. If the release commit was pushed but the release wasn't published, the next run reuses that commit and the changelog's notes.

**Before releasing,** check the Unreleased lines in `CHANGELOG.md`: they become the release notes as written. Don't set the version locally: the workflow does it.

**Notes:**

- There's no separate workflow for every push. The Release workflow runs the same tests before it builds anything, so run the [tests](#tests) locally before you push, and a broken `main` is caught at the latest when you release. The Swift app and the macOS-only Rust code are first compiled in the macOS build, which still runs before anything is committed.
- On a private repository, Actions minutes count against the account's monthly allowance, and macOS minutes count ten times. Each macOS release builds the app once. On a public repository the minutes are free.
- The Mac app is ad-hoc signed and not notarized. The release notes explain **Open Anyway**.

## Manual test checklist

- [ ] First launch from the DMG on a Mac that never had the app: Gatekeeper's Open Anyway, the window opens, Idle, server memory around 15 MiB
- [ ] Add a magnet link with reachable peers: the files appear within a minute
- [ ] **Play**: VLC (or IINA) starts; seek forward and back; speed and cache update, and the status says Streaming
- [ ] **Download**: peers appear with speeds; after closing the panel, `/api/peers` isn't requested any more
- [ ] **Stop & release RAM**: server memory drops back near idle
- [ ] Add a second torrent while one is loaded: a clear message to stop the first
- [ ] Turn on **Allow other devices**: the address appears with port 8090; Lampa on the TV connects, lists the files, plays and seeks
- [ ] Lampa installed on a Samsung TV: it opens a torrent (its origin there is `file://`), and a seek lands where it was sent (the TV's player needs capitalized header names)
- [ ] Turn it off while the TV plays: the TV stream stops, Mac playback continues
- [ ] Change the port in Settings, quit and reopen: the switch and the port are kept
- [ ] Settings → Appearance: System, Light and Dark switch the page and the titlebar; the choice is kept after reopening
- [ ] Drag the window by its top edge; double-click there to zoom. Resize it: the sidebar keeps its width and the file list takes the rest; quit and reopen: size and position are kept
- [ ] ⌘O adds a .torrent file; so does dropping one on the window, and pasting a magnet link outside the text field
- [ ] Menus: About shows the icon and version; ⌘W, ⌘M and ⌘H work
- [ ] Quit while a magnet is still resolving: no `torrstream-lite` process is left (Activity Monitor)
