//! Large pieces leave very few independent jobs in a router's RAM window.
//! Keep the piece as the unit of reservation and verification, but assign
//! its blocks individually. Faster peers return for more work sooner.
use super::*;
use crate::storage::TorrentStorage;

pub(crate) const SHARE_FROM: u32 = 8 * 1024 * 1024;
const RESCUE_AFTER: Duration = Duration::from_secs(1);

struct Claim {
    peer: PeerHandle,
    since: Instant,
}

#[derive(Default)]
pub(super) struct Plan {
    // Blocks below next are received, pending, or released by a departing
    // peer. No scan or second bitmap proportional to the piece size.
    next: u32,
    released: Vec<u32>,
    pending: HashMap<u32, Claim>,
    contributors: HashSet<PeerHandle>,
}

impl Plan {
    pub(super) fn owners(self) -> HashSet<PeerHandle> {
        self.pending.into_values().map(|c| c.peer).collect()
    }

    pub(super) fn release(&mut self, peer: PeerHandle) {
        self.pending.retain(|&i, c| {
            if c.peer == peer {
                self.released.push(i);
                return false;
            }
            true
        });
    }

    pub(super) fn stalled(&self, last: &HashMap<PeerHandle, Instant>) -> Option<PeerHandle> {
        self.pending
            .values()
            .find(|c| {
                c.since.elapsed() >= RAM_STALL
                    && last.get(&c.peer).is_none_or(|t| t.elapsed() >= RAM_STALL)
            })
            .map(|c| c.peer)
    }

    pub(super) fn waiting(&self, last: &HashMap<PeerHandle, Instant>) -> bool {
        self.pending.is_empty() || self.stalled(last).is_some()
    }

    fn overdue(&self, peer: PeerHandle, before: Instant) -> Option<u32> {
        self.pending
            .iter()
            .filter(|(_, c)| c.peer != peer && c.since <= before)
            .min_by_key(|(_, c)| c.since)
            .map(|(&i, _)| i)
    }
}

impl PieceTracker {
    pub(crate) fn owns_chunk(&self, chunk: &ChunkInfo, peer: PeerHandle) -> bool {
        if let Some(plan) = self.shared.get(&chunk.piece_index) {
            return plan
                .pending
                .get(&chunk.chunk_index)
                .is_some_and(|c| c.peer == peer);
        }
        self.inflight
            .get(&chunk.piece_index)
            .is_some_and(|p| p.peer == peer)
    }

    pub(crate) fn delivered_block(&mut self, chunk: &ChunkInfo, peer: PeerHandle) {
        self.delivered_by(peer);
        if let Some(plan) = self.shared.get_mut(&chunk.piece_index) {
            plan.pending.remove(&chunk.chunk_index);
            plan.contributors.insert(peer);
        }
    }

    pub(crate) fn take_contributors(&mut self, id: ValidPieceIndex) -> Option<HashSet<PeerHandle>> {
        self.shared.remove(&id).map(|p| p.contributors)
    }

    pub(crate) fn retry_unshared(&mut self, id: ValidPieceIndex) {
        self.retry_single.insert(id);
    }

    pub(super) fn acquire_block(
        &mut self,
        peer: PeerHandle,
        window: &RamWindow,
        files: &FileInfos,
        storage: &dyn TorrentStorage,
        has: impl Fn(ValidPieceIndex) -> bool,
        unlocked: impl Fn(ValidPieceIndex) -> bool,
    ) -> Option<RamAcquired> {
        // Whole-piece retries use the normal silent-owner recovery.
        if !self.retry_single.is_empty()
            && let Some(stolen) = self.steal_ram_piece(peer, None, window, 10.0, &has, &unlocked)
        {
            return Some(stolen);
        }
        let lengths = *self.chunks.get_lengths();
        let now = Instant::now();
        // Only a peer delivering data can rescue a slow block early. A
        // brand new peer can still recover a piece after complete silence.
        let deadline = if self
            .last_delivery
            .get(&peer)
            .is_some_and(|t| t.elapsed() < RESCUE_AFTER)
        {
            RESCUE_AFTER
        } else {
            RAM_STALL
        };
        let before = now - deadline;
        let next = window.first(self.chunks.get_have_pieces().as_slice(), |p| {
            lengths.validate_piece_index(p).is_some_and(|id| {
                if !has(id) || self.verifying.contains(&id) {
                    return false;
                }
                let Some(plan) = self.shared.get(&id) else {
                    return !self.inflight.contains_key(&id);
                };
                !plan.released.is_empty()
                    || plan.next < lengths.chunks_per_piece(id)
                    || (plan.overdue(peer, before).is_some() && unlocked(id))
            })
        })?;
        let id = lengths.validate_piece_index(next)?;
        let mut evicted_bytes = 0;
        if !self.shared.contains_key(&id) {
            evicted_bytes = self.reserve_in_ram(id, peer, window, files, storage)?;
            if self.retry_single.contains(&id) {
                return Some(RamAcquired::Reserved {
                    piece: id,
                    evicted_bytes,
                });
            }
        }
        let plan = self.shared.entry(id).or_default();
        let index = if let Some(i) = plan.released.pop() {
            i
        } else if plan.next < lengths.chunks_per_piece(id) {
            let i = plan.next;
            plan.next += 1;
            i
        } else {
            plan.overdue(peer, before)?
        };
        let chunk = lengths.chunk_info_from_received_data(
            id,
            lengths.chunk_offset_in_piece(id, index)?,
            lengths.chunk_size(id, index)?,
        )?;
        let cancel = plan
            .pending
            .insert(index, Claim { peer, since: now })
            .map(|old| old.peer);
        Some(RamAcquired::Block {
            chunk,
            evicted_bytes,
            cancel,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescue_only_targets_another_peers_expired_request() {
        let a = PeerHandle::from(([127, 0, 0, 1], 1));
        let b = PeerHandle::from(([127, 0, 0, 1], 2));
        let since = Instant::now();
        let mut plan = Plan::default();
        plan.pending.insert(0, Claim { peer: a, since });
        plan.pending.insert(
            1,
            Claim {
                peer: b,
                since: since + RESCUE_AFTER,
            },
        );
        assert_eq!(plan.overdue(a, since), None);
        assert_eq!(plan.overdue(b, since), Some(0));
        plan.pending.insert(
            0,
            Claim {
                peer: b,
                since: since + RESCUE_AFTER,
            },
        );
        assert_eq!(plan.overdue(a, since), None);
        assert_eq!(plan.owners(), HashSet::from([b]));
    }

    #[test]
    fn losing_one_source_only_releases_its_pending_blocks() {
        let a = PeerHandle::from(([127, 0, 0, 1], 1));
        let b = PeerHandle::from(([127, 0, 0, 1], 2));
        let since = Instant::now();
        let mut plan = Plan {
            next: 4,
            ..Default::default()
        };
        plan.contributors.insert(a);
        plan.pending.insert(2, Claim { peer: a, since });
        plan.pending.insert(3, Claim { peer: b, since });
        plan.release(a);
        plan.release(a);
        assert_eq!(plan.released, vec![2]);
        assert_eq!(plan.next, 4);
        assert!(plan.contributors.contains(&a));
        assert!(!plan.waiting(&HashMap::new()));
        plan.release(b);
        assert!(plan.waiting(&HashMap::new()));
        assert!(plan.owners().is_empty());
    }
}
