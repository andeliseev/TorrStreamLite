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
import socket
import struct
import subprocess
import tempfile
import time
from types import SimpleNamespace
import urllib.error
import urllib.parse
import urllib.request

from e2e import PIECE, Swarm, bdecode, bencode, payload, recv_exact

p = argparse.ArgumentParser()
p.add_argument('--binary', default='target/release/torrstream-lite')
p.add_argument('--peers', type=int, default=3)
p.add_argument('--peer-mbps', type=float, default=8, help='speed limit of each peer')
p.add_argument('--idle-kick', type=float, default=3, help='seconds a peer lets an idle connection live')
p.add_argument('--pause', type=float, default=30, help='seconds the player stays paused')
p.add_argument('--router-pause', type=int, help='only run the 96 MiB cache test, pausing for this many seconds (at least 15)')
p.add_argument('--large-pieces', type=int, nargs='?', const=8, choices=(2, 4, 8),
               help='test shared pieces of 2, 4 or 8 MiB (default 8) with a 96 MiB cache')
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

def discovery(request):
    with request('/api/peers') as r:
        return json.load(r)['discovery']

if args.large_pieces and args.router_pause is None:
    # 96 Mbps aggregate. A 1 Mbps peer would take 17, 34 or 67 s to complete a piece
    # on its own. Read well past the end of the 96 MiB cache at 80 Mbps.
    rates = [1, 2, 3, 4, 5, 8, 11, 14, 20, 28]
    piece = args.large_pieces << 20
    length = 312 << 20
    swarm = Swarm(472, peers=len(rates), piece_size=piece)
    for peer, rate in zip(swarm.serving, rates):
        peer.mbps = rate
    with server(swarm, 'mixed', idle_seconds=300, cache_mib=96) as request:
        wait_for(lambda: status(request)['torrent']['active_peers'] == len(rates), 6, 'Missing peer')
        time.sleep(.15)
        block = 256 << 10
        waits = []
        cpu_before = status(request)['cpu_seconds']
        with play(request, swarm) as response:
            begin = time.monotonic()
            for pos in range(0, length, block):
                before = time.monotonic()
                data = response.read(block)
                now = time.monotonic()
                assert data == payload(swarm.prefix+pos, block), f'Mismatch at {pos}'
                if pos == 0:
                    start = due = now
                else:
                    waits.append(now-before)
                due = (now if now-due > .03 else due) + block / 10_000_000
                time.sleep(max(0, due-time.monotonic()))
            elapsed = time.monotonic()-start
            snapshot = status(request)
            cache = snapshot['cache']
            counts = discovery(request)['counts']
            result = dict(startup=start-begin, mbps=length*8/elapsed/1e6, longest_wait=max(waits),
                          stalls=sum(w > .5 for w in waits), cache=cache, counts=counts,
                          peak_resident_bytes=snapshot['peak_resident_bytes'])
            if cpu_before is not None and snapshot['cpu_seconds'] is not None:
                result['cpu_seconds'] = round(snapshot['cpu_seconds'] - cpu_before, 3)
            report.write_text(json.dumps(result, indent=2)+'\n')
            assert cache['piece_bytes'] == piece and cache['slots'] == 96 // args.large_pieces
            assert cache['peak_reserved_bytes'] <= 96 << 20 and cache['evictions']
            assert cache['reservations_denied'] == 0, cache
            assert counts['shared_verified_pieces'] >= length // piece and not counts['shared_hash_retries']
            assert result['mbps'] > 77 and result['stalls'] == 0 and result['startup'] < 3, result
            mark(f"312 MiB at {result['mbps']:.2f} Mbps, longest wait {max(waits):.3f} s, "
                 f"first 256 KiB in {start-begin:.2f} s")
        # A distant seek abandons old reservations. The file's final piece
        # contains just 123 bytes, with a shorter final block.
        offset = swarm.movie_size - 2*piece
        with play(request, swarm, offset) as seek:
            read(swarm, seek, offset, 2*piece)
            assert seek.read(1) == b''
        mark('seek beyond read-ahead and short final block verified')

    swarm = Swarm(48, peers=3, stalling_peer=True, peer_mbps=35, piece_size=piece)
    with server(swarm, 'silent-blocks', cache_mib=96) as request:
        wait_for(lambda: status(request)['torrent']['active_peers'] == 4, 6, 'Missing peer')
        with play(request, swarm) as response:
            longest = read(swarm, response, 0, 3*piece)
            counts = discovery(request)['counts']
            assert swarm.stalled_requests and counts['reassigned_blocks'] and longest < 4, (longest, counts)
            assert not counts['shared_hash_retries']
        mark('late blocks reassigned while a silent connection stayed open')

    swarm = Swarm(48, corrupt=True, peers=3, peer_mbps=40, piece_size=piece)
    with server(swarm, 'shared-corrupt', cache_mib=96) as request:
        wait_for(lambda: status(request)['torrent']['active_peers'] == 3, 6, 'Missing peer')
        with play(request, swarm) as response:
            read(swarm, response, 0, 2*piece)
            assert swarm.corrupted and discovery(request)['counts']['shared_hash_retries'] == 1
        mark('corrupt shared piece retried and checked before delivery')

    swarm = Swarm(48, peers=3, peer_mbps=30, piece_size=piece)
    source = swarm.data_at
    blocks = []
    def disconnect_once(pos, length):
        with swarm.lock:
            if len(blocks) == 100:
                blocks.append(None)
                raise EOFError()
            blocks.append(pos)
        return source(pos, length)
    swarm.data_at = disconnect_once
    with server(swarm, 'departing', cache_mib=96) as request:
        wait_for(lambda: status(request)['torrent']['active_peers'] == 3, 6, 'Missing peer')
        with play(request, swarm) as response:
            read(swarm, response, 0, piece)
            with swarm.lock:
                assert None in blocks and len(set(blocks)) == len(blocks), 'Repeated previously delivered blocks'
        mark('peer disconnect preserved completed blocks')
    result['passed'] = passed
    report.write_text(json.dumps(result, indent=2)+'\n')
    raise SystemExit

# Reproduce a held TV response with the router's 48, 24 or 12 cache slots. All
# twelve peers depart during the pause and reject the first reconnect.
if args.router_pause is not None:
    if args.router_pause < 15:
        p.error('--router-pause requires at least 15 seconds')
    piece_mib = args.large_pieces or 4
    swarm = Swarm(256, peers=12, peer_mbps=40, piece_size=piece_mib << 20,
                  idle_kick=min(60, args.router_pause // 3), choke_before_kick=True)
    with server(swarm, 'router', idle_seconds=300, cache_mib=96) as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, 4 << 20)
            time.sleep(args.router_pause)
            snapshot = status(request)
            cache = snapshot['cache']
            assert cache['piece_bytes'] == piece_mib << 20 and cache['slots'] == 96 // piece_mib
            t = snapshot['torrent']
            assert t['active_readers'] == 1 and t['standby_peers'] == 12, t
            assert t['playback']['state'] == 'waiting_for_player' and t['playback']['ready_bytes'] > 80 << 20, t
            assert discovery(request)['counts']['shared_verified_pieces'] > 0
            assert swarm.connections == swarm.kicked == 12
            swarm.reject_handshakes = 12
            longest = read(swarm, held, 4 << 20, 180 << 20)
            assert longest < 10 and swarm.reject_handshakes == 0
            history = events(request)
            assert 'Waiting for the player to read' in history and 'Player is reading again' in history
            cache = status(request)['cache']
            assert cache['evictions'] > 0 and cache['peak_reserved_bytes'] <= 96 << 20, cache
            assert cache['reservations_denied'] == 0, cache
            mark(f'180 MiB verified after {args.router_pause} s with 12 refused reconnects, longest wait {longest:.2f} s')
    report.write_text(json.dumps({'passed': passed, 'pause_seconds': args.router_pause, 'piece_mib': piece_mib,
                                  'longest_wait_seconds': longest}, indent=2) + '\n')
    raise SystemExit

# Exercise both sides of the sharing threshold in the regular release checks.
# Limit peer speed so several peers can contribute before a piece finishes.
for piece_mib in (1, 2, 4):
    swarm = Swarm(32, peers=3, peer_mbps=24, piece_size=piece_mib << 20)
    with server(swarm, f'sharing-{piece_mib}', cache_mib=96) as request:
        wait_for(lambda: status(request)['torrent']['active_peers'] == 3, 6, 'Missing peer')
        with play(request, swarm) as response:
            read(swarm, response, 0, 8 << 20)
            counts = discovery(request)['counts']
            assert (counts['shared_verified_pieces'] > 0) == (piece_mib >= 2), counts
            assert not counts['shared_hash_retries']
mark('peers share 2 and 4 MiB pieces and still download 1 MiB pieces individually')

# The tracker knows only the first peer. Its PEX message adds the second
# and reports losing the third. The third must never enter the candidate pool.
swarm = Swarm(16, peers=3)
first, second, dropped = swarm.serving
swarm.announced_peers = [first]
def compact(peer):
    return socket.inet_aton('127.0.0.1') + struct.pack('!H', peer.server_address[1])
swarm.pex[first.server_address[1]] = {b'added': compact(second), b'dropped': compact(dropped)}
swarm.tracker_replies = {
    '/gone': 'Torrent not registered',
    '/auth': 'Invalid passkey SECRET123',
    '/limit': 'Rate limit exceeded',
    '/other': 'SECRET123 https://example.invalid/SECRET123',
    '/blocked': 403,
}
meta = bdecode(swarm.torrent)[0]
meta[b'announce-list'] = [[swarm.tracker_url]] + [
    [swarm.tracker_url.replace('/announce', path) + '?token=SECRET123'] for path in swarm.tracker_replies]
swarm.torrent = bencode(meta)
with server(swarm, 'tracker-reasons') as request:
    with play(request, swarm) as held:
        read(swarm, held, 0, PIECE)
        # The HTTP 403 can arrive after all four BitTorrent refusals.
        wait_for(lambda: swarm.connections >= 2 and discovery(request)['trackers']['transports'] == {'http': 6},
                 6, 'Did not receive all tracker and PEX replies')
        summary = discovery(request)
        trackers = summary['trackers']
        assert trackers['answered'] == 1 and trackers['http_errors'] == {'403': 1}, trackers
        assert trackers['refused'] == 4, trackers
        assert trackers['refusal_reasons'] == {
            'torrent_not_registered': 1, 'passkey_or_token': 1, 'rate_limited': 1, 'other': 1}, trackers
        assert all(text not in json.dumps(summary) for text in
                   ('SECRET123', 'example.invalid', '127.0.0.1', swarm.info_hash.hex()))
        counts = summary['counts']
        assert counts['pex_messages'] == counts['pex_added'] == counts['pex_admitted'] == 1, counts
        assert counts['pex_dropped_ignored'] == 1 and summary['pool']['known'] == 2, summary
        assert dropped.server_address[1] not in swarm.serving_ports, swarm.serving_ports
    mark('safe tracker refusal categories, HTTP status and PEX additions without dropped peers')

# Announce a closed port, a peer serving the wrong torrent and one that
# completes the handshake but never tells us which pieces it has.
def incomplete_peer(listener, wrong_hash):
    with listener.accept()[0] as peer:
        peer.settimeout(8)
        handshake = recv_exact(peer, 68)
        info_hash = bytes(20) if wrong_hash else handshake[28:48]
        peer.sendall(handshake[:20] + bytes(8) + info_hash + b'-PY0003-123456789012')
        try:
            while peer.recv(1024):
                pass
        except ConnectionResetError:
            pass

swarm = Swarm(16)
with contextlib.ExitStack() as stack:
    pool = stack.enter_context(concurrent.futures.ThreadPoolExecutor(2))
    failures = []
    for mode in ('wrong_hash', 'no_bitfield', 'refused'):
        sock = stack.enter_context(socket.socket())
        sock.bind(('127.0.0.1', 0))
        if mode != 'refused':
            sock.listen(1)
            sock.settimeout(10)
            failures.append(pool.submit(incomplete_peer, sock, mode == 'wrong_hash'))
        swarm.announced_peers.append(SimpleNamespace(server_address=sock.getsockname()))
        if mode == 'refused':
            sock.close()  # a bound socket without listen() times out on macOS
    with server(swarm, 'setup-errors') as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, PIECE)
            wait_for(lambda: sum(discovery(request)['counts']['setup_failures'].values()) >= 3,
                     8, 'Peer setup failures were not counted')
            observed = discovery(request)
            assert observed['counts']['setup_failures'] == {
                'tcp_refused': 1, 'wrong_torrent': 1, 'availability_timeout': 1}, observed
            assert observed['pool']['delivered_verified'] == 1, observed
            assert observed['utp_fallback'] and observed['pool']['connected_tcp'] == 1
            assert observed['counts']['tcp_and_utp_failed'] == 1, observed
            assert not observed['counts']['fast_retries']
            assert observed['pool']['backoff'] == 3, observed
            group = observed['counts']['network']['ipv4_other']
            assert group == {'attempts': 4, 'first_attempts': 4, 'connected': 3,
                             'handshakes': 2, 'connect_failures': {'tcp_refused': 1}}, group
            for job in failures:
                job.result(timeout=2)
    mark('a refused socket, a wrong torrent and a missing bitfield have separate counters')

# A late peer gets its own chance to unchoke us. The reader has already
# waited longer than the 15 s peer timeout when the tracker first names it.
swarm = Swarm(32, unchoke_delay=4)
swarm.announced_peers = []
with server(swarm, 'late-peer', cache_mib=96) as request:
    path = '/stream/movie.mkv?link=' + swarm.info_hash.hex() + '&index=2&preload'
    with request(path) as r:
        assert json.load(r)['preload_size'] == 8 << 20
    time.sleep(16)
    assert swarm.connections == 0 and status(request)['torrent']['stat'] == 2
    observation = discovery(request)
    assert observation['needs_more_peers'] and observation['dht'] == 'disabled', observation
    assert not observation['counts']['searches']
    swarm.announced_peers = swarm.serving
    wait_for(lambda: status(request)['torrent']['stat'] == 3, 12,
             'The first available peer did not finish preloading')
    assert swarm.connections == 1 and status(request)['torrent']['recovery']['rotations'] == 0
    with play(request, swarm) as held:
        read(swarm, held, 0, 8 << 20)
    mark('a late peer gets time to unchoke and fill the 8 MiB startup buffer')

# The TV reopens the same range just after a scheduler tick. A partial
# piece should survive the gap and must still verify before any bytes arrive.
swarm = Swarm(48, peer_mbps=6, piece_size=4 << 20)
offset = 19913927
blocks = []
source = swarm.data_at
def watch_blocks(pos, length):
    blocks.append(pos)
    return source(pos, length)
swarm.data_at = watch_blocks
with server(swarm, 'range-retry', cache_mib=96) as request:
    with play(request, swarm, offset):
        wait_for(lambda: swarm.bytes_served >= 1 << 20, 6, 'The first piece did not start')
    wait_for(lambda: status(request)['torrent']['active_readers'] == 0, 2, 'Reader leaked')
    time.sleep(.25)
    with play(request, swarm, offset) as resumed:
        read(swarm, resumed, offset, 16384)
        assert len(blocks) == len(set(blocks)), 'Reopening the range re-requested blocks'
        assert not discovery(request)['counts']['cancelled_piece_requests']
        wait_for(lambda: swarm.bytes_served > 5 << 20, 3, 'Next piece never started')
    wait_for(lambda: status(request)['cache']['reserved_bytes'] <= 4 << 20,
             3, 'Abandoned partial pieces stayed reserved')
    assert discovery(request)['counts']['cancelled_piece_requests']['no_readers'] >= 1
    mark('a same-range retry keeps partial blocks and releases abandoned requests')

# After a long pause the peer may reject more than one reconnect.
# A normal 10–20 s backoff already exceeds the TV's read timeout.
retry_waits = {}
for failure in ('refused', 'silent', 'twice'):
    router = failure == 'twice'
    refusals = 2 if router else 1
    swarm = Swarm(256 if router else 48, idle_kick=2, choke_before_kick=True,
                  piece_size=8 * PIECE if router else PIECE)
    with server(swarm, failure + '-reconnect', cache_mib=96 if router else CACHE_MIB) as request:
        with play(request, swarm) as held:
            read(swarm, held, 0, PIECE)
            wait_for(lambda: status(request)['torrent']['standby_peers'] == 1, 8,
                     'The verified peer never went on standby')
            if failure == 'silent':
                swarm.stall_handshakes = 1
            else:
                swarm.reject_handshakes = refusals
            wait_retry = read(swarm, held, PIECE, (160 if router else 16) * PIECE)
            assert swarm.connections == 2 + refusals and wait_retry < 8, (swarm.connections, wait_retry)
            observation = discovery(request)
            counts = observation['counts']
            assert counts['fast_retries'] == refusals and counts['second_fast_retries'] == refusals - 1
            assert counts['attempts'] >= 3 and counts['handshakes'] >= 2, counts
            assert counts['network']['ipv4_other']['first_attempts'] == 1, counts
            errors = counts['setup_failures']
            if failure == 'silent':
                assert errors.get('handshake_timeout') == 1, errors
            else:
                assert errors.get('handshake_closed', 0) + errors.get('handshake_io', 0) == refusals, errors
            assert observation['trackers']['answered'] and '127.0.0.1' not in json.dumps(observation)
            assert swarm.info_hash.hex() not in json.dumps(observation)
            cache = status(request)['cache']
            assert cache['evictions'] > 0
            if router:
                assert cache['slots'] == 12 and cache['peak_reserved_bytes'] <= 96 << 20
                assert cache['reservations_denied'] == 0
            retry_waits[failure] = round(wait_retry, 3)
        mark(f'the same range survives reconnect after a pause ({failure}, {wait_retry:.2f} s)')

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
            key = 'stalled_choked' if choked else 'stalled_transfer'
            assert discovery(request)['counts']['established_ends'].get(key) == 1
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
