use std::net::SocketAddr;
use std::time::Duration;

use bytes::{Buf, BufMut, BytesMut};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_util::codec::{Decoder, Encoder, Framed};

use crate::error::{Error, Result};
use crate::torrent::Hash;

pub type PeerId = [u8; 20];

const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";
const HANDSHAKE_LEN: usize = 68;
const EXTENSION_BIT: u8 = 0x10;
const MAX_FRAME_LEN: usize = 2 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Generates a random Azureus-style peer id.
pub fn generate_peer_id() -> PeerId {
    use rand::Rng;
    let mut id = *b"-TR0100-000000000000";
    rand::thread_rng().fill(&mut id[8..]);
    id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: Hash,
    pub peer_id: PeerId,
}

impl Handshake {
    /// A handshake advertising support for the extension protocol (BEP 10).
    pub fn new(info_hash: Hash, peer_id: PeerId) -> Self {
        let mut reserved = [0; 8];
        reserved[5] = EXTENSION_BIT;
        Self {
            reserved,
            info_hash,
            peer_id,
        }
    }

    pub fn supports_extensions(&self) -> bool {
        self.reserved[5] & EXTENSION_BIT != 0
    }

    pub fn to_bytes(self) -> [u8; HANDSHAKE_LEN] {
        let mut out = [0; HANDSHAKE_LEN];
        out[0] = PROTOCOL.len() as u8;
        out[1..20].copy_from_slice(PROTOCOL);
        out[20..28].copy_from_slice(&self.reserved);
        out[28..48].copy_from_slice(&self.info_hash);
        out[48..68].copy_from_slice(&self.peer_id);
        out
    }

    pub fn from_bytes(buf: &[u8; HANDSHAKE_LEN]) -> Result<Self> {
        if buf[0] as usize != PROTOCOL.len() || &buf[1..20] != PROTOCOL {
            return Err(Error::Protocol("unknown handshake protocol".into()));
        }
        Ok(Self {
            reserved: buf[20..28].try_into().expect("8 bytes"),
            info_hash: buf[28..48].try_into().expect("20 bytes"),
            peer_id: buf[48..68].try_into().expect("20 bytes"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(Vec<u8>),
    Request {
        index: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        index: u32,
        begin: u32,
        block: Vec<u8>,
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
    Port(u16),
    Extended {
        id: u8,
        payload: Vec<u8>,
    },
}

impl Message {
    fn decode(mut payload: &[u8]) -> Result<Self> {
        if payload.is_empty() {
            return Ok(Self::KeepAlive);
        }
        let id = payload.get_u8();
        let expect_len = |len: usize| {
            if payload.len() == len {
                Ok(())
            } else {
                Err(Error::Protocol(format!(
                    "message {id} has payload of {} bytes, expected {len}",
                    payload.len()
                )))
            }
        };
        let message = match id {
            0 => expect_len(0).map(|_| Self::Choke)?,
            1 => expect_len(0).map(|_| Self::Unchoke)?,
            2 => expect_len(0).map(|_| Self::Interested)?,
            3 => expect_len(0).map(|_| Self::NotInterested)?,
            4 => expect_len(4).map(|_| Self::Have(payload.get_u32()))?,
            5 => Self::Bitfield(payload.to_vec()),
            6 | 8 => {
                expect_len(12)?;
                let (index, begin, length) =
                    (payload.get_u32(), payload.get_u32(), payload.get_u32());
                if id == 6 {
                    Self::Request {
                        index,
                        begin,
                        length,
                    }
                } else {
                    Self::Cancel {
                        index,
                        begin,
                        length,
                    }
                }
            }
            7 if payload.len() >= 8 => Self::Piece {
                index: payload.get_u32(),
                begin: payload.get_u32(),
                block: payload.to_vec(),
            },
            9 => expect_len(2).map(|_| Self::Port(payload.get_u16()))?,
            20 if !payload.is_empty() => Self::Extended {
                id: payload.get_u8(),
                payload: payload.to_vec(),
            },
            _ => return Err(Error::Protocol(format!("malformed message with id {id}"))),
        };
        Ok(message)
    }

    fn encode(&self, dst: &mut BytesMut) {
        let mut body = BytesMut::new();
        match self {
            Self::KeepAlive => {}
            Self::Choke => body.put_u8(0),
            Self::Unchoke => body.put_u8(1),
            Self::Interested => body.put_u8(2),
            Self::NotInterested => body.put_u8(3),
            Self::Have(index) => {
                body.put_u8(4);
                body.put_u32(*index);
            }
            Self::Bitfield(bits) => {
                body.put_u8(5);
                body.put_slice(bits);
            }
            Self::Request {
                index,
                begin,
                length,
            }
            | Self::Cancel {
                index,
                begin,
                length,
            } => {
                body.put_u8(if matches!(self, Self::Request { .. }) {
                    6
                } else {
                    8
                });
                body.put_u32(*index);
                body.put_u32(*begin);
                body.put_u32(*length);
            }
            Self::Piece {
                index,
                begin,
                block,
            } => {
                body.put_u8(7);
                body.put_u32(*index);
                body.put_u32(*begin);
                body.put_slice(block);
            }
            Self::Port(port) => {
                body.put_u8(9);
                body.put_u16(*port);
            }
            Self::Extended { id, payload } => {
                body.put_u8(20);
                body.put_u8(*id);
                body.put_slice(payload);
            }
        }
        dst.reserve(4 + body.len());
        dst.put_u32(body.len() as u32);
        dst.put_slice(&body);
    }
}

/// Length-prefixed framing for peer wire messages (BEP 3).
#[derive(Debug, Default)]
pub struct MessageCodec;

impl Decoder for MessageCodec {
    type Item = Message;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>> {
        let Some(len_bytes) = src.get(..4) else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(len_bytes.try_into().expect("4 bytes")) as usize;
        if len > MAX_FRAME_LEN {
            return Err(Error::Protocol(format!(
                "frame of {len} bytes is too large"
            )));
        }
        if src.len() < 4 + len {
            src.reserve(4 + len - src.len());
            return Ok(None);
        }
        src.advance(4);
        let frame = src.split_to(len);
        Message::decode(&frame).map(Some)
    }
}

impl Encoder<Message> for MessageCodec {
    type Error = Error;

    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<()> {
        item.encode(dst);
        Ok(())
    }
}

/// A peer connection that has completed the BitTorrent handshake.
#[derive(Debug)]
pub struct Connection<S> {
    framed: Framed<S, MessageCodec>,
    pub remote: Handshake,
}

impl Connection<TcpStream> {
    /// Connects to `addr` and performs the handshake for `info_hash`.
    pub async fn connect(addr: SocketAddr, info_hash: Hash, peer_id: PeerId) -> Result<Self> {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await??;
        Self::handshake(stream, info_hash, peer_id).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    /// Performs the handshake over an established stream and rejects peers serving another torrent.
    pub async fn handshake(mut stream: S, info_hash: Hash, peer_id: PeerId) -> Result<Self> {
        let remote = timeout(HANDSHAKE_TIMEOUT, async {
            stream
                .write_all(&Handshake::new(info_hash, peer_id).to_bytes())
                .await?;
            let mut buf = [0; HANDSHAKE_LEN];
            stream.read_exact(&mut buf).await?;
            Handshake::from_bytes(&buf)
        })
        .await??;

        if remote.info_hash != info_hash {
            return Err(Error::Protocol(
                "peer answered with a different info hash".into(),
            ));
        }
        Ok(Self {
            framed: Framed::new(stream, MessageCodec),
            remote,
        })
    }

    pub async fn send(&mut self, message: Message) -> Result<()> {
        self.framed.send(message).await
    }

    /// Queues messages and flushes them in a single write.
    pub async fn send_all(&mut self, messages: impl IntoIterator<Item = Message>) -> Result<()> {
        for message in messages {
            self.framed.feed(message).await?;
        }
        self.framed.flush().await
    }

    /// Receives the next message; cancel-safe.
    pub async fn recv(&mut self) -> Result<Message> {
        self.framed
            .next()
            .await
            .unwrap_or_else(|| Err(Error::Io(std::io::ErrorKind::UnexpectedEof.into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(message: Message) -> Vec<u8> {
        let mut buf = BytesMut::new();
        MessageCodec.encode(message.clone(), &mut buf).unwrap();
        let wire = buf.to_vec();
        assert_eq!(MessageCodec.decode(&mut buf).unwrap(), Some(message));
        assert!(buf.is_empty());
        wire
    }

    #[test]
    fn encodes_messages_per_spec() {
        assert_eq!(roundtrip(Message::KeepAlive), [0, 0, 0, 0]);
        assert_eq!(roundtrip(Message::Interested), [0, 0, 0, 1, 2]);
        assert_eq!(roundtrip(Message::Have(7)), [0, 0, 0, 5, 4, 0, 0, 0, 7]);
        assert_eq!(
            roundtrip(Message::Request {
                index: 1,
                begin: 0x4000,
                length: 0x4000
            }),
            [0, 0, 0, 13, 6, 0, 0, 0, 1, 0, 0, 0x40, 0, 0, 0, 0x40, 0]
        );
        assert_eq!(
            roundtrip(Message::Extended {
                id: 0,
                payload: b"de".to_vec()
            }),
            [0, 0, 0, 4, 20, 0, b'd', b'e']
        );
    }

    #[test]
    fn roundtrips_remaining_messages() {
        for message in [
            Message::Choke,
            Message::Unchoke,
            Message::NotInterested,
            Message::Bitfield(vec![0b1010_0000]),
            Message::Piece {
                index: 3,
                begin: 16,
                block: vec![1, 2, 3],
            },
            Message::Cancel {
                index: 1,
                begin: 2,
                length: 3,
            },
            Message::Port(6881),
        ] {
            roundtrip(message);
        }
    }

    #[test]
    fn waits_for_complete_frames() {
        let mut buf = BytesMut::from(&[0, 0, 0, 5, 4, 0][..]);
        assert_eq!(MessageCodec.decode(&mut buf).unwrap(), None);
        buf.extend_from_slice(&[0, 0, 9, 0, 0]);
        assert_eq!(
            MessageCodec.decode(&mut buf).unwrap(),
            Some(Message::Have(9))
        );
        assert_eq!(&buf[..], [0, 0]);
    }

    #[test]
    fn rejects_bad_frames() {
        let mut oversized = BytesMut::from(&u32::MAX.to_be_bytes()[..]);
        assert!(MessageCodec.decode(&mut oversized).is_err());

        let mut short_have = BytesMut::from(&[0, 0, 0, 2, 4, 0][..]);
        assert!(MessageCodec.decode(&mut short_have).is_err());

        let mut unknown = BytesMut::from(&[0, 0, 0, 1, 99][..]);
        assert!(MessageCodec.decode(&mut unknown).is_err());
    }

    #[test]
    fn handshake_roundtrip() {
        let handshake = Handshake::new([1; 20], generate_peer_id());
        let parsed = Handshake::from_bytes(&handshake.to_bytes()).unwrap();
        assert_eq!(parsed, handshake);
        assert!(parsed.supports_extensions());
        assert!(parsed.peer_id.starts_with(b"-TR0100-"));

        let mut bad = handshake.to_bytes();
        bad[1] = b'X';
        assert!(Handshake::from_bytes(&bad).is_err());
    }

    #[tokio::test]
    async fn connection_rejects_wrong_info_hash() {
        let (client, mut server) = tokio::io::duplex(1024);
        let peer = tokio::spawn(async move {
            let mut buf = [0; HANDSHAKE_LEN];
            server.read_exact(&mut buf).await.unwrap();
            let reply = Handshake::new([9; 20], [0; 20]).to_bytes();
            server.write_all(&reply).await.unwrap();
        });
        let result = Connection::handshake(client, [1; 20], [2; 20]).await;
        assert!(matches!(result, Err(Error::Protocol(_))));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn connection_exchanges_messages() {
        let (client, server) = tokio::io::duplex(1024);
        let peer = tokio::spawn(Connection::handshake(server, [1; 20], [3; 20]));
        let mut ours = Connection::handshake(client, [1; 20], [2; 20])
            .await
            .unwrap();
        let mut theirs = peer.await.unwrap().unwrap();

        assert_eq!(ours.remote.peer_id, [3; 20]);
        ours.send_all([Message::Interested, Message::Have(4)])
            .await
            .unwrap();
        assert_eq!(theirs.recv().await.unwrap(), Message::Interested);
        assert_eq!(theirs.recv().await.unwrap(), Message::Have(4));

        drop(ours);
        assert!(theirs.recv().await.is_err());
    }
}
