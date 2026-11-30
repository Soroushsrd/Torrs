use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use data_encoding::HEXLOWER;
use indicatif::ProgressBar;
use url::Url;

use crate::download::Downloader;
use crate::error::{Error, Result};
use crate::magnet::Magnet;
use crate::peer::{PeerId, generate_peer_id};
use crate::storage::Storage;
use crate::torrent::{Hash, Torrent};
use crate::tracker::{Announce, discover_peers};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Where to obtain a torrent from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    Url(Url),
    Magnet(Magnet),
}

impl FromStr for Source {
    type Err = Error;

    /// Parses `magnet:` links and `http(s)` URLs; anything else is treated as a file path.
    fn from_str(s: &str) -> Result<Self> {
        if s.starts_with("magnet:") {
            return s.parse().map(Self::Magnet);
        }
        match Url::parse(s) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(Self::Url(url)),
            _ => Ok(Self::File(PathBuf::from(s))),
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "{}", path.display()),
            Self::Url(url) => write!(f, "{url}"),
            Self::Magnet(magnet) => match &magnet.name {
                Some(name) => write!(f, "{name}"),
                None => write!(f, "magnet {}", HEXLOWER.encode(&magnet.info_hash)),
            },
        }
    }
}

/// Resolves sources into torrents and downloads them.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    peer_id: PeerId,
}

impl Client {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent(concat!(
                env!("CARGO_PKG_NAME"),
                "/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()?;
        Ok(Self {
            http,
            peer_id: generate_peer_id(),
        })
    }

    /// Loads the torrent behind `source`, along with any peers already found while doing so.
    pub async fn resolve(&self, source: &Source) -> Result<(Torrent, Vec<SocketAddr>)> {
        match source {
            Source::File(path) => {
                let raw = tokio::fs::read(path).await?;
                Ok((Torrent::from_bytes(&raw)?, Vec::new()))
            }
            Source::Url(url) => {
                let raw = self
                    .http
                    .get(url.clone())
                    .send()
                    .await?
                    .error_for_status()?
                    .bytes()
                    .await?;
                Ok((Torrent::from_bytes(&raw)?, Vec::new()))
            }
            Source::Magnet(magnet) => {
                let peers = self.peers(&magnet.trackers, magnet.info_hash, 1).await;
                if peers.is_empty() {
                    return Err(Error::NoPeers);
                }
                let torrent = magnet.fetch_torrent(&peers, self.peer_id).await?;
                Ok((torrent, peers))
            }
        }
    }

    /// Downloads `torrent` into `output`, creating its files there.
    pub async fn download(
        &self,
        torrent: &Torrent,
        peers: Vec<SocketAddr>,
        output: &Path,
        progress: &ProgressBar,
    ) -> Result<()> {
        let storage = Storage::create(output, torrent).await?;
        let discover = || self.peers(&torrent.trackers, torrent.info_hash, torrent.total_length);
        Downloader::new(torrent, self.peer_id)
            .run(&storage, peers, discover, progress)
            .await
    }

    async fn peers(&self, trackers: &[String], info_hash: Hash, left: u64) -> Vec<SocketAddr> {
        let request = Announce {
            info_hash,
            peer_id: self.peer_id,
            left,
        };
        discover_peers(&self.http, trackers, &request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_sources() {
        assert!(matches!(
            "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056".parse(),
            Ok(Source::Magnet(_))
        ));
        assert!(matches!(
            "https://example.com/a.torrent".parse(),
            Ok(Source::Url(_))
        ));
        assert_eq!(
            "./dir/a.torrent".parse::<Source>().unwrap(),
            Source::File(PathBuf::from("./dir/a.torrent"))
        );
        assert_eq!(
            "C:\\files\\a.torrent".parse::<Source>().unwrap(),
            Source::File(PathBuf::from("C:\\files\\a.torrent"))
        );
        assert!("magnet:?dn=no-hash".parse::<Source>().is_err());
    }

    #[test]
    fn displays_magnets_by_name_or_hash() {
        let named: Source = "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056&dn=Linux"
            .parse()
            .unwrap();
        assert_eq!(named.to_string(), "Linux");
        let unnamed: Source = "magnet:?xt=urn:btih:C9E15763F722F23E98A29DECDFAE341B98D53056"
            .parse()
            .unwrap();
        assert_eq!(
            unnamed.to_string(),
            "magnet c9e15763f722f23e98a29decdfae341b98d53056"
        );
    }

    #[tokio::test]
    async fn resolves_missing_file_to_io_error() {
        let client = Client::new().unwrap();
        let source = Source::File(PathBuf::from("/definitely/not/here.torrent"));
        assert!(matches!(client.resolve(&source).await, Err(Error::Io(_))));
    }
}
