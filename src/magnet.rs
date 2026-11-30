use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use data_encoding::{BASE32, HEXLOWER_PERMISSIVE};
use futures::{StreamExt, future, stream};
use log::debug;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;
use url::Url;

use crate::bencode;
use crate::error::{Error, Result};
use crate::peer::{Connection, Message, PeerId};
use crate::torrent::{Hash, Torrent};

const METADATA_BLOCK: usize = 16 * 1024;
const MAX_METADATA_SIZE: usize = 16 * 1024 * 1024;
const LOCAL_METADATA_ID: u8 = 1;
const EXTENDED_HANDSHAKE_ID: u8 = 0;
const MSG_REQUEST: i64 = 0;
const MSG_DATA: i64 = 1;
const MSG_REJECT: i64 = 2;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_FETCHES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Magnet {
    pub info_hash: Hash,
    pub name: Option<String>,
    pub trackers: Vec<String>,
}

impl FromStr for Magnet {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let url = Url::parse(s).map_err(|e| Error::InvalidMagnet(e.to_string()))?;
        if url.scheme() != "magnet" {
            return Err(Error::InvalidMagnet("not a magnet: URI".into()));
        }

        let mut info_hash = None;
        let mut name = None;
        let mut trackers = Vec::new();
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" => {
                    if let Some(hash) = value.strip_prefix("urn:btih:") {
                        info_hash = Some(parse_info_hash(hash)?);
                    }
                }
                "dn" => name = Some(value.into_owned()),
                "tr" => trackers.push(value.into_owned()),
                _ => {}
            }
        }

        Ok(Self {
            info_hash: info_hash
                .ok_or_else(|| Error::InvalidMagnet("missing urn:btih info hash".into()))?,
            name,
            trackers,
        })
    }
}

fn parse_info_hash(encoded: &str) -> Result<Hash> {
    let decoded = match encoded.len() {
        40 => HEXLOWER_PERMISSIVE.decode(encoded.as_bytes()),
        32 => BASE32.decode(encoded.to_ascii_uppercase().as_bytes()),
        len => return Err(Error::InvalidMagnet(format!("info hash has length {len}"))),
    };
    decoded
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| Error::InvalidMagnet(format!("malformed info hash {encoded:?}")))
}

impl Magnet {
    /// Downloads the info dictionary from the first of `peers` that serves it (BEP 9)
    /// and combines it with the magnet's trackers.
    pub async fn fetch_torrent(&self, peers: &[SocketAddr], peer_id: PeerId) -> Result<Torrent> {
        let info_hash = self.info_hash;
        let info = stream::iter(peers.iter().copied())
            .map(|addr| async move {
                let attempt = async {
                    let conn = Connection::connect(addr, info_hash, peer_id).await?;
                    download_metadata(conn, info_hash).await
                };
                let result = match timeout(FETCH_TIMEOUT, attempt).await {
                    Ok(result) => result,
                    Err(elapsed) => Err(elapsed.into()),
                };
                result
                    .inspect_err(|e| debug!("metadata from {addr}: {e}"))
                    .ok()
            })
            .buffer_unordered(MAX_CONCURRENT_FETCHES)
            .filter_map(future::ready)
            .next()
            .await
            .ok_or(Error::MetadataUnavailable)?;
        Torrent::from_info(&info, self.trackers.clone())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ExtendedHandshake {
    #[serde(default)]
    m: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata_size: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MetadataMessage {
    msg_type: i64,
    piece: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_size: Option<i64>,
}

async fn download_metadata<S>(mut conn: Connection<S>, info_hash: Hash) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !conn.remote.supports_extensions() {
        return Err(Error::Protocol("peer does not support extensions".into()));
    }

    let ours = ExtendedHandshake {
        m: BTreeMap::from([("ut_metadata".to_owned(), i64::from(LOCAL_METADATA_ID))]),
        metadata_size: None,
    };
    conn.send(Message::Extended {
        id: EXTENDED_HANDSHAKE_ID,
        payload: serde_bencode::to_bytes(&ours)?,
    })
    .await?;

    let theirs: ExtendedHandshake =
        serde_bencode::from_bytes(&recv_extended(&mut conn, EXTENDED_HANDSHAKE_ID).await?)?;
    let remote_id = theirs
        .m
        .get("ut_metadata")
        .and_then(|&id| u8::try_from(id).ok())
        .filter(|&id| id != 0)
        .ok_or_else(|| Error::Protocol("peer does not support ut_metadata".into()))?;
    let size = theirs
        .metadata_size
        .and_then(|size| usize::try_from(size).ok())
        .filter(|&size| size > 0 && size <= MAX_METADATA_SIZE)
        .ok_or_else(|| Error::Protocol("peer sent an invalid metadata size".into()))?;

    let mut metadata = Vec::with_capacity(size);
    for piece in 0..size.div_ceil(METADATA_BLOCK) {
        let request = MetadataMessage {
            msg_type: MSG_REQUEST,
            piece: piece as i64,
            total_size: None,
        };
        conn.send(Message::Extended {
            id: remote_id,
            payload: serde_bencode::to_bytes(&request)?,
        })
        .await?;

        let payload = recv_extended(&mut conn, LOCAL_METADATA_ID).await?;
        let header_len = bencode::value_len(&payload)
            .ok_or_else(|| Error::Protocol("malformed metadata message".into()))?;
        let header: MetadataMessage = serde_bencode::from_bytes(&payload[..header_len])?;
        match header.msg_type {
            MSG_DATA if header.piece == piece as i64 => {}
            MSG_REJECT => return Err(Error::Protocol("peer rejected metadata request".into())),
            _ => return Err(Error::Protocol("unexpected metadata message".into())),
        }

        let block = &payload[header_len..];
        let expected = METADATA_BLOCK.min(size - piece * METADATA_BLOCK);
        if block.len() != expected {
            return Err(Error::Protocol("metadata block has the wrong size".into()));
        }
        metadata.extend_from_slice(block);
    }

    if Sha1::digest(&metadata).as_slice() != info_hash {
        return Err(Error::Protocol(
            "metadata does not match the info hash".into(),
        ));
    }
    Ok(metadata)
}

async fn recv_extended<S>(conn: &mut Connection<S>, wanted: u8) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        if let Message::Extended { id, payload } = conn.recv().await?
            && id == wanted
        {
            return Ok(payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::generate_peer_id;

    const HASH_HEX: &str = "c9e15763f722f23e98a29decdfae341b98d53056";

    #[test]
    fn parses_hex_magnet() {
        let magnet: Magnet = format!(
            "magnet:?xt=urn:btih:{}&dn=Some+Name&tr=udp%3A%2F%2Ft.example%3A6969&tr=http%3A%2F%2Fa.example%2Fannounce",
            HASH_HEX.to_uppercase()
        )
        .parse()
        .unwrap();
        assert_eq!(
            magnet.info_hash.to_vec(),
            HEXLOWER_PERMISSIVE.decode(HASH_HEX.as_bytes()).unwrap()
        );
        assert_eq!(magnet.name.as_deref(), Some("Some Name"));
        assert_eq!(
            magnet.trackers,
            vec!["udp://t.example:6969", "http://a.example/announce"]
        );
    }

    #[test]
    fn parses_base32_magnet() {
        let hash = [0x5A; 20];
        let encoded = BASE32.encode(&hash).to_lowercase();
        let magnet: Magnet = format!("magnet:?xt=urn:btih:{encoded}").parse().unwrap();
        assert_eq!(magnet.info_hash, hash);
        assert!(magnet.trackers.is_empty());
    }

    #[test]
    fn rejects_invalid_magnets() {
        for input in [
            "http://example.com",
            "magnet:?dn=missing-hash",
            "magnet:?xt=urn:btih:abc",
            "magnet:?xt=urn:btih:zz15763f722f23e98a29decdfae341b98d53056",
        ] {
            assert!(
                matches!(input.parse::<Magnet>(), Err(Error::InvalidMagnet(_))),
                "{input}"
            );
        }
    }

    async fn serve_metadata<S>(mut conn: Connection<S>, metadata: Vec<u8>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let handshake = ExtendedHandshake {
            m: BTreeMap::from([("ut_metadata".to_owned(), 3)]),
            metadata_size: Some(metadata.len() as i64),
        };
        conn.send_all([
            Message::Bitfield(vec![0xFF]),
            Message::Extended {
                id: 0,
                payload: serde_bencode::to_bytes(&handshake).unwrap(),
            },
        ])
        .await
        .unwrap();

        while let Ok(message) = conn.recv().await {
            let Message::Extended { id: 3, payload } = message else {
                continue;
            };
            let request: MetadataMessage = serde_bencode::from_bytes(&payload).unwrap();
            let start = request.piece as usize * METADATA_BLOCK;
            let end = (start + METADATA_BLOCK).min(metadata.len());
            let header = MetadataMessage {
                msg_type: MSG_DATA,
                piece: request.piece,
                total_size: Some(metadata.len() as i64),
            };
            let mut payload = serde_bencode::to_bytes(&header).unwrap();
            payload.extend_from_slice(&metadata[start..end]);
            conn.send(Message::Extended {
                id: LOCAL_METADATA_ID,
                payload,
            })
            .await
            .unwrap();
        }
    }

    async fn fetch_from_fake_peer(metadata: Vec<u8>, info_hash: Hash) -> Result<Vec<u8>> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let seeder = tokio::spawn(async move {
            let conn = Connection::handshake(server, info_hash, generate_peer_id())
                .await
                .unwrap();
            serve_metadata(conn, metadata).await;
        });
        let conn = Connection::handshake(client, info_hash, generate_peer_id()).await?;
        let result = download_metadata(conn, info_hash).await;
        seeder.abort();
        result
    }

    #[tokio::test]
    async fn downloads_multi_block_metadata() {
        let metadata: Vec<u8> = (0..40_000u32).map(|i| i as u8).collect();
        let info_hash = Sha1::digest(&metadata).into();
        let fetched = fetch_from_fake_peer(metadata.clone(), info_hash)
            .await
            .unwrap();
        assert_eq!(fetched, metadata);
    }

    #[tokio::test]
    async fn rejects_metadata_with_wrong_hash() {
        let result = fetch_from_fake_peer(vec![1; 100], [0; 20]).await;
        assert!(matches!(result, Err(Error::Protocol(_))));
    }
}
