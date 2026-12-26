#!/usr/bin/env python3
"""Exercise TV listeners over the Mac's LAN address using a local torrent peer."""
import argparse
import http.client
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

from e2e import Swarm, payload

p = argparse.ArgumentParser()
p.add_argument('--binary', default='target/release/torrstream-lite')
p.add_argument('--report', default='test-results/tv-access.json')
args = p.parse_args()
binary = str(Path(args.binary).resolve())
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
passed = []

def mark(message):
    passed.append(message)
    print('PASS', message, flush=True)

def request(base, path, data=None, headers=None, method=None):
    return opener.open(urllib.request.Request(base + path, data=data, headers=headers or {}, method=method), timeout=8)

def api(base, path='/api/network', data=None):
    with request(base, path, json.dumps(data).encode() if data is not None else None,
                 {'Content-Type': 'application/json'}) as response:
        return json.load(response)

def unused_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]

swarm = Swarm(32)
with tempfile.TemporaryDirectory(prefix='torrstream-network-') as tmp:
    log = Path(tmp) / 'server.log'
    with log.open('w') as output:
        process = subprocess.Popen([binary, '--listen', '127.0.0.1:0', '--cache-mib', '6', '--no-dht'],
                                   cwd=tmp, stdout=output, stderr=output)
    try:
        for _ in range(200):
            base = next((l.split('=', 1)[1] for l in log.read_text().splitlines()
                         if l.startswith('TORRSTREAM_LISTEN=')), None)
            if base: break
            if process.poll() is not None: raise RuntimeError(log.read_text())
            time.sleep(.05)
        else: raise RuntimeError('Server startup timeout')
        n = api(base)
        assert not n['enabled'] and not n['addresses'] and n['local_control']
        mark('TV access starts disabled')
        with request(base, '/api/torrents/file', swarm.torrent, {'Content-Type': 'application/x-bittorrent'}) as r:
            torrent = json.load(r)
        n = api(base, data={'enabled': True, 'port': unused_port()})
        assert n['addresses'], ('No usable LAN address; test requires Wi-Fi/Ethernet', n)
        lan = n['addresses'][0]['url']
        assert api(lan)['local_control'] is False
        assert api(base, '/api/status')['torrent']['hash'] == torrent['hash']
        mark('LAN address is reachable without restarting the torrent')
        try: api(lan, data={'enabled': False})
        except urllib.error.HTTPError as e: assert e.code == 403
        else: raise AssertionError('Remote client changed LAN settings')
        mark('TV clients cannot change local network settings')
        # TV apps with Lampa built in send Origin: null and form-labelled JSON.
        tv_app = {'Origin': 'null', 'Content-Type': 'application/x-www-form-urlencoded; charset=UTF-8'}
        # Older TV engines send file:// instead: Lampa on a Samsung TV with Tizen 5.5 does.
        old_tv_app = dict(tv_app, Origin='file://')
        for app in (tv_app, old_tv_app):
            with request(lan, '/settings', json.dumps({'action': 'get'}).encode(), app) as r:
                assert r.headers['Access-Control-Allow-Origin'] == app['Origin']
                assert json.load(r)['CacheSize'] == 6 * 1048576
            with request(lan, '/torrents', json.dumps({'action': 'list'}).encode(), app) as r:
                assert json.load(r)[0]['hash'] == torrent['hash']
        # Lampa opened over plain HTTP on the TV works at the TV address.
        with request(lan, '/settings', json.dumps({'action': 'get'}).encode(), dict(tv_app, Origin='http://lampa.mx')) as r:
            assert r.headers['Access-Control-Allow-Origin'] == 'http://lampa.mx'
        refused = [(base, '/settings', {'action': 'get'}, tv_app),
                   (lan, '/api/torrents', {'link': 'invalid'}, tv_app),
                   (base, '/settings', {'action': 'get'}, old_tv_app),
                   (lan, '/api/torrents', {'link': 'invalid'}, old_tv_app),
                   (lan, '/settings', {'action': 'get'}, {'Host': 'rebind.example:8090'}),
                   (base, '/api/status', None, {'Host': 'rebind.example'}),
                   # Any device on the network can answer for a .local name.
                   (base, '/api/status', None, {'Host': 'mac.local'}),
                   # Other sites' video or image tags can't load the controls.
                   (base, '/api/status', None, {'Sec-Fetch-Site': 'cross-site'})]
        for url, path, body, headers in refused:
            try: request(url, path, json.dumps(body).encode() if body else None, headers)
            except urllib.error.HTTPError as e: assert e.code == 403, (url, path, e.code)
            else: raise AssertionError(f'{url}{path} accepted {headers}')
        mark('TV apps\' origins, null and file://, work only on the TV listener; unknown host names are refused')
        # Settings -> Cache: only the Mac changes it, and the loaded torrent keeps its cache.
        assert api(base, '/api/cache', {'mib': 192}) == {'mib': 192}
        status = api(base, '/api/status')
        assert status['cache_setting_mib'] == 192, status['cache_setting_mib']
        assert status['cache']['budget_bytes'] == 6 * 1048576, status['cache']
        with request(lan, '/settings', json.dumps({'action': 'get'}).encode(), tv_app) as r:
            assert json.load(r)['CacheSize'] == 192 * 1048576
        for url, body, code in ((lan, {'mib': 96}, 403), (base, {'mib': 3}, 400), (base, {'mib': 300}, 400)):
            try: api(url, '/api/cache', body)
            except urllib.error.HTTPError as e: assert e.code == code, (url, body, e.code)
            else: raise AssertionError(f'{url} accepted cache {body}')
        assert api(base, '/api/status')['cache_setting_mib'] == 192
        mark('Cache size changes only from the Mac, for the next torrent')
        for origin in (base, lan):
            with request(origin, '/api/stream/2', headers={'Range': 'bytes=11-1048586'}) as r:
                assert r.status == 206
                assert r.read() == payload(swarm.prefix + 11, 1048576)
        with request(lan, '/stream?link=' + torrent['hash'] + '&m3u') as r:
            assert lan.encode() in r.read()
        mark('Byte ranges and playlist URLs work over LAN')

        # A TV leaves a range open on the LAN. Lampa on a different device
        # (loopback here) tries to load another torrent before the TV resumes.
        other = Swarm(24)
        try:
            path = '/stream/movie.mkv?link=' + torrent['hash'] + '&index=2&play'
            with request(lan, path, headers={'Range': 'bytes=0-'}) as held:
                assert held.read(1024) == payload(swarm.prefix, 1024)
                for _ in range(80):
                    playback = api(base, '/api/status')['torrent']['playback']
                    if playback and playback['state'] == 'waiting_for_player':
                        break
                    time.sleep(.1)
                else:
                    raise AssertionError('The TV did not pause')
                new_link = other.tracker_url.replace('/announce', '/file.torrent')
                same = api(base, '/torrents', {'action': 'add', 'link': torrent['hash']})
                assert same['hash'] == torrent['hash']
                for body in ({'action': 'add', 'link': new_link},
                             {'action': 'add', 'link': 'magnet:?xt=urn:btih:' + other.info_hash.hex()},
                             {'action': 'drop', 'hash': torrent['hash']},
                             {'action': 'rem', 'hash': torrent['hash']}):
                    try:
                        api(base, '/torrents', body)
                    except urllib.error.HTTPError as error:
                        assert error.code == 409, error.code
                    else:
                        raise AssertionError(f"Another device could {body['action']} over the paused TV")
                # The second TV never needs to press Play. Its preload and
                # status requests can follow a selection even if add failed.
                other_path = '/stream?link=' + other.info_hash.hex() + '&index=2&'
                for action in ('preload', 'stat'):
                    try:
                        api(base, other_path + action)
                    except urllib.error.HTTPError as error:
                        assert error.code == 409, error.code
                    else:
                        raise AssertionError(f'Another device could {action} a different torrent')
                assert api(lan, '/stream?link=' + torrent['hash'] + '&stat')['hash'] == torrent['hash']
                current = api(base, '/api/status')['torrent']
                assert current['hash'] == torrent['hash'] and current['active_readers'] == 1
                events = api(base, '/api/peers')['events']
                assert any('another device' in event['message'] for event in events)
                assert urllib.parse.urlsplit(lan).hostname not in json.dumps(events)
                assert held.read(12 << 20) == payload(swarm.prefix + 1024, 12 << 20)
            mark('A second device cannot interrupt a paused TV by selecting, preloading or dropping a torrent')
        finally:
            other.close()

        parsed = urllib.parse.urlsplit(lan)
        connection = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=5)
        connection.request('GET', '/api/stream/2')
        response = connection.getresponse()
        response.read(1024)
        n = api(base, data={'enabled': False})
        assert not n['addresses']
        partial = 1024
        try: partial += len(response.read())
        except http.client.IncompleteRead as error: partial += len(error.partial)
        connection.close()
        assert partial < swarm.movie_size, 'TV response continued after disabling access'
        try: api(lan)
        except (urllib.error.URLError, OSError): pass
        else: raise AssertionError('TV listener still accepts connections')
        assert api(base, '/api/status')['torrent']['hash'] == torrent['hash']
        with request(base, '/api/stream/2', headers={'Range': 'bytes=-4096'}) as r:
            assert r.read() == payload(swarm.total - 4096, 4096)
        mark('Disabling TV access closes TV streams and preserves Mac playback')
        try: api(base, data={'enabled': True, 'port': 0})
        except urllib.error.HTTPError as e: assert e.code == 400
        else: raise AssertionError('Invalid TV port accepted')
        assert not api(base)['enabled']
        mark('Invalid port rejected without changing settings')
        with socket.socket() as conflict:
            conflict.bind((parsed.hostname, 0)); conflict.listen()
            port = conflict.getsockname()[1]
            n = api(base, data={'enabled': True, 'port': port})
            assert n['errors'], n
            assert not any(a['url'] == f'http://{parsed.hostname}:{port}' for a in n['addresses'])
        for _ in range(50):
            n = api(base)
            if any(a['url'] == f'http://{parsed.hostname}:{port}' for a in n['addresses']): break
            time.sleep(.1)
        else: raise AssertionError('Listener did not recover after port was freed')
        mark('Port conflict is reported and listener recovers')
        api(base, data={'enabled': False})
        result = {'passed': passed, 'tested_lan_url': lan, 'cache_mib': 6,
                  'torrent_survived_tv_toggle': True, 'physical_tv_tested': False}
        Path(args.report).parent.mkdir(exist_ok=True, parents=True)
        Path(args.report).write_text(json.dumps(result, indent=2) + '\n')
    finally:
        process.terminate()
        try: process.wait(timeout=5)
        except subprocess.TimeoutExpired: process.kill(); process.wait()
        swarm.close()
