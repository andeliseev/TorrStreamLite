#!/usr/bin/env python3
"""A paused player with peers that close idle connections, then playing on and a seek.

qBittorrent's engine closes a connection it has unchoked that asks for nothing for 60 s
(libtorrent's timed_out_no_request), and a paused player asks for nothing. The local peers
here do the same after a few seconds. No public swarm is contacted.
"""
import argparse
import concurrent.futures
import contextlib
import json
from pathlib import Path
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

from e2e import PIECE, Swarm, payload

p = argparse.ArgumentParser()
p.add_argument('--binary', default='target/release/torrstream-lite')
p.add_argument('--peers', type=int, default=3)
p.add_argument('--peer-mbps', type=float, default=8, help='speed limit of each peer')
p.add_argument('--idle-kick', type=float, default=3, help='seconds a peer lets an idle connection live')
p.add_argument('--pause', type=float, default=30, help='seconds the player stays paused')
p.add_argument('--router-pause', type=int, help='only run the 96 MiB cache test, pausing for this many seconds (at least 15)')
p.add_argument('--idle-seconds', type=int, default=10, help='idle timeout for the held player (router default 300)')
p.add_argument('--report', default='test-results/pause.json')
args = p.parse_args()
binary = str(Path(args.binary).resolve())
report = Path(args.report).resolve(); report.parent.mkdir(parents=True, exist_ok=True)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
passed = []
CACHE_MIB = 6

def mark(message):
    passed.append(message)
    print('PASS', message, flush=True)

def wait_for(check, seconds, failure):
    deadline = time.monotonic() + seconds
    while not check():
        assert time.monotonic() < deadline, failure
        time.sleep(.1)

@contextlib.contextmanager
def server(swarm, name, idle_seconds=10, magnet=False, peer_limit=20, cache_mib=CACHE_MIB):
    """Runs the server with the swarm's torrent loaded; yields `request(path, headers=None)`."""
    with tempfile.TemporaryDirectory(prefix='torrstream-pause-') as tmp:
        log = report.with_suffix(f'.{name}.log')
        with log.open('w') as output:
            process = subprocess.Popen([binary, '--listen', '127.0.0.1:0', '--cache-mib', str(cache_mib), '--no-dht', '--idle-seconds', str(idle_seconds), '--peers', str(peer_limit)],
                                       cwd=tmp, stdout=output, stderr=output)
        try:
            for _ in range(200):
                base = next((l.split('=', 1)[1] for l in log.read_text().splitlines()
                             if l.startswith('TORRSTREAM_LISTEN=')), None)
                if base: break
                if process.poll() is not None: raise RuntimeError(log.read_text())
                time.sleep(.05)
            else: raise RuntimeError('Server startup timeout')
            def request(path, data=None, headers=None, timeout=90, method=None):
                return opener.open(urllib.request.Request(base + path, data=data, headers=headers or {}, method=method), timeout=timeout)
            if magnet:
                link = 'magnet:?xt=urn:btih:' + swarm.info_hash.hex() + '&tr=' + urllib.parse.quote(swarm.tracker_url, safe='')
                with request('/torrents', json.dumps({'action': 'add', 'link': link}).encode()) as r:
                    assert json.load(r)['hash'] == swarm.info_hash.hex()
                wait_for(lambda: status(request)['torrent'], 8, 'The local magnet never loaded')
            else:
                with request('/api/torrents/file', swarm.torrent, {'Content-Type': 'application/x-bittorrent'}) as r:
                    json.load(r)
            yield request
        finally:
            process.terminate()
            try: process.wait(timeout=8)
            except subprocess.TimeoutExpired: process.kill(); process.wait()
            swarm.close()

def status(request):
    with request('/api/status') as r:
        return json.load(r)

def play(request, swarm, offset=0):
    path = '/stream/movie.mkv?link=' + swarm.info_hash.hex() + '&index=2&play'
    response = request(path, headers={'User-Agent': 'samsung-agent/1.1', 'Range': f'bytes={offset}-'}, timeout=10)
    assert response.status == 206
    assert response.headers['Content-Range'] == f'bytes {offset}-{swarm.movie_size - 1}/{swarm.movie_size}'
    return response

def read(swarm, response, offset, length):
    """Reads on from `offset`; returns the longest wait for a chunk."""
    longest = 0.0; total = 0
    while total < length:
        asked = time.monotonic()
        chunk = response.read(min(64 * 1024, length - total))
        longest = max(longest, time.monotonic() - asked)
        assert chunk, f'Truncated at {offset + total}'
        assert chunk == payload(swarm.prefix + offset + total, len(chunk)), f'Data mismatch at {offset + total}'
        total += len(chunk)
    return longest

def events(request):
    with request('/api/peers') as r:
        return [event['message'] for event in json.load(r)['events']]

# Reproduce a held TV response with the router's 24 cache slots. All
# twelve peers depart during the pause and reject the first reconnect.
if args.router_pause is not None:
    if args.router_pause < 15:
        p.error('--router-pause requires at least 15 seconds')
    swarm = Swarm(256, peers=12, peer_mbps=40, piece_size=4 << 20,
                  idle_kick=min(60, args.router_pause // 3), choke_before_kick=True)
    with server(swarm, 'router', idle_seconds=300, cache_mib=96) as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, 4 << 20)
            time.sleep(args.router_pause)
            t = status(request)['torrent']
            assert t['active_readers'] == 1 and t['standby_peers'] == 12, t
            assert t['playback']['state'] == 'waiting_for_player' and t['playback']['ready_bytes'] > 80 << 20, t
            assert swarm.connections == swarm.kicked == 12
            swarm.reject_handshakes = 12
            longest = read(swarm, held, 4 << 20, 180 << 20)
            assert longest < 10 and swarm.reject_handshakes == 0
            history = events(request)
            assert 'Waiting for the player to read' in history and 'Player is reading again' in history
            assert status(request)['cache']['evictions'] > 0
            mark(f'180 MiB verified after {args.router_pause} s with 12 refused reconnects, longest wait {longest:.2f} s')
    report.write_text(json.dumps({'passed': passed, 'pause_seconds': args.router_pause,
                                  'longest_wait_seconds': longest}, indent=2) + '\n')
    raise SystemExit

# After a long pause the peer may no longer accept the first connection.
# A normal 10–20 s backoff already exceeds the TV's read timeout.
retry_waits = {}
for failure in ('refused', 'silent'):
    swarm = Swarm(48, idle_kick=2, choke_before_kick=True)
    with server(swarm, failure + '-reconnect') as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, PIECE)
            wait_for(lambda: status(request)['torrent']['standby_peers'] == 1, 8,
                     'The verified peer never went on standby')
            if failure == 'refused':
                swarm.reject_handshakes = 1
            else:
                swarm.stall_handshakes = 1
            wait_retry = read(swarm, held, PIECE, 16 * PIECE)
            assert swarm.connections == 3 and wait_retry < 8, (swarm.connections, wait_retry)
            assert status(request)['cache']['evictions'] > 0
            retry_waits[failure] = round(wait_retry, 3)
        mark(f'the same range survives a {failure} reconnect after a pause ({wait_retry:.2f} s)')

# The first server delivers verified pieces and goes away on pause.
# One silent peer or twenty choked peers occupy all the slots with
# keepalives. An untried server waits ahead of the first in the queue.
for limit in (1, 20):
    choked = limit == 20
    swarm = Swarm(48, peers=2, idle_kick=2, stalling_peer=not choked, choked_peers=limit if choked else 0)
    swarm.announced_peers = [swarm.serving[0], *(swarm.choked or [swarm.staller]), swarm.serving[1]]
    with server(swarm, 'choked-slots' if choked else 'silent-slot', peer_limit=limit) as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, PIECE)
            wait_for(lambda: swarm.kicked and status(request)['torrent']['active_peers'] == limit, 8,
                     'The keepalive peers never occupied all slots')
            time.sleep(3)
            t = status(request)['torrent']
            assert t['recovery']['rotations'] == 0 and t['standby_peers'] == 1, t
            assert t['playback']['state'] == 'waiting_for_player', t
            assert 0 < t['playback']['ready_bytes'] < CACHE_MIB * PIECE
            assert t['playback']['estimated_seconds'] is None
            longest = read(swarm, held, PIECE, 16 * PIECE)
            assert longest < 9 and bool(swarm.stalled_requests) != choked, longest
            assert swarm.serving_ports == [swarm.serving[0].server_address[1]] * 2, swarm.serving_ports
            recovery = status(request)['torrent']['recovery']
            assert recovery['promotions'] == 1 and recovery['rotations'] == 1, recovery
            assert recovery['lookups'] == 0
            wait_for(lambda: 'Released an unresponsive peer' in events(request), 3, 'Missing recovery event')
            assert 'Video data arrived' in events(request)
        mark(f'full pool ({limit} {"choked peers" if choked else "silent peer"}) recovered in {longest:.2f} s, verified peer first')

swarm = Swarm(64, peers=args.peers, peer_mbps=args.peer_mbps, idle_kick=args.idle_kick)
with server(swarm, 'paused', args.idle_seconds) as request:
    def live():
        with request('/api/status') as r: return json.load(r)['torrent']['active_peers']

    # A player that reads a little and pauses: the read-ahead fills the cache, then
    # nothing is asked of the peers, and each closes its connection.
    held = play(request, swarm)
    read(swarm, held, 0, PIECE)
    started = time.monotonic()
    wait_for(lambda: swarm.kicked >= args.peers, args.idle_kick + 20, 'The peers kept their idle connections')
    connected = swarm.connections
    time.sleep(max(0, args.pause - (time.monotonic() - started)))
    reconnects = swarm.connections - connected
    # Coming back to a peer with nothing to send only gets the connection closed again.
    assert reconnects == 0, f'{reconnects} reconnections while paused for {time.monotonic() - started:.0f} s'
    assert status(request)['torrent']['active_readers'] == 1
    mark('peers that closed an idle connection are left alone while the player is paused')

    # Play on, faster than one peer sends and past what the cache holds.
    resumed = time.monotonic()
    wait_playing = read(swarm, held, PIECE, 16 * PIECE)
    took_playing = time.monotonic() - resumed
    assert wait_playing < 5, f'Playing on after the pause waited {wait_playing:.1f} s for data'
    one_peer = (16 - CACHE_MIB) * 1048576 / (args.peer_mbps * 1e6 / 8)
    assert took_playing < .75 * one_peer, f'16 MiB took {took_playing:.1f} s; one peer alone needs {one_peer:.1f} s'
    assert live() == args.peers, f'Only {live()} of {args.peers} peers came back'
    if args.pause >= 20:
        history = events(request)
        assert 'Waiting for the player to read' in history and 'Player is reading again' in history
    mark('playing on after a pause brings back as many peers as it takes')
    held.close()

    # A second pause, then a seek to a place that isn't cached.
    held = request('/api/stream/2', headers={'Range': f'bytes={20 * PIECE}-'})
    read(swarm, held, 20 * PIECE, PIECE)
    kicked = swarm.kicked
    wait_for(lambda: swarm.kicked >= kicked + args.peers, args.idle_kick + 20, 'The peers kept their idle connections')
    held.close()
    offset = swarm.movie_size // 2 + 77
    asked = time.monotonic()
    with request('/api/stream/2', headers={'Range': f'bytes={offset}-{offset + PIECE + 4}'}) as r:
        read(swarm, r, offset, PIECE + 5)
    took_seek = time.monotonic() - asked
    assert took_seek < 5, f'A seek after the pause took {took_seek:.1f} s'
    wait_for(lambda: live() == args.peers, 3, f'Only some of the {args.peers} peers came back for the seek')
    mark('a seek after a pause starts at once, with every peer')
    closed = swarm.kicked

# The end of a film, with a peer that takes the first piece and then sends nothing. The
# other two finish theirs within a second, have nothing more to do, and close their
# connections before the silent peer's piece counts as stuck. Nothing new is wanted after
# the last piece, so that stuck piece is all that's left to bring one of them back. (On a
# machine slow enough for the two to be still connected then, one of them takes the piece
# over, and `came_back` in the report is 0.)
swarm = Swarm(64, peers=2, peer_mbps=args.peer_mbps, idle_kick=1, stalling_peer=True)
with server(swarm, 'stalled') as request:
    # Without a reader the two close their connections; the silent one stays.
    wait_for(lambda: swarm.kicked >= 2, 21, 'The peers kept their idle connections')
    tail = 2 * PIECE
    asked = time.monotonic()
    with request('/api/stream/2', headers={'Range': f'bytes={swarm.movie_size - tail}-'}) as r:
        read(swarm, r, swarm.movie_size - tail, tail)
    took_tail = time.monotonic() - asked
    # Two connections before the stream and two for it; any more came back for the piece.
    came_back = swarm.connections - 4
    assert swarm.stalled_requests, 'The silent peer was never asked for a piece'
    assert took_tail < 25, f'The last {tail // PIECE} MiB took {took_tail:.1f} s'
    mark('a piece stuck with a silent peer brings back a peer that was set aside')

# A peer may reclaim its upload slot (Choke) just before closing an idle
# connection. The only peer here has already sent several verified pieces.
swarm = Swarm(48, idle_kick=2, choke_before_kick=True)
with server(swarm, 'choke') as request:
    with play(request, swarm) as held:
        read(swarm, held, 0, PIECE)
        wait_for(lambda: swarm.kicked and not status(request)['torrent']['active_peers'], 8,
                 'The peer never closed its idle connection')
        before = swarm.bytes_served
        wait_choke = read(swarm, held, PIECE, 16 * PIECE)
        assert swarm.bytes_served > before and swarm.connections == 2
        assert wait_choke < 5, wait_choke
    mark('a peer that chokes before closing an idle connection returns without backoff')

# Resume near the end of the peer's 15 s read timer. Delay just the first
# reply until that timer has expired.
swarm = Swarm(48)
with server(swarm, 'boundary') as request:
    with play(request, swarm) as held:
        read(swarm, held, 0, PIECE)
        time.sleep(13)
        original = swarm.data_at
        def delayed_first_block(offset, length):
            swarm.data_at = original
            # Longer than the five-second takeover threshold. There is
            # nobody to take over, so the sole peer must get its full time.
            time.sleep(6)
            return original(offset, length)
        swarm.data_at = delayed_first_block
        wait_boundary = read(swarm, held, PIECE, 16 * PIECE)
        assert swarm.data_at == original and swarm.connections == 1
        assert wait_boundary < 9, wait_boundary
    mark('a peer gets its full read timeout for the first request after a pause')

# A TV can close its HTTP request and play its own buffer. A new range
# after the idle release must not need a second metadata exchange.
swarm = Swarm(48)
with server(swarm, 'idle', magnet=True) as request:
    with play(request, swarm) as held:
        read(swarm, held, 0, PIECE)
    wait_for(lambda: status(request)['torrent'] is None, 20, 'Idle torrent never released')
    assert 'Idle video cache released' in events(request)
    assert status(request)['cache']['allocated_bytes'] == 0
    path = '/stream/movie.mkv?link=' + swarm.info_hash.hex() + '&index=2&play'
    try:
        request(path, headers={'Sec-Fetch-Site': 'cross-site'})
    except urllib.error.HTTPError as error:
        assert error.code == 403, error.code
    else:
        raise AssertionError('Cross-site request restarted an idle torrent')
    assert status(request)['torrent'] is None
    swarm.metadata_delay = 12  # longer than the TV's timeout
    asked = time.monotonic()
    def resume(offset, length):
        with play(request, swarm, offset) as resumed:
            read(swarm, resumed, offset, length)
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        movie = pool.submit(resume, PIECE, 16 * PIECE)
        index = pool.submit(resume, swarm.movie_size - 10003, 10003)
        index.result(timeout=10)
        movie.result(timeout=10)
    took_idle = time.monotonic() - asked
    assert took_idle < 8, took_idle
    mark('concurrent Lampa ranges resume without a second magnet lookup, cross-site requests cannot restart it')

    wait_for(lambda: status(request)['torrent'] is None, 20, 'Second idle release failed')
    with request('/api/torrents', method='DELETE') as response:
        assert json.load(response)['ok']
    assert not events(request)
    # No DHT, no remembered metadata or tracker link. The bare hash cannot resolve.
    try:
        play(request, swarm, PIECE)
    except urllib.error.HTTPError as error:
        assert error.code == 400, error.code
    else:
        raise AssertionError('Stop left information for resuming the idle torrent')
    mark('Stop forgets the link and metadata even after the video cache was released')

out = {'passed': passed, 'peers': args.peers, 'peer_mbps': args.peer_mbps, 'idle_kick_seconds': args.idle_kick,
       'idle_seconds': args.idle_seconds, 'choke_wait_seconds': round(wait_choke, 3),
       'retry_wait_seconds': retry_waits,
       'boundary_wait_seconds': round(wait_boundary, 3), 'idle_resume_seconds': round(took_idle, 3),
       'pause_seconds': args.pause, 'idle_connections_closed': closed, 'reconnections_while_paused': reconnects,
       'longest_wait_playing_on_seconds': round(wait_playing, 3), 'playing_on_16_mib_seconds': round(took_playing, 3),
       'one_peer_would_take_seconds': round(one_peer, 3), 'seek_seconds': round(took_seek, 3),
       'tail_with_a_silent_peer_seconds': round(took_tail, 3), 'came_back_for_the_stuck_piece': came_back}
report.write_text(json.dumps(out, indent=2) + '\n'); print(json.dumps(out, indent=2))
