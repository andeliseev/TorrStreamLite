//! Numeric diagnostics for one loaded torrent. Only fixed labels can be recorded.
//! No addresses, client strings, torrent identifiers or error text.
use super::{PeerState, TorrentStateLive};
use crate::{Error, stream_connect::ConnectionKind};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::ErrorKind, net::SocketAddr, sync::atomic::Ordering::Relaxed};

// Only evidence from normal outgoing connections. A timeout alone does
// not identify a firewall or distinguish it from an offline peer.
#[derive(Default, Serialize)]
struct NetworkStats {
    attempts: u64,
    first_attempts: u64,
    connected: u64,
    handshakes: u64,
    connect_failures: BTreeMap<&'static str, u64>,
}

fn network(addr: SocketAddr) -> &'static str {
    match (addr.is_ipv4(), addr.port()) {
        (true, 6881..=6889) => "ipv4_6881_6889",
        (false, 6881..=6889) => "ipv6_6881_6889",
        (true, _) => "ipv4_other",
        (false, _) => "ipv6_other",
    }
}

#[derive(Default, Serialize)]
struct Counts {
    attempts: u64,
    fast_retries: u64,
    second_fast_retries: u64,
    utp_handshakes: u64,
    tcp_and_utp_failed: u64,
    connected: u64,
    handshakes: u64,
    unchoked: u64,
    never_unchoked: u64,
    setup_failures: BTreeMap<&'static str, u64>,
    established_ends: BTreeMap<&'static str, u64>,
    candidates_skipped: BTreeMap<&'static str, u64>,
    extra_results: u64,
    extra_admitted: u64,
    searches: BTreeMap<&'static str, u64>,
    network: BTreeMap<&'static str, NetworkStats>,
    pex_messages: u64,
    pex_added: u64,
    pex_admitted: u64,
    pex_dropped_ignored: u64,
    cancelled_piece_requests: BTreeMap<&'static str, u64>,
    shared_verified_pieces: u64,
    reassigned_blocks: u64,
    shared_hash_retries: u64,
}

#[derive(Default)]
pub(super) struct Report(Mutex<Counts>);

impl Report {
    pub(super) fn fast_retry(&self, second: bool) {
        let mut c = self.0.lock();
        c.fast_retries += 1;
        c.second_fast_retries += u64::from(second);
    }

    pub(super) fn shared_piece(&self) {
        self.0.lock().shared_verified_pieces += 1;
    }
    pub(super) fn rescued_block(&self) {
        self.0.lock().reassigned_blocks += 1;
    }
    pub(super) fn shared_retry(&self) {
        self.0.lock().shared_hash_retries += 1;
    }
    pub(super) fn attempt(&self, addr: SocketAddr, first: bool) {
        let mut c = self.0.lock();
        c.attempts += 1;
        let group = c.network.entry(network(addr)).or_default();
        group.attempts += 1;
        group.first_attempts += u64::from(first);
    }
    pub(super) fn connected(&self, addr: SocketAddr) {
        let mut c = self.0.lock();
        c.connected += 1;
        c.network.entry(network(addr)).or_default().connected += 1;
    }
    pub(super) fn handshake(&self, addr: SocketAddr, kind: ConnectionKind) {
        let mut c = self.0.lock();
        c.handshakes += 1;
        c.utp_handshakes += u64::from(matches!(kind, ConnectionKind::Utp));
        c.network.entry(network(addr)).or_default().handshakes += 1;
    }
    pub(super) fn pex(&self, added: u64, admitted: u64, ignored: u64) {
        let mut c = self.0.lock();
        c.pex_messages += 1;
        c.pex_added += added;
        c.pex_admitted += admitted;
        c.pex_dropped_ignored += ignored;
    }
    pub(super) fn unchoked(&self) {
        self.0.lock().unchoked += 1;
    }
    pub(super) fn skip(&self, reason: &'static str) {
        *self.0.lock().candidates_skipped.entry(reason).or_default() += 1;
    }
    pub(super) fn lookup(&self, reason: &'static str) {
        *self.0.lock().searches.entry(reason).or_default() += 1;
    }
    pub(super) fn result(&self, admitted: bool) {
        let mut c = self.0.lock();
        c.extra_results += 1;
        c.extra_admitted += u64::from(admitted);
    }

    pub(super) fn cancelled(&self, has_readers: bool, pieces: usize) {
        let reason = if has_readers {
            "outside_window"
        } else {
            "no_readers"
        };
        *self
            .0
            .lock()
            .cancelled_piece_requests
            .entry(reason)
            .or_default() += pieces as u64;
    }

    pub(super) fn end(
        &self,
        addr: SocketAddr,
        state: &PeerState,
        connected: bool,
        unchoked: bool,
        error: Option<&Error>,
    ) {
        use Error::*;
        let mut c = self.0.lock();
        let kind = match state {
            PeerState::Connecting(_) => {
                if matches!(error, Some(Connect { .. })) {
                    c.tcp_and_utp_failed += 1;
                }
                let reason = match error {
                    Some(
                        TcpConnect(librqbit_dualstack_sockets::Error::Connect(e))
                        | Connect {
                            tcp: librqbit_dualstack_sockets::Error::Connect(e),
                            ..
                        },
                    ) => match e.kind() {
                        ErrorKind::ConnectionRefused => "tcp_refused",
                        ErrorKind::ConnectionReset => "tcp_reset",
                        ErrorKind::TimedOut => "tcp_timeout",
                        ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => "unreachable",
                        ErrorKind::PermissionDenied => "permission_denied",
                        ErrorKind::AddrNotAvailable | ErrorKind::AddrInUse => "local_address_error",
                        ErrorKind::NetworkDown => "network_down",
                        _ => "tcp_error",
                    },
                    Some(TcpConnect(librqbit_dualstack_sockets::Error::SocketNew(_))) => {
                        "local_socket_error"
                    }
                    // The initial availability timer also covers TCP and handshake.
                    Some(Timeout(_)) if connected => "handshake_timeout",
                    Some(Timeout(_)) => "tcp_timeout",
                    Some(WrongInfoHash) => "wrong_torrent",
                    Some(ConnectingToOurselves) => "self_connection",
                    Some(DeserializeHandshake(_)) => "invalid_handshake",
                    Some(PeerDisconnectedReadingHandshake) => "handshake_closed",
                    Some(ReadHandshake(_) | WriteHandshake(_)) => "handshake_io",
                    Some(TcpConnect(_) | Connect { .. }) => "tcp_error",
                    _ => "other_setup",
                };
                *c.setup_failures.entry(reason).or_default() += 1;
                if !connected {
                    let group = c.network.entry(network(addr)).or_default();
                    *group.connect_failures.entry(reason).or_default() += 1;
                }
                return;
            }
            PeerState::Live(live) => {
                if !unchoked {
                    c.never_unchoked += 1;
                }
                if live.retiring {
                    if unchoked {
                        "stalled_transfer"
                    } else {
                        "stalled_choked"
                    }
                } else if matches!(error, Some(Timeout("waiting for initial bitfield"))) {
                    *c.setup_failures.entry("availability_timeout").or_default() += 1;
                    return;
                } else {
                    match error {
                        None => "released",
                        Some(PeerDisconnected) => "peer_closed",
                        Some(Timeout(_)) => "io_timeout",
                        Some(Read(e) | Write(e)) if e.kind() == ErrorKind::ConnectionReset => {
                            "reset"
                        }
                        Some(Read(_) | Write(_)) => "io_error",
                        Some(Deserialize(_) | ProtoSerialize(_)) => "protocol_error",
                        _ => "other",
                    }
                }
            }
            _ => return,
        };
        *c.established_ends.entry(kind).or_default() += 1;
    }
}

impl TorrentStateLive {
    /// Per-load counts. Attempts include retries. The current pool is a snapshot.
    pub fn peer_diagnostics(&self) -> Value {
        let s = self.peers.stats();
        let known = self.peers.states.len();
        let delivered = self
            .peers
            .states
            .iter()
            .filter(|peer| peer.get_live().is_some() && peer.verified_on_connection())
            .count();
        let session = self.shared.session.upgrade();
        let available = session.as_ref().is_some_and(|s| s.get_dht().is_some());
        let dht = if self.info().info().private {
            "private_torrent"
        } else if !available {
            "disabled"
        } else if known >= super::MAX_RAM_CANDIDATES {
            "candidate_limit"
        } else {
            "enabled"
        };
        json!({
            "pool": {"known": known, "limit": super::MAX_RAM_CANDIDATES, "seen":s.seen,
                "queued":s.queued, "connecting":s.connecting, "connected":s.live,
                "connected_tcp":s.live_tcp, "connected_utp":s.live_utp,
                "connected_seeders":s.live_seeders, "delivered_verified":delivered,
                "standby":s.not_needed, "backoff":s.dead},
            "utp_fallback":self.shared.connector.utp_fallback(),
            "dht": dht, "ipv4_only": session.map(|s| s.ipv4_only),
            "needs_more_peers":self.recovery.low_buffer.load(Relaxed),
            "counts": &*self.report.0.lock(),
        })
    }
}
