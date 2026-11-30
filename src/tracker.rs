use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use bytes::{Buf, BufMut};
use futures::future::join_all;
use log::debug;
use percent_encoding::{NON_ALPHANUMERIC, percent_encode};
use serde::Deserialize;
use serde_bencode::value::Value;
use serde_bytes::ByteBuf;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use url::Url;

use crate::error::{Error, Result};
use crate::peer::PeerId;
use crate::torrent::Hash;

pub const LISTEN_PORT: u16 = 6881;

const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(30);
const UDP_TIMEOUT: Duration = Duration::from_secs(4);
const UDP_ATTEMPTS: usize = 3;
const UDP_PROTOCOL_ID: u64 = 0x0417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;
const EVENT_STARTED: u32 = 2;

#[derive(Debug, Clone, Copy)]
pub struct Announce {
    pub info_hash: Hash,
    pub peer_id: PeerId,
    pub left: u64,
}

/// Announces to every tracker concurrently and returns the de-duplicated union of their peers.
/// Failing trackers are logged and skipped.
pub async fn discover_peers(
    http: &reqwest::Client,
    trackers: &[String],
    request: &Announce,
) -> Vec<SocketAddr> {
    let responses = join_all(trackers.iter().map(|tracker| async move {
        let result = match timeout(ANNOUNCE_TIMEOUT, announce(http, tracker, request)).await {
            Ok(result) => result,
            Err(elapsed) => Err(elapsed.into()),
        };
        result
            .inspect(|peers| debug!("{tracker}: {} peers", peers.len()))
            .inspect_err(|e| debug!("{tracker}: {e}"))
            .unwrap_or_default()
    }))
    .await;

    let mut seen = HashSet::new();
    responses
        .into_iter()
        .flatten()
        .filter(|addr| seen.insert(*addr))
        .collect()
}

/// Announces to a single HTTP(S) or UDP tracker.
pub async fn announce(
    http: &reqwest::Client,
    tracker: &str,
    request: &Announce,
) -> Result<Vec<SocketAddr>> {
    let url = Url::parse(tracker).map_err(|e| Error::Tracker(format!("{tracker}: {e}")))?;
    match url.scheme() {
        "http" | "https" => {
            let body = http
                .get(http_announce_url(url, request))
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            parse_http_response(&body)
        }
        "udp" => announce_udp(&url, request).await,
        scheme => Err(Error::Tracker(format!(
            "unsupported tracker scheme {scheme:?}"
        ))),
    }
}

fn http_announce_url(mut url: Url, request: &Announce) -> Url {
    let params = format!(
        "info_hash={}&peer_id={}&port={LISTEN_PORT}&uploaded=0&downloaded=0&left={}&compact=1&event=started",
        percent_encode(&request.info_hash, NON_ALPHANUMERIC),
        percent_encode(&request.peer_id, NON_ALPHANUMERIC),
        request.left,
    );
    let query = match url.query() {
        Some(existing) if !existing.is_empty() => format!("{existing}&{params}"),
        _ => params,
    };
    url.set_query(Some(&query));
    url
}

#[derive(Deserialize)]
struct HttpResponse {
    #[serde(rename = "failure reason")]
    failure_reason: Option<String>,
    peers: Option<Value>,
    peers6: Option<ByteBuf>,
}

fn parse_http_response(body: &[u8]) -> Result<Vec<SocketAddr>> {
    let response: HttpResponse = serde_bencode::from_bytes(body)?;
    if let Some(reason) = response.failure_reason {
        return Err(Error::Tracker(reason));
    }
    let v4 = match response.peers {
        Some(Value::Bytes(compact)) => compact_v4(&compact),
        Some(Value::List(peers)) => peers.iter().filter_map(dict_peer).collect(),
        _ => Vec::new(),
    };
    let v6 = response
        .peers6
        .map(|compact| compact_v6(&compact))
        .unwrap_or_default();
    Ok(v4.into_iter().chain(v6).collect())
}

fn dict_peer(value: &Value) -> Option<SocketAddr> {
    let Value::Dict(dict) = value else {
        return None;
    };
    let (Value::Bytes(ip), Value::Int(port)) = (dict.get(&b"ip"[..])?, dict.get(&b"port"[..])?)
    else {
        return None;
    };
    let ip = std::str::from_utf8(ip).ok()?.parse().ok()?;
    let port = u16::try_from(*port).ok().filter(|&p| p != 0)?;
    Some(SocketAddr::new(ip, port))
}

fn compact_v4(bytes: &[u8]) -> Vec<SocketAddr> {
    bytes
        .as_chunks::<6>()
        .0
        .iter()
        .map(|&[a, b, c, d, p0, p1]| {
            SocketAddr::from((Ipv4Addr::new(a, b, c, d), u16::from_be_bytes([p0, p1])))
        })
        .filter(|addr| addr.port() != 0)
        .collect()
}

fn compact_v6(bytes: &[u8]) -> Vec<SocketAddr> {
    bytes
        .as_chunks::<18>()
        .0
        .iter()
        .map(|chunk| {
            let (ip, port) = chunk.split_at(16);
            let ip = Ipv6Addr::from(<[u8; 16]>::try_from(ip).expect("16 bytes"));
            SocketAddr::from((ip, u16::from_be_bytes([port[0], port[1]])))
        })
        .filter(|addr| addr.port() != 0)
        .collect()
}

async fn announce_udp(url: &Url, request: &Announce) -> Result<Vec<SocketAddr>> {
    let host = url
        .host_str()
        .ok_or_else(|| Error::Tracker(format!("{url}: missing host")))?;
    let port = url
        .port()
        .ok_or_else(|| Error::Tracker(format!("{url}: missing port")))?;
    let addr = tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| Error::Tracker(format!("{url}: host did not resolve")))?;

    let local: SocketAddr = if addr.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(addr).await?;

    let transaction_id = rand::random();
    let response = udp_exchange(&socket, &connect_request(transaction_id)).await?;
    let connection_id = parse_connect_response(&response, transaction_id)?;

    let transaction_id = rand::random();
    let packet = announce_request(connection_id, transaction_id, request);
    let response = udp_exchange(&socket, &packet).await?;
    parse_announce_response(&response, transaction_id, addr.is_ipv6())
}

async fn udp_exchange(socket: &UdpSocket, packet: &[u8]) -> Result<Vec<u8>> {
    let mut buf = vec![0; 64 * 1024];
    for _ in 0..UDP_ATTEMPTS {
        socket.send(packet).await?;
        if let Ok(received) = timeout(UDP_TIMEOUT, socket.recv(&mut buf)).await {
            buf.truncate(received?);
            return Ok(buf);
        }
    }
    Err(Error::Tracker("UDP tracker did not respond".into()))
}

fn connect_request(transaction_id: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16);
    packet.put_u64(UDP_PROTOCOL_ID);
    packet.put_u32(ACTION_CONNECT);
    packet.put_u32(transaction_id);
    packet
}

fn announce_request(connection_id: u64, transaction_id: u32, request: &Announce) -> Vec<u8> {
    let mut packet = Vec::with_capacity(98);
    packet.put_u64(connection_id);
    packet.put_u32(ACTION_ANNOUNCE);
    packet.put_u32(transaction_id);
    packet.put_slice(&request.info_hash);
    packet.put_slice(&request.peer_id);
    packet.put_u64(0);
    packet.put_u64(request.left);
    packet.put_u64(0);
    packet.put_u32(EVENT_STARTED);
    packet.put_u32(0);
    packet.put_u32(rand::random());
    packet.put_i32(-1);
    packet.put_u16(LISTEN_PORT);
    packet
}

fn udp_body(mut response: &[u8], action: u32, transaction_id: u32) -> Result<&[u8]> {
    if response.len() < 8 {
        return Err(Error::Tracker("UDP response too short".into()));
    }
    let (got_action, got_transaction) = (response.get_u32(), response.get_u32());
    if got_transaction != transaction_id {
        return Err(Error::Tracker("UDP transaction id mismatch".into()));
    }
    match got_action {
        ACTION_ERROR => Err(Error::Tracker(
            String::from_utf8_lossy(response).into_owned(),
        )),
        a if a == action => Ok(response),
        other => Err(Error::Tracker(format!("unexpected UDP action {other}"))),
    }
}

fn parse_connect_response(response: &[u8], transaction_id: u32) -> Result<u64> {
    let mut body = udp_body(response, ACTION_CONNECT, transaction_id)?;
    if body.len() < 8 {
        return Err(Error::Tracker("UDP connect response too short".into()));
    }
    Ok(body.get_u64())
}

fn parse_announce_response(
    response: &[u8],
    transaction_id: u32,
    ipv6: bool,
) -> Result<Vec<SocketAddr>> {
    let body = udp_body(response, ACTION_ANNOUNCE, transaction_id)?;
    let peers = body
        .get(12..)
        .ok_or_else(|| Error::Tracker("UDP announce response too short".into()))?;
    Ok(if ipv6 {
        compact_v6(peers)
    } else {
        compact_v4(peers)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Announce {
        Announce {
            info_hash: [0xAB; 20],
            peer_id: *b"-TR0100-abcdefghijkl",
            left: 1234,
        }
    }

    #[test]
    fn builds_http_announce_url() {
        let url = http_announce_url(Url::parse("http://t.example/announce").unwrap(), &request());
        let query = url.query().unwrap();
        assert!(query.starts_with(&format!("info_hash={}", "%AB".repeat(20))));
        assert!(query.contains("peer_id=%2DTR0100%2Dabcdefghijkl"));
        assert!(query.contains("left=1234"));
        assert!(query.contains("compact=1"));
    }

    #[test]
    fn keeps_existing_query_parameters() {
        let url = http_announce_url(
            Url::parse("https://t.example/announce?passkey=secret").unwrap(),
            &request(),
        );
        assert!(
            url.query()
                .unwrap()
                .starts_with("passkey=secret&info_hash=")
        );
    }

    #[test]
    fn parses_compact_http_response() {
        let mut body = b"d8:intervali1800e5:peers12:".to_vec();
        body.extend([127, 0, 0, 1, 0x1A, 0xE1, 10, 0, 0, 2, 0, 0]);
        body.extend(b"6:peers618:");
        body.extend(Ipv6Addr::LOCALHOST.octets());
        body.extend([0, 80]);
        body.push(b'e');

        assert_eq!(
            parse_http_response(&body).unwrap(),
            vec![
                "127.0.0.1:6881".parse().unwrap(),
                "[::1]:80".parse().unwrap()
            ]
        );
    }

    #[test]
    fn parses_dictionary_http_response() {
        let body = b"d5:peersld2:ip8:10.0.0.17:peer id20:xxxxxxxxxxxxxxxxxxxx4:porti51413eed2:ip3:bad4:porti1eeee";
        assert_eq!(
            parse_http_response(body).unwrap(),
            vec!["10.0.0.1:51413".parse().unwrap()]
        );
    }

    #[test]
    fn surfaces_http_failure_reason() {
        let result = parse_http_response(b"d14:failure reason12:unregisterede");
        assert!(matches!(result, Err(Error::Tracker(reason)) if reason == "unregistered"));
    }

    #[test]
    fn builds_udp_packets() {
        let connect = connect_request(7);
        assert_eq!(connect.len(), 16);
        assert_eq!(&connect[..8], &UDP_PROTOCOL_ID.to_be_bytes());
        assert_eq!(&connect[12..], &7u32.to_be_bytes());

        let announce = announce_request(42, 9, &request());
        assert_eq!(announce.len(), 98);
        assert_eq!(&announce[..8], &42u64.to_be_bytes());
        assert_eq!(&announce[8..12], &ACTION_ANNOUNCE.to_be_bytes());
        assert_eq!(&announce[16..36], &[0xAB; 20]);
        assert_eq!(&announce[64..72], &1234u64.to_be_bytes());
        assert_eq!(&announce[96..], &LISTEN_PORT.to_be_bytes());
    }

    #[test]
    fn parses_udp_responses() {
        let mut connect = Vec::new();
        connect.put_u32(ACTION_CONNECT);
        connect.put_u32(5);
        connect.put_u64(99);
        assert_eq!(parse_connect_response(&connect, 5).unwrap(), 99);
        assert!(parse_connect_response(&connect, 6).is_err());

        let mut announce = Vec::new();
        announce.put_u32(ACTION_ANNOUNCE);
        announce.put_u32(5);
        announce.extend([0; 12]);
        announce.extend([192, 168, 1, 2, 0x1A, 0xE1]);
        assert_eq!(
            parse_announce_response(&announce, 5, false).unwrap(),
            vec!["192.168.1.2:6881".parse().unwrap()]
        );

        let mut error = Vec::new();
        error.put_u32(ACTION_ERROR);
        error.put_u32(5);
        error.extend(b"torrent not found");
        let result = parse_announce_response(&error, 5, false);
        assert!(matches!(result, Err(Error::Tracker(msg)) if msg == "torrent not found"));
    }

    #[tokio::test]
    async fn rejects_unsupported_scheme() {
        let result = announce(&reqwest::Client::new(), "wss://t.example", &request()).await;
        assert!(matches!(result, Err(Error::Tracker(_))));
    }
}
