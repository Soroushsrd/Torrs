use std::collections::HashSet;
use std::path::PathBuf;

use serde::Deserialize;
use serde_bytes::ByteBuf;
use sha1::{Digest, Sha1};

use crate::bencode;
use crate::error::{Error, Result};

pub type Hash = [u8; 20];

const MAX_PIECE_LENGTH: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct RawTorrent {
    announce: Option<String>,
    #[serde(rename = "announce-list", default)]
    announce_list: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct RawInfo {
    name: String,
    #[serde(rename = "piece length")]
    piece_length: u64,
    pieces: ByteBuf,
    length: Option<u64>,
    files: Option<Vec<RawFile>>,
}

#[derive(Deserialize)]
struct RawFile {
    length: u64,
    path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct Torrent {
    pub info_hash: Hash,
    pub name: String,
    pub piece_length: u64,
    pub piece_hashes: Vec<Hash>,
    pub files: Vec<FileEntry>,
    pub total_length: u64,
    pub trackers: Vec<String>,
}

impl Torrent {
    /// Parses the contents of a `.torrent` file.
    pub fn from_bytes(raw: &[u8]) -> Result<Self> {
        let meta: RawTorrent = serde_bencode::from_bytes(raw)?;
        let info =
            bencode::dict_value(raw, b"info").ok_or_else(|| invalid("missing info dictionary"))?;
        let trackers = meta
            .announce
            .into_iter()
            .chain(meta.announce_list.into_iter().flatten());
        Self::from_info(info, trackers)
    }

    /// Builds a torrent from a raw bencoded info dictionary, such as one fetched for a magnet link.
    /// The info hash is computed over `info` exactly as given.
    pub fn from_info(info: &[u8], trackers: impl IntoIterator<Item = String>) -> Result<Self> {
        let raw: RawInfo = serde_bencode::from_bytes(info)?;

        if raw.piece_length == 0 || raw.piece_length > MAX_PIECE_LENGTH {
            return Err(invalid(format!(
                "unsupported piece length {}",
                raw.piece_length
            )));
        }
        let (piece_hashes, rest) = raw.pieces.as_chunks::<20>();
        if !rest.is_empty() {
            return Err(invalid("piece hashes are not a multiple of 20 bytes"));
        }
        let piece_hashes = piece_hashes.to_vec();

        let name = safe_component(&raw.name)?.to_owned();
        let files = match (raw.length, raw.files) {
            (_, Some(files)) if !files.is_empty() => files
                .into_iter()
                .map(|file| file_entry(&name, file))
                .collect::<Result<Vec<_>>>()?,
            (Some(length), None) => vec![FileEntry {
                path: PathBuf::from(&name),
                length,
            }],
            _ => return Err(invalid("info has neither a length nor a file list")),
        };

        let total_length = files
            .iter()
            .try_fold(0u64, |sum, file| sum.checked_add(file.length))
            .ok_or_else(|| invalid("total length overflows"))?;

        let expected_pieces = total_length.div_ceil(raw.piece_length);
        if piece_hashes.len() as u64 != expected_pieces || expected_pieces > u64::from(u32::MAX) {
            return Err(invalid(format!(
                "expected {expected_pieces} piece hashes, found {}",
                piece_hashes.len()
            )));
        }

        Ok(Self {
            info_hash: Sha1::digest(info).into(),
            name,
            piece_length: raw.piece_length,
            piece_hashes,
            files,
            total_length,
            trackers: dedup(trackers),
        })
    }

    pub fn num_pieces(&self) -> u32 {
        self.piece_hashes.len() as u32
    }

    /// Length in bytes of piece `index`; only the last piece may be shorter than `piece_length`.
    pub fn piece_len(&self, index: u32) -> u32 {
        let start = u64::from(index) * self.piece_length;
        let len = self
            .total_length
            .saturating_sub(start)
            .min(self.piece_length);
        u32::try_from(len).expect("piece length is bounded by MAX_PIECE_LENGTH")
    }
}

fn file_entry(root: &str, file: RawFile) -> Result<FileEntry> {
    if file.path.is_empty() {
        return Err(invalid("file entry has an empty path"));
    }
    let path = file
        .path
        .iter()
        .map(|part| safe_component(part))
        .try_fold(PathBuf::from(root), |path, part| part.map(|p| path.join(p)))?;
    Ok(FileEntry {
        path,
        length: file.length,
    })
}

fn safe_component(part: &str) -> Result<&str> {
    let forbidden =
        part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', ':', '\0']);
    if forbidden {
        Err(invalid(format!("unsafe path component {part:?}")))
    } else {
        Ok(part)
    }
}

fn dedup(urls: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.into_iter()
        .filter(|url| !url.is_empty() && seen.insert(url.clone()))
        .collect()
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidTorrent(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(count: usize) -> Vec<u8> {
        let mut out = format!("{}:", count * 20).into_bytes();
        out.extend(std::iter::repeat_n(0xAB, count * 20));
        out
    }

    fn single_file_info(length: u64, piece_length: u64, count: usize) -> Vec<u8> {
        let mut info =
            format!("d6:lengthi{length}e4:name8:file.bin12:piece lengthi{piece_length}e6:pieces")
                .into_bytes();
        info.extend(pieces(count));
        info.push(b'e');
        info
    }

    fn wrap(info: &[u8], extra: &str) -> Vec<u8> {
        let mut raw = format!("d{extra}4:info").into_bytes();
        raw.extend_from_slice(info);
        raw.push(b'e');
        raw
    }

    #[test]
    fn parses_single_file_torrent() {
        let info = single_file_info(40_000, 16_384, 3);
        let raw = wrap(&info, "8:announce19:http://t.example/an");
        let torrent = Torrent::from_bytes(&raw).unwrap();

        assert_eq!(torrent.name, "file.bin");
        assert_eq!(torrent.total_length, 40_000);
        assert_eq!(torrent.num_pieces(), 3);
        assert_eq!(torrent.trackers, vec!["http://t.example/an"]);
        assert_eq!(
            torrent.files,
            vec![FileEntry {
                path: PathBuf::from("file.bin"),
                length: 40_000
            }]
        );
        assert_eq!(torrent.info_hash, <[u8; 20]>::from(Sha1::digest(&info)));
    }

    #[test]
    fn piece_lengths_shrink_only_for_last_piece() {
        let torrent = Torrent::from_info(&single_file_info(40_000, 16_384, 3), []).unwrap();
        assert_eq!(torrent.piece_len(0), 16_384);
        assert_eq!(torrent.piece_len(1), 16_384);
        assert_eq!(torrent.piece_len(2), 40_000 - 2 * 16_384);
        assert_eq!(torrent.piece_len(3), 0);
    }

    #[test]
    fn exact_multiple_has_full_last_piece() {
        let torrent = Torrent::from_info(&single_file_info(32_768, 16_384, 2), []).unwrap();
        assert_eq!(torrent.piece_len(1), 16_384);
    }

    #[test]
    fn info_hash_uses_original_bytes_even_when_keys_are_unsorted() {
        let mut info = b"d4:name8:file.bin6:lengthi10e12:piece lengthi16e6:pieces".to_vec();
        info.extend(pieces(1));
        info.push(b'e');
        let torrent = Torrent::from_bytes(&wrap(&info, "")).unwrap();
        assert_eq!(torrent.info_hash, <[u8; 20]>::from(Sha1::digest(&info)));
    }

    #[test]
    fn parses_multi_file_torrent_and_dedups_trackers() {
        let mut info = b"d5:filesld6:lengthi5e4:pathl1:a5:x.txteed6:lengthi7e4:pathl5:y.txteee4:name4:root12:piece lengthi8e6:pieces".to_vec();
        info.extend(pieces(2));
        info.push(b'e');
        let raw = wrap(
            &info,
            "8:announce8:http://a13:announce-listll8:http://a8:http://bel7:udp://cee",
        );
        let torrent = Torrent::from_bytes(&raw).unwrap();

        assert_eq!(torrent.total_length, 12);
        assert_eq!(torrent.trackers, vec!["http://a", "http://b", "udp://c"]);
        let paths: Vec<_> = torrent.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("root").join("a").join("x.txt"),
                PathBuf::from("root").join("y.txt")
            ]
        );
    }

    #[test]
    fn rejects_path_traversal() {
        let mut info =
            b"d5:filesld6:lengthi5e4:pathl2:..6:escapeeee4:name4:root12:piece lengthi8e6:pieces"
                .to_vec();
        info.extend(pieces(1));
        info.push(b'e');
        assert!(matches!(
            Torrent::from_info(&info, []),
            Err(Error::InvalidTorrent(_))
        ));
    }

    #[test]
    fn rejects_piece_count_mismatch() {
        assert!(matches!(
            Torrent::from_info(&single_file_info(40_000, 16_384, 2), []),
            Err(Error::InvalidTorrent(_))
        ));
    }

    #[test]
    fn rejects_zero_piece_length() {
        assert!(matches!(
            Torrent::from_info(&single_file_info(10, 0, 0), []),
            Err(Error::InvalidTorrent(_))
        ));
    }

    #[test]
    fn rejects_missing_info_and_garbage() {
        assert!(Torrent::from_bytes(b"d8:announce1:xe").is_err());
        assert!(Torrent::from_bytes(b"not bencode").is_err());
    }
}
