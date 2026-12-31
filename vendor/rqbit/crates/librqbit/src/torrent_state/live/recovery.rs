//! RAM streaming only. Never turn a full read-ahead or an idle HTTP socket
//! into a reason to drop peers. Let normal takeovers preserve partial pieces.
use super::{PeerState, TorrentStateLive, WriterRequest};
use crate::piece_tracker::RAM_STALL;
use futures::StreamExt;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const ROTATE_AFTER: Duration = Duration::from_secs(2);
const REFRESH_AFTER: Duration = Duration::from_secs(8);
const FAST_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Counters {
    pub(super) queued: AtomicBool,
    pub(super) low_buffer: AtomicBool,
    promoted: AtomicU64,
    rotations: AtomicU64,
    refreshes: AtomicU64,
}

#[derive(Default)]
pub(super) struct Watch {
    blocked: Option<(u32, Instant)>,
    last_rotation: Option<Instant>,
    searches: SearchSchedule,
}

/// Try the three alternate DHT root groups sooner during a shortage.
/// A brief recovery between pieces must not reset the burst limit.
#[derive(Default)]
struct SearchSchedule {
    last: Option<Instant>,
    rounds: u8,
}

impl SearchSchedule {
    fn start_if_due(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last {
            let elapsed = now.duration_since(last);
            if elapsed >= REFRESH_INTERVAL * 2 {
                self.rounds = 0;
            } else if elapsed < FAST_REFRESH_INTERVAL
                || (self.rounds >= 3 && elapsed < REFRESH_INTERVAL)
            {
                return false;
            }
        }
        self.last = Some(now);
        self.rounds = self.rounds.saturating_add(1);
        true
    }
}

impl Watch {
    pub(super) fn tick(&mut self, live: &Arc<TorrentStateLive>, wanted: Option<u32>) {
        let queued = live.recovery.queued.load(Relaxed);
        let mut stalled = None;
        if let Some(piece) = wanted.filter(|&p| live.streams.waiting_for(&live.lengths, p)) {
            let elapsed = match self.blocked {
                Some((p, start)) if p == piece => start.elapsed(),
                _ => {
                    self.blocked = Some((piece, Instant::now()));
                    Duration::ZERO
                }
            };
            // Only a genuinely blocked read can displace an existing peer.
            if elapsed >= Duration::from_millis(250)
                && self
                    .last_rotation
                    .is_none_or(|t| t.elapsed() >= ROTATE_AFTER)
                && live.rotate_blocked_peer(piece, elapsed, queued)
            {
                self.last_rotation = Some(Instant::now());
                live.recovery.rotations.fetch_add(1, Relaxed);
            }
            if elapsed >= REFRESH_AFTER {
                stalled = Some(piece);
            }
        } else {
            self.blocked = None;
        }
        // Both triggers share one cooldown. Don't compete with pending attempts.
        if (stalled.is_some() || live.recovery.low_buffer.load(Relaxed))
            && !queued
            && live.peers.stats.queued.load(Relaxed) == 0
            && live.peers.stats.connecting.load(Relaxed) == 0
            && live.discovery_needed(stalled)
            && self.searches.start_if_due(Instant::now())
        {
            live.refresh_discovery(stalled);
        }
    }
}

impl TorrentStateLive {
    /// Updated once per second by the HTTP playback observer, independently of the UI.
    pub fn set_low_buffer(&self, needed: bool) {
        self.recovery.low_buffer.store(needed, Relaxed);
    }

    fn discovery_needed(&self, stalled: Option<u32>) -> bool {
        match stalled {
            Some(piece) => self.streams.waiting_for(&self.lengths, piece),
            None => {
                // Only search ahead when we have room. A genuinely stalled
                // read can still use a replacement even with a full pool.
                self.peer_semaphore.available_permits() != 0
                    && self.recovery.low_buffer.load(Relaxed)
                    && self.streams.streamed_file_ids().next().is_some()
            }
        }
    }

    /// Queue promotions, blocked connections replaced, extra DHT lookups.
    pub fn playback_recovery_counts(&self) -> (u64, u64, u64) {
        (
            self.recovery.promoted.load(Relaxed),
            self.recovery.rotations.load(Relaxed),
            self.recovery.refreshes.load(Relaxed),
        )
    }

    pub(super) fn pop_candidate(&self, pending: &mut VecDeque<SocketAddr>) -> Option<SocketAddr> {
        if self.files.ram_cache_slots().is_none() {
            return pending.pop_front();
        }
        let mut best = None;
        let mut index = 0;
        pending.retain(|&addr| {
            let Some(priority) = self
                .peers
                .with_peer(addr, |p| {
                    matches!(p.get_state(), PeerState::Queued).then(|| p.playback_priority())
                })
                .flatten()
            else {
                return false;
            };
            if best.is_none_or(|(_, key)| priority < key) {
                best = Some((index, priority));
            }
            index += 1;
            true
        });
        let (index, _) = best?;
        if index > 0 {
            self.recovery.promoted.fetch_add(1, Relaxed);
        }
        pending.remove(index)
    }

    fn rotate_blocked_peer(&self, piece: u32, elapsed: Duration, queued: bool) -> bool {
        let owner = self
            .lock_read("stalled RAM reader")
            .get_pieces()
            .ok()
            .and_then(|p| p.stalled_owner(piece));
        // Without a replacement, respect the normal read deadline even on
        // a slow first block after a pause. Keepalives alone cannot extend
        // that deadline forever. An owned piece already waited RAM_STALL.
        let allowance = self
            .shared
            .options
            .peer_read_write_timeout
            .unwrap_or(Duration::from_secs(10));
        if !queued
            && elapsed
                < if owner.is_some() {
                    allowance.saturating_sub(RAM_STALL)
                } else {
                    allowance
                }
        {
            return false;
        }
        // The reader can have been blocked long before this peer connected.
        // last_data starts at connection time and advances on video chunks.
        // Give each peer its own allowance when no replacement is waiting.
        let min_silence = if owner.is_some() {
            RAM_STALL
        } else {
            ROTATE_AFTER
        };
        let min_silence = if queued {
            min_silence
        } else {
            min_silence.max(allowance)
        };
        let victim = if let Some(addr) = owner {
            // The piece tracker has already allowed five seconds without
            // useful data. A TCP keepalive doesn't reset that deadline.
            addr
        } else {
            if elapsed < ROTATE_AFTER || (queued && self.peer_semaphore.available_permits() != 0) {
                return false;
            }
            // No owner. Prefer an unproven idle connection. Never sacrifice
            // another reader's active downloads to make room.
            let Some((addr, _)) = self
                .peers
                .states
                .iter()
                .filter_map(|p| {
                    let l = p.get_live()?;
                    (!l.retiring
                        && l.requested_inflight_count() == 0
                        && l.last_data.elapsed() >= min_silence)
                        .then(|| (p.addr, p.playback_priority()))
                })
                .max_by_key(|(_, priority)| *priority)
            else {
                return false;
            };
            addr
        };
        self.peers
            .with_peer_mut(victim, "replace unresponsive RAM peer", |candidate| {
                let retry = !queued
                    && candidate.outgoing_address == Some(victim)
                    && candidate.verified_on_connection();
                let Some(peer) = candidate.get_live_mut() else {
                    return false;
                };
                if peer.retiring
                    || peer.last_data.elapsed() < min_silence
                    || !self.streams.waiting_for(&self.lengths, piece)
                {
                    return false;
                }
                if owner.is_some() {
                    if self
                        .lock_read("check stalled owner")
                        .get_pieces()
                        .ok()
                        .and_then(|p| p.stalled_owner(piece))
                        != owner
                    {
                        return false;
                    }
                } else if peer.requested_inflight_count() != 0 {
                    return false;
                }
                // Normal teardown releases reservations and wakes the other peers.
                // Allow one quick reconnect to an otherwise working peer if
                // there is no replacement. A second failure backs off.
                let outcome = if retry {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("no data for blocked RAM reader"))
                };
                peer.retiring = peer.tx.send(WriterRequest::Disconnect(outcome)).is_ok();
                peer.retiring
            })
            .unwrap_or(false)
    }

    fn refresh_discovery(self: &Arc<Self>, stalled: Option<u32>) {
        // Respect the torrent's privacy, session settings and the tracker
        // schedule. One short, non-announcing DHT lookup, cancelled on stop.
        if self.info().info().private || self.peers.states.len() >= super::MAX_RAM_CANDIDATES {
            return;
        }
        let Some(session) = self.shared.session.upgrade() else {
            return;
        };
        let Some(dht) = session.get_dht() else { return };
        // The first replies often repeat the entire pool. Bound both raw
        // work and new connections, without spending new slots on repeats.
        let round = self.recovery.refreshes.fetch_add(1, Relaxed);
        let mut candidates = dht
            .get_peers_for_recovery(self.info_hash(), round)
            .take(256);
        self.report.lookup(if stalled.is_some() {
            "blocked"
        } else {
            "early"
        });
        let weak = Arc::downgrade(self);
        self.spawn(
            tracing::debug_span!("ram_discovery"),
            "ram_discovery",
            async move {
                let _ = tokio::time::timeout(REFRESH_AFTER, async {
                    let mut admitted = 0;
                    while let Some(addr) = candidates.next().await {
                        let Some(live) = weak.upgrade() else { break };
                        if !live.discovery_needed(stalled)
                            || live.peers.states.len() >= super::MAX_RAM_CANDIDATES
                        {
                            break;
                        }
                        let added = live.add_peer_if_not_seen(addr)?;
                        live.report.result(added);
                        if added {
                            admitted += 1;
                            if admitted == 32 {
                                break;
                            }
                        }
                    }
                    Ok::<(), crate::Error>(())
                })
                .await;
                Ok(())
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_distinct_root_groups_then_back_off_until_quiet() {
        let mut schedule = SearchSchedule::default();
        let start = Instant::now();
        let mut search = |seconds| schedule.start_if_due(start + Duration::from_secs(seconds));
        assert!(search(0));
        assert!(!search(8));
        assert!(search(15));
        assert!(search(30));
        assert!(!search(45));
        assert!(!search(89));
        assert!(search(90));
        assert!(!search(105));
        assert!(search(210));
        assert!(search(225));
    }
}
