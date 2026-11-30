use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use indicatif::ProgressBar;
use serde::Serialize;
use sha1::{Digest, Sha1};
use tokio::net::{TcpListener, TcpStream};
use torrent::download::Downloader;
use torrent::peer::{Connection, Message, generate_peer_id};
use torrent::storage::Storage;
use torrent::{Client, Error, Source, Torrent};

const PIECE_LENGTH: usize = 20_000;

#[derive(Serialize)]
struct FileSpec {
    length: usize,
    path: Vec<String>,
}

#[derive(Serialize)]
struct InfoSpec {
    files: Vec<FileSpec>,
    name: String,
    #[serde(rename = "piece length")]
    piece_length: usize,
    #[serde(with = "serde_bytes")]
    pieces: Vec<u8>,
}

struct Fixture {
    torrent: Torrent,
    info: Vec<u8>,
    data: Arc<Vec<u8>>,
    files: Vec<(&'static str, std::ops::Range<usize>)>,
}

fn fixture() -> Fixture {
    let data: Vec<u8> = (0..70_000u32).map(|i| (i * 7 % 256) as u8).collect();
    let files = vec![
        ("a.bin", 0..25_000),
        ("nested/b.bin", 25_000..25_000),
        ("nested/c.bin", 25_000..70_000),
    ];
    let info = InfoSpec {
        files: files
            .iter()
            .map(|(path, range)| FileSpec {
                length: range.len(),
                path: path.split('/').map(String::from).collect(),
            })
            .collect(),
        name: "fixture".into(),
        piece_length: PIECE_LENGTH,
        pieces: data
            .chunks(PIECE_LENGTH)
            .flat_map(|piece| Sha1::digest(piece).to_vec())
            .collect(),
    };
    let info = serde_bencode::to_bytes(&info).unwrap();
    Fixture {
        torrent: Torrent::from_info(&info, []).unwrap(),
        info,
        data: Arc::new(data),
        files,
    }
}

impl Fixture {
    fn assert_downloaded(&self, root: &std::path::Path) {
        for (path, range) in &self.files {
            let written = std::fs::read(root.join("fixture").join(path)).unwrap();
            assert_eq!(written, self.data[range.clone()], "{path}");
        }
    }
}

async fn spawn_seeder(fixture: &Fixture, corrupt: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let info_hash = fixture.torrent.info_hash;
    let pieces = fixture.torrent.num_pieces();
    let data = Arc::clone(&fixture.data);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(seed(stream, info_hash, pieces, Arc::clone(&data), corrupt));
        }
    });
    addr
}

async fn seed(
    stream: TcpStream,
    info_hash: [u8; 20],
    pieces: u32,
    data: Arc<Vec<u8>>,
    corrupt: bool,
) -> torrent::Result<()> {
    let mut conn = Connection::handshake(stream, info_hash, generate_peer_id()).await?;
    conn.send(Message::Bitfield(vec![0xFF; pieces.div_ceil(8) as usize]))
        .await?;
    loop {
        match conn.recv().await? {
            Message::Interested => conn.send(Message::Unchoke).await?,
            Message::Request {
                index,
                begin,
                length,
            } => {
                let start = index as usize * PIECE_LENGTH + begin as usize;
                let mut block = data[start..start + length as usize].to_vec();
                if corrupt {
                    block[0] ^= 0xFF;
                }
                conn.send(Message::Piece {
                    index,
                    begin,
                    block,
                })
                .await?;
            }
            _ => {}
        }
    }
}

async fn run(
    fixture: &Fixture,
    peers: Vec<SocketAddr>,
    rounds: usize,
) -> (tempfile::TempDir, torrent::Result<()>) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::create(dir.path(), &fixture.torrent).await.unwrap();
    let result = Downloader::new(&fixture.torrent, generate_peer_id())
        .retry(rounds, Duration::ZERO)
        .run(
            &storage,
            peers,
            || async { Vec::new() },
            &ProgressBar::hidden(),
        )
        .await;
    (dir, result)
}

#[tokio::test]
async fn downloads_multi_file_torrent() {
    let fixture = fixture();
    let seeder = spawn_seeder(&fixture, false).await;
    let (dir, result) = run(&fixture, vec![seeder], 1).await;
    result.unwrap();
    fixture.assert_downloaded(dir.path());
}

#[tokio::test]
async fn recovers_from_corrupt_peer() {
    let fixture = fixture();
    let bad = spawn_seeder(&fixture, true).await;
    let good = spawn_seeder(&fixture, false).await;
    let (dir, result) = run(&fixture, vec![bad, good], 2).await;
    result.unwrap();
    fixture.assert_downloaded(dir.path());
}

#[tokio::test]
async fn reports_missing_pieces_when_every_peer_is_corrupt() {
    let fixture = fixture();
    let bad = spawn_seeder(&fixture, true).await;
    let (_dir, result) = run(&fixture, vec![bad], 1).await;
    assert!(matches!(result, Err(Error::Incomplete(4))), "{result:?}");
}

#[tokio::test]
async fn reports_no_peers() {
    let fixture = fixture();
    let (_dir, result) = run(&fixture, Vec::new(), 2).await;
    assert!(matches!(result, Err(Error::NoPeers)), "{result:?}");
}

#[tokio::test]
async fn client_downloads_torrent_file() {
    let fixture = fixture();
    let seeder = spawn_seeder(&fixture, false).await;
    let dir = tempfile::tempdir().unwrap();

    let mut raw = b"d4:info".to_vec();
    raw.extend_from_slice(&fixture.info);
    raw.push(b'e');
    let torrent_path = dir.path().join("fixture.torrent");
    std::fs::write(&torrent_path, raw).unwrap();

    let client = Client::new().unwrap();
    let source: Source = torrent_path.to_str().unwrap().parse().unwrap();
    let (torrent, peers) = client.resolve(&source).await.unwrap();
    assert_eq!(torrent.info_hash, fixture.torrent.info_hash);
    assert!(peers.is_empty());

    let output = dir.path().join("out");
    client
        .download(&torrent, vec![seeder], &output, &ProgressBar::hidden())
        .await
        .unwrap();
    fixture.assert_downloaded(&output);
}
