use std::io::SeekFrom;
use std::ops::Range;
use std::path::{Path, PathBuf};

use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::error::Result;
use crate::torrent::Torrent;

/// Writes verified pieces into a torrent's files on disk.
#[derive(Debug)]
pub struct Storage {
    paths: Vec<PathBuf>,
    lengths: Vec<u64>,
    piece_length: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct Span {
    file: usize,
    file_offset: u64,
    data: Range<usize>,
}

impl Storage {
    /// Creates every file of `torrent` under `root`, sized to its final length.
    pub async fn create(root: &Path, torrent: &Torrent) -> Result<Self> {
        let mut paths = Vec::with_capacity(torrent.files.len());
        for entry in &torrent.files {
            let path = root.join(&entry.path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).await?;
            }
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .await?
                .set_len(entry.length)
                .await?;
            paths.push(path);
        }
        Ok(Self {
            paths,
            lengths: torrent.files.iter().map(|entry| entry.length).collect(),
            piece_length: torrent.piece_length,
        })
    }

    pub async fn write_piece(&self, index: u32, data: &[u8]) -> Result<()> {
        let offset = u64::from(index) * self.piece_length;
        for span in spans(&self.lengths, offset, data.len() as u64) {
            let mut file = OpenOptions::new()
                .write(true)
                .open(&self.paths[span.file])
                .await?;
            file.seek(SeekFrom::Start(span.file_offset)).await?;
            file.write_all(&data[span.data]).await?;
            file.flush().await?;
        }
        Ok(())
    }
}

fn spans(lengths: &[u64], offset: u64, len: u64) -> Vec<Span> {
    let end = offset + len;
    lengths
        .iter()
        .scan(0u64, |file_start, &file_len| {
            let start = *file_start;
            *file_start += file_len;
            Some((start, start + file_len))
        })
        .enumerate()
        .filter_map(|(file, (file_start, file_end))| {
            let lo = offset.max(file_start);
            let hi = end.min(file_end);
            (lo < hi).then(|| Span {
                file,
                file_offset: lo - file_start,
                data: (lo - offset) as usize..(hi - offset) as usize,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::FileEntry;

    fn span(file: usize, file_offset: u64, data: Range<usize>) -> Span {
        Span {
            file,
            file_offset,
            data,
        }
    }

    #[test]
    fn piece_inside_one_file() {
        assert_eq!(spans(&[100], 10, 20), vec![span(0, 10, 0..20)]);
    }

    #[test]
    fn piece_across_files_skips_empty_ones() {
        assert_eq!(
            spans(&[5, 0, 3, 10], 3, 8),
            vec![span(0, 3, 0..2), span(2, 0, 2..5), span(3, 0, 5..8)]
        );
    }

    #[test]
    fn piece_past_the_end_has_no_spans() {
        assert!(spans(&[5], 5, 4).is_empty());
    }

    #[tokio::test]
    async fn writes_pieces_across_file_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = Torrent {
            info_hash: [0; 20],
            name: "root".into(),
            piece_length: 4,
            piece_hashes: vec![[0; 20]; 3],
            files: vec![
                FileEntry {
                    path: PathBuf::from("root/a"),
                    length: 6,
                },
                FileEntry {
                    path: PathBuf::from("root/sub/empty"),
                    length: 0,
                },
                FileEntry {
                    path: PathBuf::from("root/b"),
                    length: 4,
                },
            ],
            total_length: 10,
            trackers: vec![],
        };
        let storage = Storage::create(dir.path(), &torrent).await.unwrap();
        for (index, piece) in [&b"0123"[..], b"4567", b"89"].into_iter().enumerate() {
            storage.write_piece(index as u32, piece).await.unwrap();
        }

        let root = dir.path().join("root");
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"012345");
        assert_eq!(std::fs::read(root.join("b")).unwrap(), b"6789");
        assert!(std::fs::read(root.join("sub/empty")).unwrap().is_empty());
    }
}
