//! Diagnostics for the HTTP readers. No torrent handles, paths, URLs or peer
//! addresses. Everything here is bounded independently of the size of the file.
use librqbit::ManagedTorrent;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Duration, Instant},
};

const EVENT_LIMIT: usize = 32;
const SLOW: Duration = Duration::from_secs(2);
// The Samsung player routinely leaves 3–4 s between reads. Recording
// each gap would flush an actual pause out of the history in a minute.
pub const PLAYER_PAUSE: Duration = Duration::from_secs(10);

#[derive(Default, Clone)]
pub struct History(VecDeque<(Instant, &'static str)>);

impl History {
    pub fn push(&mut self, message: &'static str) {
        if self.0.len() == EVENT_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back((Instant::now(), message));
    }

    pub fn events(&self) -> Vec<Value> {
        self.0
            .iter()
            .rev()
            .map(|(at, message)| json!({"age_seconds": at.elapsed().as_secs(), "message": message}))
            .collect()
    }
}

// One per HTTP response with a reader permit. HEAD and preload don't count.
struct Stream {
    id: u64,
    // Only while the response is open. Never copied to status or history.
    client: IpAddr,
    file: usize,
    position: u64,
    end: u64,
    length: u64,
    sending: bool,
    changed: Instant,
    reported: bool,
    samples: VecDeque<(Instant, u64)>,
}

impl Stream {
    fn report_wait(&mut self, history: &mut History) {
        let threshold = if self.sending { PLAYER_PAUSE } else { SLOW };
        if !self.reported && self.changed.elapsed() >= threshold {
            self.reported = true;
            history.push(if self.sending {
                "Waiting for the player to read"
            } else {
                "Waiting for video data"
            });
        }
    }

    fn state(&self) -> &'static str {
        if self.changed.elapsed() < SLOW {
            "streaming"
        } else if self.sending {
            "waiting_for_player"
        } else {
            "waiting_for_data"
        }
    }

    // Sample completed HTTP handoffs roughly once per second. Skip the
    // initial burst, long gaps, and startup buffering. This is a consumption
    // estimate, never a measurement of the player's private buffer.
    fn sample(&mut self, now: Instant) {
        if self
            .samples
            .back()
            .is_some_and(|(t, _)| now.duration_since(*t) < Duration::from_secs(1))
        {
            return;
        }
        if self.samples.len() == 13 {
            self.samples.pop_front();
        }
        self.samples.push_back((now, self.position));
    }

    fn seconds(&self, ready: u64) -> Option<u64> {
        if self.changed.elapsed() >= SLOW || self.samples.len() < 6 {
            return None;
        }
        let (start, from) = *self.samples.get(1)?;
        let (end, to) = *self.samples.back()?;
        let bytes = to.checked_sub(from)?;
        if bytes == 0 {
            return None;
        }
        Some((ready as f64 * end.duration_since(start).as_secs_f64() / bytes as f64).round() as u64)
    }
}

// One sample per watchdog tick. Ignore startup bursts and never combine
// two HTTP ranges, even if a seek keeps the same torrent open.
#[derive(Default)]
struct BufferMonitor {
    id: Option<u64>,
    samples: VecDeque<(Instant, u64, u64)>,
}

impl BufferMonitor {
    fn draining(
        &mut self,
        now: Instant,
        id: u64,
        position: u64,
        verified: u64,
        ready: u64,
    ) -> bool {
        if self.id != Some(id)
            || self
                .samples
                .back()
                .is_some_and(|(t, _, _)| now.duration_since(*t) > SLOW)
        {
            self.samples.clear();
            self.id = Some(id);
        }
        if self.samples.len() == 9 {
            self.samples.pop_front();
        }
        self.samples.push_back((now, position, verified));
        let Some(&(at, start, downloaded)) = self.samples.front() else {
            return false;
        };
        let duration = now.duration_since(at);
        let consumed = position.saturating_sub(start);
        // Only ask for more peers when verified throughput falls behind
        // and the contiguous buffer covers less than 20 seconds of reads.
        duration >= Duration::from_secs(6)
            && consumed > verified.saturating_sub(downloaded)
            && (ready as u128 * duration.as_millis()) < u128::from(consumed) * 20_000
    }
}

#[derive(Default)]
pub struct Playback {
    monitor: BufferMonitor,
    pub history: History,
    streams: Vec<Stream>,
    peers_online: Option<bool>,
    counts: (u64, u64, u64),
}

impl Playback {
    pub fn has_other_player(&self, client: IpAddr) -> bool {
        self.streams
            .iter()
            .any(|s| s.client != client.to_canonical())
    }

    pub fn open(&mut self, id: u64, client: IpAddr, file: usize, start: u64, length: u64) {
        self.streams.push(Stream {
            id,
            client: client.to_canonical(),
            file,
            position: start,
            end: start + length,
            length,
            sending: false,
            changed: Instant::now(),
            reported: false,
            samples: Default::default(),
        });
        self.history.push("Player opened a range");
    }

    // Bytes already handed to the HTTP producer are outside the verified
    // read-ahead. Waiting for the client and waiting for data are distinct.
    pub fn advance(&mut self, id: u64, read: usize) {
        let Some(s) = self.streams.iter_mut().find(|s| s.id == id) else {
            return;
        };
        let now = Instant::now();
        // A wait can end between two one-second observations.
        s.report_wait(&mut self.history);
        if now.duration_since(s.changed) >= SLOW {
            s.samples.clear();
        }
        if s.reported {
            self.history.push(if s.sending {
                "Player is reading again"
            } else {
                "Video data arrived"
            });
        }
        s.reported = false;
        s.changed = now;
        s.sending = read != 0;
        s.position += read as u64;
        if !s.sending {
            s.sample(now);
        }
    }

    pub fn close(&mut self, id: u64, reason: &'static str) {
        if let Some(i) = self.streams.iter().position(|s| s.id == id) {
            self.streams.swap_remove(i).report_wait(&mut self.history);
        }
        self.history.push(reason);
    }

    // Called even with the control page closed.
    pub fn observe(&mut self, online: bool, counts: (u64, u64, u64)) {
        if self.peers_online.replace(online) == Some(!online) {
            self.history.push(if online {
                "Peers connected"
            } else {
                "No peers connected"
            });
        }
        for s in &mut self.streams {
            s.report_wait(&mut self.history);
        }
        if counts.1 > self.counts.1 {
            self.history.push("Released an unresponsive peer");
        }
        if counts.0 > self.counts.0 {
            self.history.push("Moved a verified peer up the queue");
        }
        if counts.2 > self.counts.2 {
            self.history.push("Searching DHT for more peers");
        }
        self.counts = counts;
    }

    // Called even with the control page closed. Cache fullness alone says
    // nothing about the next byte after a seek or an out-of-order download.
    pub fn needs_peers(&mut self, torrent: &ManagedTorrent, verified: u64) -> bool {
        let Some(s) = self.primary() else {
            self.monitor = BufferMonitor::default();
            return false;
        };
        let remaining = s.end - s.position;
        let ready = torrent
            .ready_bytes(s.file, s.position, remaining)
            .unwrap_or(0);
        let (id, position, waiting, sending) = (s.id, s.position, s.changed.elapsed(), s.sending);
        if waiting >= PLAYER_PAUSE {
            self.monitor = BufferMonitor::default();
        }
        if remaining == ready || (sending && waiting >= SLOW) {
            return false;
        }
        if !sending && waiting >= Duration::from_secs(4) && ready == 0 {
            return true;
        }
        self.monitor
            .draining(Instant::now(), id, position, verified, ready)
    }

    fn primary(&self) -> Option<&Stream> {
        // A short probe of an index at the end of a movie shouldn't replace
        // the main stream in the display. For equal lengths prefer the latest.
        self.streams.iter().max_by_key(|s| (s.length, s.id))
    }

    pub fn snapshot(&self, torrent: &ManagedTorrent) -> Option<Value> {
        let s = self.primary()?;
        let ready = torrent.ready_bytes(s.file, s.position, s.end - s.position)?;
        Some(json!({
            "file": s.file + 1, "position": s.position, "state": s.state(),
            "ready_bytes": ready, "estimated_seconds": s.seconds(ready),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TV: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 2));

    #[test]
    fn short_probe_does_not_replace_playback() {
        let mut p = Playback::default();
        p.open(1, TV, 0, 100, 1000);
        p.open(2, TV, 1, 0, 100);
        p.advance(1, 256);
        assert_eq!(p.primary().unwrap().position, 356);
        p.close(1, "Closed");
        assert_eq!(p.primary().unwrap().id, 2);
        p.close(2, "Closed");
        assert!(p.primary().is_none());
    }

    #[test]
    fn estimate_excludes_startup_and_expires_on_pause() {
        let mut p = Playback::default();
        p.open(1, TV, 0, 0, 10000);
        let s = &mut p.streams[0];
        let now = Instant::now();
        assert_eq!(s.seconds(500), None);
        s.sample(now - Duration::from_secs(6));
        for n in 1..=6 {
            s.position = 4096 + n * 100;
            s.sample(now - Duration::from_secs(6 - n));
        }
        assert_eq!(s.seconds(500), Some(5));
        s.changed -= SLOW;
        s.sending = true;
        assert_eq!(s.seconds(500), None);
        p.observe(true, (0, 0, 0));
        p.advance(1, 0);
        assert_eq!(p.primary().unwrap().seconds(500), None);
        assert_eq!(
            p.history.0.len(),
            1,
            "short gaps are common during playback"
        );
        p.advance(1, 128);
        p.streams[0].changed -= PLAYER_PAUSE;
        p.advance(1, 0);
        assert_eq!(p.history.0.len(), 3);
        assert_eq!(p.history.0.back().unwrap().1, "Player is reading again");
    }

    #[test]
    fn only_open_players_protect_their_streams() {
        let mut p = Playback::default();
        let other = "192.168.1.3".parse().unwrap();
        p.open(1, TV, 0, 0, 10000);
        assert!(!p.has_other_player("::ffff:192.168.1.2".parse().unwrap()));
        assert!(p.has_other_player(other));
        p.open(2, other, 1, 0, 20);
        assert!(p.has_other_player(TV));
        assert!(p.has_other_player(other));
        p.close(1, "Closed");
        assert!(!p.has_other_player(other));
        p.close(2, "Closed");
        assert!(!p.has_other_player(TV));
    }

    #[test]
    fn only_a_short_draining_buffer_requests_early_discovery() {
        let mut monitor = BufferMonitor::default();
        let now = Instant::now();
        for n in 0..6 {
            assert!(!monitor.draining(now + Duration::from_secs(n), 1, n * 100, n * 40, 1000));
        }
        assert!(monitor.draining(now + Duration::from_secs(6), 1, 600, 240, 1000));
        assert!(!monitor.draining(now + Duration::from_secs(7), 1, 700, 280, 3000));
        assert!(!monitor.draining(now + Duration::from_secs(8), 1, 800, 900, 100));
        assert!(!monitor.draining(now + Duration::from_secs(9), 2, 5000, 900, 100));
        assert!(!monitor.draining(now + Duration::from_secs(20), 2, 9000, 900, 100));
        assert_eq!(monitor.samples.len(), 1);
    }

    #[test]
    fn diagnostics_are_bounded_and_newest_first() {
        let mut h = History::default();
        for _ in 0..100 {
            h.push("Old");
        }
        h.push("Last");
        let events = h.events();
        assert_eq!(events.len(), EVENT_LIMIT);
        assert_eq!(events[0]["message"], "Last");
    }
}
