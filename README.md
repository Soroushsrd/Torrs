# Torrs

A command-line BitTorrent client written in Rust. Give it `.torrent` files, links to `.torrent` files, or magnet links, and it downloads the content to a directory.

## Features

- Accepts local `.torrent` files, `http(s)` URLs of `.torrent` files, and magnet links (hex or base32 info hashes)
- Finds peers through HTTP(S) and UDP trackers
- Fetches metadata for magnet links from peers (BEP 9 / BEP 10)
- Downloads from up to 40 peers at a time, keeping several block requests in flight per peer
- Checks every piece against its SHA-1 hash and drops peers that send bad data
- Writes single-file and multi-file torrents directly into their final layout
- Shows a progress bar with transfer rate, ETA and connected peers

## Installation

Requires Rust 1.88 or newer.

```sh
cargo install --git https://github.com/Soroushsrd/Torrs
```

Or build from a clone:

```sh
cargo build --release
# binary: target/release/torrent
```

## Usage

```
torrent [OPTIONS] <SOURCE>...

Arguments:
  <SOURCE>...  .torrent file paths, http(s) URLs of .torrent files, or magnet links

Options:
  -o, --output <DIR>  Directory to save downloads into [default: .]
  -h, --help          Print help
  -V, --version       Print version
```

Examples:

```sh
# Local .torrent file into the current directory
torrent ubuntu.iso.torrent

# Torrent URL into ~/Downloads
torrent -o ~/Downloads https://example.com/file.torrent

# Magnet link (quote it so the shell leaves the & characters alone)
torrent -o ~/Downloads 'magnet:?xt=urn:btih:<info-hash>&tr=udp%3A%2F%2Ftracker.example.org%3A1337'

# Several sources, downloaded one after another
torrent -o ~/Downloads a.torrent b.torrent 'magnet:?xt=urn:btih:<info-hash>&tr=...'
```

A single-file torrent is saved as `<DIR>/<name>`, and a multi-file torrent as `<DIR>/<name>/...`. The command exits with a non-zero status if any source fails.

Set `RUST_LOG` for diagnostics, e.g. `RUST_LOG=torrent=debug torrent file.torrent`.

## Limitations

- Download only: it does not upload or keep seeding after the download finishes.
- No DHT or peer exchange, so magnet links need at least one working tracker (`tr=`).
- Interrupted downloads start over; partial data is not resumed.
- Web seeds (`url-list`) are not used.

## Development

```sh
cargo test                                   # unit and integration tests (no network needed)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The integration tests in `tests/download.rs` run full downloads against local fake seeders, including one that serves corrupt data.

CI runs formatting, clippy and tests on Linux, macOS and Windows. Pushing a `v*` tag builds release binaries for those platforms and attaches them to a GitHub release.
