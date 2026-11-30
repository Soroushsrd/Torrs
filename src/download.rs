use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use futures::{StreamExt, stream};
use indicatif::ProgressBar;
use log::debug;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

use crate::error::{Error, Result};
use crate::peer::{Connection, Message, PeerId};
use crate::storage::Storage;
use crate::torrent::Torrent;

const BLOCK_SIZE: u32 = 16 * 1024;
const PIPELINE_DEPTH: usize = 8;
const MAX_PEERS: usize = 40;
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ROUNDS: usize = 5;
const DEFAULT_ROUND_DELAY: Duration = Duration::from_secs(5);

/// Downloads a torrent's pieces from a swarm of peers.
#[derive(Debug, Clone)]
pub struct Downloader<'a> {
    torrent: &'a Torrent,
    peer_id: PeerId,
    rounds: usize,
    round_delay: Duration,
}

impl<'a> Downloader<'a> {
    pub fn new(torrent: &'a Torrent, peer_id: PeerId) -> Self {
        Self {
            torrent,
            peer_id,
            rounds: DEFAULT_ROUNDS,
            round_delay: DEFAULT_ROUND_DELAY,
        }
    }

    /// Sets how many times peers are (re)discovered before giving up, and the pause between rounds.
    pub fn retry(self, rounds: usize, round_delay: Duration) -> Self {
        Self {
            rounds,
            round_delay,
            ..self
        }
    }

    /// Downloads every piece into `storage`.
    ///
    /// The first round uses `initial_peers` (or calls `discover` if there are none); every later
    /// round calls `discover` for a fresh peer list. Progress is reported in bytes on `progress`.
    pub async fn run<F, Fut>(
        &self,
        storage: &Storage,
        initial_peers: Vec<SocketAddr>,
        discover: F,
        progress: &ProgressBar,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Vec<SocketAddr>>,
    {
        let total = self.torrent.num_pieces();
        let (verified_tx, verified_rx) = mpsc::channel(PIPELINE_DEPTH);
        let swarm = Swarm {
            torrent: self.torrent,
            peer_id: self.peer_id,
            queue: Mutex::new(PieceQueue::new(total)),
            changed: Notify::new(),
            verified: verified_tx,
            active_peers: AtomicUsize::new(0),
            progress,
        };

        let peers = async move {
            let mut candidates = initial_peers;
            let mut found_any = false;
            for round in 0..self.rounds {
                if swarm.is_done() {
                    break;
                }
                if round > 0 {
                    tokio::time::sleep(self.round_delay).await;
                }
                if candidates.is_empty() {
                    candidates = discover().await;
                }
                debug!("round {round}: {} candidate peers", candidates.len());
                found_any |= !candidates.is_empty();
                stream::iter(std::mem::take(&mut candidates))
                    .for_each_concurrent(MAX_PEERS, |addr| swarm.serve(addr))
                    .await;
            }
            Ok(found_any)
        };

        let (found_any, written) =
            tokio::try_join!(peers, write_pieces(storage, verified_rx, progress))?;
        match total - written {
            0 => Ok(()),
            _ if !found_any => Err(Error::NoPeers),
            missing => Err(Error::Incomplete(missing)),
        }
    }
}

async fn write_pieces(
    storage: &Storage,
    mut verified: mpsc::Receiver<(u32, Vec<u8>)>,
    progress: &ProgressBar,
) -> Result<u32> {
    let mut written = 0;
    while let Some((index, data)) = verified.recv().await {
        storage.write_piece(index, &data).await?;
        progress.inc(data.len() as u64);
        written += 1;
    }
    Ok(written)
}

struct Swarm<'a> {
    torrent: &'a Torrent,
    peer_id: PeerId,
    queue: Mutex<PieceQueue>,
    changed: Notify,
    verified: mpsc::Sender<(u32, Vec<u8>)>,
    active_peers: AtomicUsize,
    progress: &'a ProgressBar,
}

impl Swarm<'_> {
    fn queue(&self) -> MutexGuard<'_, PieceQueue> {
        self.queue.lock().expect("piece queue lock poisoned")
    }

    fn is_done(&self) -> bool {
        self.queue().is_done()
    }

    fn track_peer(&self, connected: bool) {
        let active = if connected {
            self.active_peers.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.active_peers.fetch_sub(1, Ordering::Relaxed) - 1
        };
        self.progress.set_prefix(format!("{active} peers"));
    }

    async fn serve(&self, addr: SocketAddr) {
        if self.is_done() {
            return;
        }
        let session = async {
            let conn = Connection::connect(addr, self.torrent.info_hash, self.peer_id).await?;
            self.track_peer(true);
            let result = self
                .exchange(PeerSession::new(conn, self.torrent.num_pieces()))
                .await;
            self.track_peer(false);
            result
        };
        if let Err(e) = session.await {
            debug!("peer {addr}: {e}");
        }
    }

    async fn exchange<S>(&self, mut peer: PeerSession<S>) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        peer.conn.send(Message::Interested).await?;
        loop {
            let changed = self.changed.notified();
            if self.is_done() {
                return Ok(());
            }
            if peer.choked {
                let message = peer.next().await?;
                peer.apply(message);
                continue;
            }

            let next = self.queue().take(|index| peer.has(index));
            let Some(index) = next else {
                tokio::select! {
                    message = peer.next() => peer.apply(message?),
                    () = changed => {}
                }
                continue;
            };

            let piece = peer
                .fetch_piece(index, self.torrent.piece_len(index))
                .await
                .and_then(|data| self.verify(index, data));
            match piece {
                Ok(data) => {
                    self.verified
                        .send((index, data))
                        .await
                        .map_err(|_| Error::Io(std::io::ErrorKind::BrokenPipe.into()))?;
                    self.queue().complete();
                    self.changed.notify_waiters();
                }
                Err(e) => {
                    self.queue().put_back(index);
                    self.changed.notify_waiters();
                    if !matches!(e, Error::Choked) {
                        return Err(e);
                    }
                }
            }
        }
    }

    fn verify(&self, index: u32, data: Vec<u8>) -> Result<Vec<u8>> {
        if Sha1::digest(&data).as_slice() == self.torrent.piece_hashes[index as usize] {
            Ok(data)
        } else {
            Err(Error::HashMismatch(index))
        }
    }
}

#[derive(Debug)]
struct PieceQueue {
    pending: BTreeSet<u32>,
    remaining: u32,
}

impl PieceQueue {
    fn new(pieces: u32) -> Self {
        Self {
            pending: (0..pieces).collect(),
            remaining: pieces,
        }
    }

    fn take(&mut self, available: impl Fn(u32) -> bool) -> Option<u32> {
        let index = self.pending.iter().copied().find(|&i| available(i))?;
        self.pending.remove(&index);
        Some(index)
    }

    fn put_back(&mut self, index: u32) {
        self.pending.insert(index);
    }

    fn complete(&mut self) {
        self.remaining -= 1;
    }

    fn is_done(&self) -> bool {
        self.remaining == 0
    }
}

struct PeerSession<S> {
    conn: Connection<S>,
    bitfield: Vec<u8>,
    choked: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> PeerSession<S> {
    fn new(conn: Connection<S>, pieces: u32) -> Self {
        Self {
            conn,
            bitfield: vec![0; pieces.div_ceil(8) as usize],
            choked: true,
        }
    }

    fn has(&self, index: u32) -> bool {
        self.bitfield
            .get(index as usize / 8)
            .is_some_and(|byte| byte & (0x80 >> (index % 8)) != 0)
    }

    fn apply(&mut self, message: Message) {
        match message {
            Message::Choke => self.choked = true,
            Message::Unchoke => self.choked = false,
            Message::Bitfield(bits) => self.bitfield = bits,
            Message::Have(index) => {
                if let Some(byte) = self.bitfield.get_mut(index as usize / 8) {
                    *byte |= 0x80 >> (index % 8);
                }
            }
            _ => {}
        }
    }

    async fn next(&mut self) -> Result<Message> {
        timeout(MESSAGE_TIMEOUT, self.conn.recv()).await?
    }

    async fn fetch_piece(&mut self, index: u32, length: u32) -> Result<Vec<u8>> {
        let blocks: Vec<(u32, u32)> = block_ranges(length).collect();
        let mut received = vec![false; blocks.len()];
        let mut data = vec![0; length as usize];
        let (mut requested, mut outstanding, mut remaining) = (0, 0, blocks.len());

        while remaining > 0 {
            let batch: Vec<Message> = blocks[requested..]
                .iter()
                .take(PIPELINE_DEPTH - outstanding)
                .map(|&(begin, length)| Message::Request {
                    index,
                    begin,
                    length,
                })
                .collect();
            if !batch.is_empty() {
                requested += batch.len();
                outstanding += batch.len();
                self.conn.send_all(batch).await?;
            }

            match self.next().await? {
                Message::Piece {
                    index: got,
                    begin,
                    block,
                } if got == index => {
                    let slot = (begin / BLOCK_SIZE) as usize;
                    let expected = slot < requested
                        && !received[slot]
                        && blocks[slot] == (begin, block.len() as u32);
                    if expected {
                        let start = begin as usize;
                        data[start..start + block.len()].copy_from_slice(&block);
                        received[slot] = true;
                        outstanding -= 1;
                        remaining -= 1;
                    }
                }
                Message::Choke => {
                    self.choked = true;
                    return Err(Error::Choked);
                }
                other => self.apply(other),
            }
        }
        Ok(data)
    }
}

fn block_ranges(length: u32) -> impl Iterator<Item = (u32, u32)> {
    (0..length)
        .step_by(BLOCK_SIZE as usize)
        .map(move |begin| (begin, BLOCK_SIZE.min(length - begin)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::generate_peer_id;

    #[test]
    fn splits_pieces_into_blocks() {
        assert_eq!(
            block_ranges(40_000).collect::<Vec<_>>(),
            vec![(0, 16_384), (16_384, 16_384), (32_768, 7_232)]
        );
        assert_eq!(block_ranges(16_384).count(), 1);
        assert_eq!(block_ranges(0).count(), 0);
    }

    #[test]
    fn queue_hands_out_available_pieces_once() {
        let mut queue = PieceQueue::new(4);
        assert_eq!(queue.take(|i| i >= 2), Some(2));
        assert_eq!(queue.take(|i| i >= 2), Some(3));
        assert_eq!(queue.take(|i| i >= 2), None);

        queue.put_back(3);
        assert_eq!(queue.take(|_| true), Some(0));
        assert_eq!(queue.take(|i| i == 3), Some(3));

        (0..3).for_each(|_| queue.complete());
        assert!(!queue.is_done());
        queue.complete();
        assert!(queue.is_done());
    }

    async fn session_pair() -> (
        PeerSession<tokio::io::DuplexStream>,
        Connection<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(256 * 1024);
        let remote = tokio::spawn(Connection::handshake(server, [7; 20], generate_peer_id()));
        let conn = Connection::handshake(client, [7; 20], generate_peer_id())
            .await
            .unwrap();
        (PeerSession::new(conn, 20), remote.await.unwrap().unwrap())
    }

    #[tokio::test]
    async fn tracks_bitfield_and_have_messages() {
        let (mut session, _remote) = session_pair().await;
        assert!(!session.has(0));
        session.apply(Message::Bitfield(vec![0b1000_0001, 0, 0]));
        session.apply(Message::Have(17));
        session.apply(Message::Have(500));
        assert!(session.has(0) && session.has(7) && session.has(17));
        assert!(!session.has(1) && !session.has(500));

        session.apply(Message::Unchoke);
        assert!(!session.choked);
        session.apply(Message::Choke);
        assert!(session.choked);
    }

    #[tokio::test]
    async fn fetches_piece_with_out_of_order_and_stray_blocks() {
        let (mut session, mut remote) = session_pair().await;
        let piece: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let expected = piece.clone();

        let seeder = tokio::spawn(async move {
            let mut requests = Vec::new();
            while requests.len() < 3 {
                if let Message::Request { begin, length, .. } = remote.recv().await.unwrap() {
                    requests.push((begin, length));
                }
            }
            remote
                .send(Message::Piece {
                    index: 9,
                    begin: 0,
                    block: vec![0xFF; 10],
                })
                .await
                .unwrap();
            for &(begin, length) in requests.iter().rev() {
                let block = piece[begin as usize..(begin + length) as usize].to_vec();
                remote
                    .send(Message::Piece {
                        index: 1,
                        begin,
                        block,
                    })
                    .await
                    .unwrap();
            }
            remote
        });

        assert_eq!(session.fetch_piece(1, 40_000).await.unwrap(), expected);
        seeder.await.unwrap();
    }

    #[tokio::test]
    async fn choke_aborts_piece_fetch() {
        let (mut session, mut remote) = session_pair().await;
        session.choked = false;
        let seeder = tokio::spawn(async move {
            remote.recv().await.unwrap();
            remote.send(Message::Choke).await.unwrap();
            remote
        });
        assert!(matches!(
            session.fetch_piece(0, 100).await,
            Err(Error::Choked)
        ));
        assert!(session.choked);
        seeder.await.unwrap();
    }
}
