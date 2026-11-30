use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("bencode error: {0}")]
    Bencode(#[from] serde_bencode::Error),

    #[error("operation timed out")]
    Timeout(#[from] tokio::time::error::Elapsed),

    #[error("invalid torrent: {0}")]
    InvalidTorrent(String),

    #[error("invalid magnet link: {0}")]
    InvalidMagnet(String),

    #[error("tracker error: {0}")]
    Tracker(String),

    #[error("peer protocol error: {0}")]
    Protocol(String),

    #[error("peer choked the connection")]
    Choked,

    #[error("piece {0} failed hash verification")]
    HashMismatch(u32),

    #[error("no peers found")]
    NoPeers,

    #[error("could not fetch torrent metadata from any peer")]
    MetadataUnavailable,

    #[error("download incomplete: {0} pieces missing")]
    Incomplete(u32),
}

pub type Result<T> = std::result::Result<T, Error>;
