# Changelog

What changed in each version of TorrStream Lite. The newest is at the top; each release's notes on GitHub show the same list.

## Unreleased

## 0.2.18 (2026-12-31)

- When the video buffer repeatedly runs out, the server searches for more peers sooner. It also gives a peer that previously sent verified video a second quick chance to reconnect if playback still needs data.
- TorrStream Lite now tries outgoing µTP by default when TCP is slow or refused. Use `--no-utp` to connect to peers over TCP only. The default cache stays at 96 MiB and the peer limit stays at 20.
- Open **Download** to see whether each peer uses TCP or µTP alongside its speed and received bytes.

**Known issue.** Lampa can still skip to the next episode after a long pause if the TV disconnects and never requests the current episode again.

## 0.2.17 (2026-12-27)

- Movies with 2 MiB torrent pieces can start sooner and buffer less when peer speeds vary. Several peers can now finish the same piece together and keep the parts already downloaded if one peer disconnects. The default cache stays at 96 MiB.

**Known issue.** Lampa can still skip to the next episode after a long pause if the TV disconnects and never requests the current episode again.

## 0.2.16 (2026-12-27)

- Movies with 4 MiB torrent pieces can start sooner and buffer less when peers send at different speeds. Several peers can now help finish the same piece, and the default cache stays at 96 MiB.

**Known issue.** Lampa can still skip to the next episode after a long pause if the TV disconnects and never requests the current episode again.

## 0.2.15 (2026-12-26)

- Movies with torrent pieces of 8 MiB or more can start sooner and buffer less. Several peers can now supply different parts of the same piece. The default cache stays at 96 MiB.
- When playback is slow to start or the buffer runs low, the server looks further for new peers and gives late connections time to start sending video.
- If a TV quickly retries the same range, the server can reuse blocks it already downloaded.
- Peer diagnostics now distinguish tracker refusals, HTTP errors and failed connections, and show how often peers help finish a piece.

**Known issue.** After a long pause, Lampa can still skip to the next episode if the TV connection closes and the player never requests the current episode again.

## 0.2.14 (2026-12-26)

- Opening a different torrent in Lampa on a second TV no longer interrupts a playing or paused stream on the first TV. To switch to a different torrent on the second TV, close the first player or press **Stop** on the server page.
- After a long pause, TorrStream Lite reconnects to peers while the TV still has buffered video. If a previously working peer refuses the connection or goes silent, the server retries sooner. This can prevent Lampa from skipping to the next episode.
- Short gaps between the TV's normal reads no longer fill **Recent playback** and hide what happened during a pause.

## 0.2.13 (2026-12-25)

- When connections fill up, peers that have already delivered verified video get the next available places first. A stalled stream can now replace a peer that stays connected without sending data.
- The sidebar shows how much verified video is ready ahead of the player and, when there are enough recent reads, an estimate in seconds. The Playing badge also follows playback started on the TV.
- Open **Download → Recent playback** to see whether the server was waiting for peers or for the player, and when playback recovered. The last 32 events stay in RAM.

- Fixed more cases where Lampa could play the buffered part of a film after a pause and then return to the menu. A peer can now take its upload slot back before disconnecting, and a pause no longer uses up the time allowed for its next reply.
- After five minutes without a reader, the video cache is still released. The app keeps up to 2 MiB of torrent details in RAM so the TV can request the next part without looking up the magnet link again. Stop and Remove clear those details even after the cache is gone.
- A torrent with a zero piece size or lengths too large to count now gives an error instead of risking a server shutdown.

## 0.2.12 (2026-11-27)

- Playback no longer gets slow or stops after a pause. A paused player asks the peers for nothing, and many of them (qBittorrent after one minute) close such a connection. The app took that for a failure and waited longer each time before it tried the peer again, up to an hour, so after a few minutes of pause few or no peers were left until the torrent was loaded again. Now those peers come back as soon as playback goes on, the fastest first. The same loss happened slowly during a long film, to peers that weren't needed for a while.

## 0.2.11 (2026-11-15)

- Lampa installed on a Samsung TV can open torrents now. The server refused its requests, although Lampa's settings showed the server as found. Seen on a TV with Tizen 5.5.
- Seeking works on Samsung TVs. After a seek the picture went back to where it was, because the TV's player took the server for one that can't seek.

## 0.2.10 (2026-11-11)

- Keenetic build: it now starts on a router that has no root certificates installed. There it checks HTTPS torrent links and trackers against a list built into it (Mozilla's); before, it didn't start on such a router. A router that has certificates keeps using its own.
- Keenetic build: it also starts on a router without IPv6, which on a Keenetic is a component that may not be installed. It then uses IPv4 only.
- Keenetic build: the download now includes a script that starts the server when the router boots, and stops, restarts and reports on it.
- Keenetic build: it has now run on a real router, a Keenetic Ultra (KN-1811), and played a 4K film there. The guide (`docs/router.md`) was rewritten after that install. It now covers adding Entware to the router, installing and trying the server, checking that it works, switching it off, updating, uninstalling, and what to do when something fails, and says which of its steps haven't been tried on a router yet.
- Connections that sit idle, or never send a request, are closed after 30 seconds, and each address serves at most 64 at once. A TV that was switched off, or a device that misbehaves, can no longer leave connections open for good. Players and TV apps aren't affected: a paused film waits as long as before.

## 0.2.9 (2026-11-09)

- Magnet links load faster, and some that timed out now load: the app asks 16 peers for a torrent's details at once instead of 4. Most peers in a swarm never answer, and waiting for them four at a time could use up all the time allowed.
- When a magnet link doesn't load, the window also says what the torrent's tracker answered. If the tracker no longer has the torrent ("Torrent not registered"), it was removed there or replaced with a newer one, and the window says to look for it again. It no longer points at a VPN when peers simply don't answer.
- Some trackers could give the app fewer peers for a magnet link: until the torrent's details arrived, the app told them it had nothing left to download, which looks like a seeder, and many trackers don't send seeders to seeders. It now reports an unfinished download from the start.

## 0.2.8 (2026-11-09)

- While a magnet link loads, the window counts the peers found and those that didn't answer. If it doesn't load, the window says why: no peers were found, or none answered. That includes torrents opened in Lampa, which shows only its own timeout. The app now gives up after 85 seconds instead of 90, before Lampa does.

## 0.2.7 (2026-11-09)

- Fixed seeks that took a long time or never started after a pause, or once the cache had filled. The app disconnected peers that had nothing to send yet, and a seek then waited, sometimes minutes, for them to be tried again.

## 0.2.6 (2026-11-09)

- Fixed Lampa's HASH error the first time you opened a torrent. Opening another torrent on the TV now replaces the one that's loaded, and Lampa no longer gives up after 30 seconds on a magnet link that's slow to load.

## 0.2.5 (2026-11-09)

- Steadier playback from public torrents: peers that have the whole torrent no longer disconnect between a player's requests, and trackers now see the app as downloading, so they send it those peers too.
- Lampa can play a torrent again after the app released it for sitting idle, or after Lampa dropped it.
- Closed ways for web pages, and for other devices on the same network, to reach the app's controls.
- The streaming server now quits with the app, even after a crash or Force Quit.
- Right-clicking the window no longer offers Back and Reload, which could leave it blank or bring back an old home network setting.
- **Settings → Third-party notices** lists every library built into the app, with its license and copyright notices, instead of only the torrent engine's license.

## 0.2.4 (2026-11-09)

- **Settings → Cache:** choose 96, 192 or 256 MiB. More cache keeps more of the video around where you're watching, for smoother playback on slow torrents and quicker seeks back. A change applies to the next torrent you add.
- Torrents made of many small pieces stream smoothly instead of slowing down and keeping a processor core busy.
- Downloads from all connected peers at once. Before, at most four peers sent data at a time, which could hold back torrents with many slow peers.
- **Memory** in the sidebar shows the same figure as Activity Monitor.
- Fixed playback that could stop and send Lampa back to the file list when a peer stopped sending its part of the video. Another peer now takes that part over within seconds, and a torrent that's just slow gets five minutes instead of 45 seconds before the stream gives up.
- The window no longer leaves a web cache on disk, and the one earlier versions left is deleted.

## 0.2.3 (2026-11-09)

- A new look: the sidebar shows the status, download speed, cache, memory and the home network switch, and the main area shows the torrent's files. The window resizes cleanly and remembers its size and position.
- Drop a .torrent file anywhere on the window, paste a magnet link anywhere outside a text field, or use **File → Open Torrent File** (⌘O).
- **TV access** is now **Home network → Allow other devices**, and it uses port 8090 by default, the port TorrServer apps expect. A port you chose before stays.
- **Settings → Appearance:** follow the system, or always light or dark.
- An app icon, and the standard Mac menus: About, Hide (⌘H), Close Window (⌘W) and Minimize (⌘M).
- Fixed a stall of 10 seconds or more that could follow a seek or opening another file: the app no longer drops its peers between requests.
- Web pages open in your browser can no longer control TorrStream Lite or see what's playing, unless **Allow other devices** is on: then the TV address still works without a password for everything on your home network.

## 0.2.2 (2026-11-08)

- Click **Download** to see every connected peer, its client and its current speed. Peer details are only collected while the panel is open.
- **Settings** (⌘,) now holds the TV port, cache details and information about the app, so the main window is more compact.
- Settings shows the app's MIT license and the license of the bundled torrent engine.

## 0.2.1 (2026-11-08)

- First release. Add a torrent from a magnet link, a torrent URL or a .torrent file, and stream its files with the video kept in RAM only (a 96 MiB cache, nothing written to disk).
- Open a file in VLC or IINA, or copy its stream URL into another player. Seeking works, and only the parts you watch are downloaded.
- **TV access:** Lampa on a TV in the same home network can use your Mac as its TorrServer, including on Samsung (Tizen) TVs.
- An experimental build for Keenetic routers (static ARM64 Linux binary), not yet tested on a router.
