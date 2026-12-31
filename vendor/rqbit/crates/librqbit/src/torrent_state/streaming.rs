use std::{
    collections::VecDeque,
    io::SeekFrom,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
    time::Instant,
};

use anyhow::Context;
use dashmap::DashMap;

use librqbit_core::lengths::{CurrentPiece, Lengths, ValidPieceIndex};
use tokio::{
    io::{AsyncRead, AsyncSeek},
    sync::OwnedSemaphorePermit,
};
use tracing::{debug, trace};

use crate::{
    ManagedTorrent, file_info::FileInfo, piece_tracker::RamWindow, storage::TorrentStorage,
};

use super::{ManagedTorrentHandle, TorrentMetadata};

type StreamId = usize;

// 32 mb lookahead by default.
const PER_STREAM_BUF_DEFAULT: u64 = 32 * 1024 * 1024;

struct StreamState {
    file_id: usize,
    file_len: u64,
    file_abs_offset: u64,
    position: u64,
    waker: Option<Waker>,
}

impl StreamState {
    fn current_piece(&self, lengths: &Lengths) -> Option<CurrentPiece> {
        lengths.compute_current_piece(self.position, self.file_abs_offset)
    }

    fn queue<'a>(
        &self,
        lengths: &'a Lengths,
        lookahead: u64,
    ) -> impl Iterator<Item = ValidPieceIndex> + use<'a> {
        let start = self.file_abs_offset + self.position;
        let end = (start + lookahead).min(self.file_abs_offset + self.file_len);
        let dpl = lengths.default_piece_length();
        let start_id = (start / dpl as u64).try_into().unwrap();
        let end_id = if self.position >= self.file_len {
            start_id
        } else {
            end.div_ceil(dpl as u64).try_into().unwrap()
        };
        (start_id..end_id).filter_map(|i| lengths.validate_piece_index(i))
    }

    /// The pieces `queue` yields, as (first, end).
    fn queue_range(&self, lengths: &Lengths, lookahead: u64) -> (u32, u32) {
        let start = self.file_abs_offset + self.position;
        let end = (start + lookahead).min(self.file_abs_offset + self.file_len);
        let dpl = lengths.default_piece_length() as u64;
        let pieces = lengths.total_pieces() as u64;
        let start_id = (start / dpl).min(pieces);
        let end_id = if self.position >= self.file_len {
            start_id
        } else {
            end.div_ceil(dpl).min(pieces)
        };
        (start_id as u32, end_id as u32)
    }
}

#[derive(Default)]
pub(crate) struct TorrentStreams {
    next_stream_id: AtomicUsize,
    streams: DashMap<StreamId, StreamState>,
}

impl TorrentStreams {
    fn next_id(&self) -> usize {
        self.next_stream_id.fetch_add(1, Ordering::Relaxed)
    }

    fn register_waker(&self, stream_id: StreamId, waker: Waker) {
        if let Some(mut s) = self.streams.get_mut(&stream_id) {
            let vm = s.value_mut();
            vm.waker = Some(waker);
        }
    }

    // Interleave 1st, 2nd etc pieces from each active stream in turn until they get 1/10th of the file .
    pub(crate) fn iter_next_pieces<'a>(
        &'a self,
        lengths: &'a Lengths,
    ) -> impl Iterator<Item = ValidPieceIndex> + 'a {
        struct Interleave<I> {
            all: VecDeque<I>,
        }

        impl<I: Iterator<Item = ValidPieceIndex>> Iterator for Interleave<I> {
            type Item = ValidPieceIndex;

            fn next(&mut self) -> Option<Self::Item> {
                while let Some(mut it) = self.all.pop_front() {
                    if let Some(piece) = it.next() {
                        self.all.push_back(it);
                        return Some(piece);
                    }
                }
                None
            }
        }

        let mut all: Vec<_> = self
            .streams
            .iter()
            .map(|s| s.queue(lengths, PER_STREAM_BUF_DEFAULT))
            .collect();

        // Shuffle to decrease determinism and make queueing fairer.
        use rand::seq::SliceRandom;
        all.shuffle(&mut rand::rng());

        Interleave { all: all.into() }
    }

    /// Interleave active readers, leaving one slot for transitions. No file-size scan, and no
    /// list: each reader's share of the window is a range of pieces.
    pub(crate) fn ram_window(&self, lengths: &Lengths, slots: usize) -> RamWindow {
        let limit = slots.saturating_sub(1);
        let lookahead = limit as u64 * lengths.default_piece_length() as u64;
        let queues: Vec<(u32, u32)> = self
            .streams
            .iter()
            .map(|s| s.queue_range(lengths, lookahead))
            .collect();
        RamWindow::interleave(&queues, limit.try_into().unwrap_or(u32::MAX))
    }

    // A waker means a read actually returned Pending. A full HTTP send
    // queue (for example during a pause) does not count as a blocked read.
    pub(crate) fn has_blocked_reader(&self) -> bool {
        self.streams.iter().any(|s| s.waker.is_some())
    }

    pub(crate) fn waiting_for(&self, lengths: &Lengths, piece: u32) -> bool {
        self.streams.iter().any(|s| {
            s.waker.is_some()
                && s.current_piece(lengths)
                    .is_some_and(|p| p.id.get() == piece)
        })
    }

    pub(crate) fn wake_streams_on_piece_completed(
        &self,
        piece_id: ValidPieceIndex,
        lengths: &Lengths,
    ) {
        for mut w in self.streams.iter_mut() {
            if w.value().current_piece(lengths).map(|p| p.id) == Some(piece_id)
                && let Some(waker) = w.value_mut().waker.take()
            {
                debug!(
                    stream_id = *w.key(),
                    piece_id = piece_id.get(),
                    "waking stream"
                );
                waker.wake();
            }
        }
    }

    fn drop_stream(&self, stream_id: StreamId) -> Option<StreamState> {
        debug!(stream_id, "dropping stream");
        self.streams.remove(&stream_id).map(|s| s.1)
    }

    pub(crate) fn streamed_file_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.streams.iter().map(|s| s.value().file_id)
    }
}

pub struct FileStream {
    torrent: ManagedTorrentHandle,
    metadata: Arc<TorrentMetadata>,
    streams: Arc<TorrentStreams>,
    stream_id: usize,
    file_id: usize,
    position: u64,

    // file params
    file_len: u64,
    file_torrent_abs_offset: u64,

    _blocking_permit: OwnedSemaphorePermit,
}

macro_rules! map_io_err {
    ($e:expr) => {
        $e.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    };
}

macro_rules! poll_try_io {
    ($e:expr) => {{
        let e = map_io_err!($e);
        match e {
            Ok(r) => r,
            Err(e) => {
                debug!("stream error {e:#}");
                return Poll::Ready(Err(e));
            }
        }
    }};
}

impl AsyncRead for FileStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        tbuf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // if the file is over, return 0
        if self.position == self.file_len {
            debug!(
                stream_id = self.stream_id,
                file_id = self.file_id,
                "stream completed, EOF"
            );
            return Poll::Ready(Ok(()));
        }

        let current = poll_try_io!(
            self.metadata
                .lengths()
                .compute_current_piece(self.position, self.file_torrent_abs_offset)
                .context("invalid position")
        );

        // Eviction and reads share the live-state lock. Checking HAVE and then
        // reading in separate critical sections would race with a seek/eviction.
        let ram_live = self.torrent.with_state(|s| match s {
            crate::ManagedTorrentState::Live(l) if l.files.ram_cache_slots().is_some() => {
                Some(l.clone())
            }
            _ => None,
        });
        if let Some(live) = ram_live {
            let g = live.lock_read("read RAM stream");
            let have =
                poll_try_io!(g.get_chunks()).get_have_pieces().as_slice()[current.id.get_usize()];
            if !have {
                self.streams
                    .register_waker(self.stream_id, cx.waker().clone());
                return Poll::Pending;
            }
            let count = tbuf
                .remaining()
                .min(current.piece_remaining as usize)
                .min((self.file_len - self.position) as usize);
            poll_try_io!(live.files.pread_exact(
                self.file_id,
                self.position,
                &mut tbuf.initialize_unfilled()[..count]
            ));
            drop(g);
            self.as_mut().advance(count as u64);
            tbuf.advance(count);
            return Poll::Ready(Ok(()));
        }

        // if the piece is not there, register to wake when it is
        // check if we have the piece for real
        let have = poll_try_io!(self.torrent.with_chunk_tracker(|ct| {
            let have = ct.get_have_pieces().as_slice()[current.id.get() as usize];
            if !have {
                self.streams
                    .register_waker(self.stream_id, cx.waker().clone());
            }
            have
        }));
        if !have {
            debug!(stream_id = self.stream_id, file_id = self.file_id, piece_id = %current.id, "poll pending, not have");
            return Poll::Pending;
        }

        // actually stream the piece
        let buf = tbuf.initialize_unfilled();
        let file_remaining = self.file_len - self.position;
        let bytes_to_read: usize = poll_try_io!(
            (buf.len() as u64)
                .min(current.piece_remaining as u64)
                .min(file_remaining)
                .try_into()
        );

        let buf = &mut buf[..bytes_to_read];

        let start = Instant::now();
        poll_try_io!(poll_try_io!(self.torrent.shared.spawner.block_in_place(
            || {
                self.torrent.with_storage_and_file(
                    self.file_id,
                    |files, _fi| {
                        files.pread_exact(self.file_id, self.position, buf)?;
                        Ok::<_, anyhow::Error>(())
                    },
                    &self.metadata,
                )
            }
        )));

        trace!(
            buflen = buf.len(),
            stream_id = self.stream_id,
            file_id = self.file_id,
            read_time = ?start.elapsed(),
            "will write bytes"
        );

        self.as_mut().advance(bytes_to_read as u64);
        tbuf.advance(bytes_to_read);

        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for FileStream {
    fn start_seek(
        mut self: std::pin::Pin<&mut Self>,
        position: std::io::SeekFrom,
    ) -> std::io::Result<()> {
        let end_i64 = map_io_err!(TryInto::<i64>::try_into(self.file_len))?;
        let new_pos: i64 = match position {
            SeekFrom::Start(s) => map_io_err!(s.try_into())?,
            SeekFrom::End(e) => map_io_err!(TryInto::<i64>::try_into(self.file_len))? + e,
            SeekFrom::Current(o) => map_io_err!(TryInto::<i64>::try_into(self.position))? + o,
        };

        if new_pos < 0 || new_pos > end_i64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                anyhow::anyhow!("invalid seek"),
            ));
        }

        self.as_mut().set_position(map_io_err!(new_pos.try_into())?);
        debug!(stream_id = self.stream_id, position = self.position, "seek");
        Ok(())
    }

    fn poll_complete(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.position))
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        self.streams.drop_stream(self.stream_id);
        self.torrent.wake_stream_downloads();
    }
}

fn contiguous_bytes(have: &crate::type_aliases::BS, piece_size: u64, start: u64, len: u64) -> u64 {
    let first = (start / piece_size) as usize;
    let count = have.get(first..).map_or(0, |bits| bits.leading_ones());
    (count as u64 * piece_size)
        .saturating_sub(start % piece_size)
        .min(len)
}

impl ManagedTorrent {
    /// Verified, immediately readable bytes from a file-relative offset.
    /// A later cached range beyond a gap cannot keep this reader playing.
    pub fn ready_bytes(&self, file: usize, position: u64, limit: u64) -> Option<u64> {
        let metadata = self.metadata.load_full()?;
        let fi = metadata.file_infos.get(file)?;
        let len = fi.len.checked_sub(position)?.min(limit);
        self.with_chunk_tracker(|ct| {
            contiguous_bytes(
                ct.get_have_pieces().as_slice(),
                metadata.lengths().default_piece_length() as u64,
                fi.offset_in_torrent + position,
                len,
            )
        })
        .ok()
    }

    fn wake_stream_downloads(&self) {
        self.with_state(|s| {
            if let crate::ManagedTorrentState::Live(l) = s {
                l.wake_stream_downloads();
            }
        });
    }
    fn with_storage_and_file<F, R>(
        &self,
        file_id: usize,
        f: F,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<R>
    where
        F: FnOnce(&dyn TorrentStorage, &FileInfo) -> R,
    {
        self.with_state(|s| {
            let files = match s {
                crate::ManagedTorrentState::Paused(p) => &*p.files,
                crate::ManagedTorrentState::Live(l) => &*l.files,
                s => anyhow::bail!("with_storage_and_file: invalid state: {}", s.name()),
            };
            let fi = metadata.file_infos.get(file_id).context("invalid file")?;
            Ok(f(files, fi))
        })
    }

    fn streams(&self) -> anyhow::Result<Arc<TorrentStreams>> {
        self.with_state(|s| match s {
            crate::ManagedTorrentState::Paused(p) => Ok(p.streams.clone()),
            crate::ManagedTorrentState::Live(l) => Ok(l.streams.clone()),
            s => anyhow::bail!("streams: invalid state {}", s.name()),
        })
    }

    fn maybe_reconnect_needed_peers_for_file(&self, file_id: usize) -> bool {
        // If we have the full file, don't bother.
        if self.is_file_finished(file_id) {
            return false;
        }
        self.with_state(|state| {
            if let crate::ManagedTorrentState::Live(l) = &state {
                l.reconnect_all_not_needed_peers();
            }
        });
        true
    }

    fn is_file_finished(&self, file_id: usize) -> bool {
        let metadata = self.metadata.load();
        let metadata = match metadata.as_ref() {
            Some(r) => r,
            None => return false,
        };
        // TODO: would be nice to remove locking
        self.with_chunk_tracker(|ct| ct.is_file_finished(&metadata.file_infos[file_id]))
            .unwrap_or(false)
    }

    pub async fn stream(self: Arc<Self>, file_id: usize) -> anyhow::Result<FileStream> {
        self.stream_from(file_id, 0).await
    }

    /// A stream that starts at `start`. Creating one at 0 and seeking would first ask peers
    /// for the start of the file, and with every peer free to take a piece that can push
    /// useful pieces out of a RAM cache.
    pub async fn stream_from(
        self: Arc<Self>,
        file_id: usize,
        start: u64,
    ) -> anyhow::Result<FileStream> {
        // Streams need live or paused state, so wait out the initial check
        // of existing data instead of failing while it runs.
        self.wait_until_initialized().await?;
        let metadata = self
            .metadata
            .load_full()
            .context("torrent metadata is not resolved")?;
        let (fd_len, fd_offset) = self.with_storage_and_file(
            file_id,
            |_fd, fi| (fi.len, fi.offset_in_torrent),
            &metadata,
        )?;
        anyhow::ensure!(start <= fd_len, "start is past the end of the file");
        let streams = self.streams()?;
        let blocking_permit = self.shared().spawner.semaphore().acquire_owned().await?;
        let s = FileStream {
            stream_id: streams.next_id(),
            streams: streams.clone(),
            file_id,
            position: start,

            file_len: fd_len,
            file_torrent_abs_offset: fd_offset,
            _blocking_permit: blocking_permit,
            torrent: self,
            metadata,
        };
        streams.streams.insert(
            s.stream_id,
            StreamState {
                file_id,
                position: start,
                waker: None,
                file_len: fd_len,
                file_abs_offset: fd_offset,
            },
        );
        s.torrent.maybe_reconnect_needed_peers_for_file(file_id);
        s.torrent.wake_stream_downloads();

        debug!(stream_id = s.stream_id, file_id, "started stream");

        Ok(s)
    }
}

impl FileStream {
    pub fn position(&self) -> u64 {
        self.position
    }

    fn advance(&mut self, diff: u64) {
        self.set_position(self.position + diff)
    }

    fn set_position(&mut self, new_pos: u64) {
        self.position = new_pos;
        self.streams
            .streams
            .get_mut(&self.stream_id)
            .unwrap()
            .value_mut()
            .position = new_pos;
        self.torrent.wake_stream_downloads();
    }

    pub fn len(&self) -> u64 {
        self.file_len
    }
}

#[test]
fn ready_bytes_stop_at_the_first_gap_and_range_end() {
    // File begins in the middle of piece zero. Pieces zero, one and three are verified.
    let have = crate::type_aliases::BS::from_slice(&[0b11010000]);
    assert_eq!(contiguous_bytes(have, 16, 5, 59), 27);
    assert_eq!(contiguous_bytes(have, 16, 5, 7), 7);
    assert_eq!(contiguous_bytes(have, 16, 32, 32), 0);
    assert_eq!(contiguous_bytes(have, 16, 39, 25), 0);
    assert_eq!(contiguous_bytes(have, 16, 48, 9), 9);
    assert_eq!(contiguous_bytes(have, 16, 55, 0), 0);
}
