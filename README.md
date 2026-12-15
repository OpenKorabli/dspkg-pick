# dspkg-pick

[![Crates.io](https://img.shields.io/crates/v/dspkg-pick.svg)](https://crates.io/crates/dspkg-pick)
[![Documentation](https://docs.rs/dspkg-pick/badge.svg)](https://docs.rs/dspkg-pick)
[![License: GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-blue.svg)](https://github.com/OpenKorabli/dspkg-pick/blob/main/LICENSE)

A Rust library built on top of [`gc-download`](https://crates.io/crates/gc-download) to fetch the minimal byte range from remote GameCenter `.dspkg` (7z) archives and extract specific Mir Korabley / World of Warships resource files without downloading full multi-gigabyte packages.

## Features

- **Minimal HTTP Range Fetching**: Reads only 7z archive headers, resolves the target PFS `.idx` index on demand (ordered smallest-part-first), and streams compressed `.pkg` prefixes with early termination once requested intervals are populated.
- **Multi-Game Support**: Supports Mir Korabley (`LGC`), World of Warships (`WGC`, including `eu`/`asia`/`na`), World of Warships CN (`Cn360`), and custom GameCenter endpoints.
- **Full PFS Decoding**: Parses `ISFP` v2 `.idx` indices (with MurmurHash3 checksum verification) and decodes `Store`, raw `DEFLATE` (`Zlib`), `BlockDeflate`, and `Oodle` (Mermaid/Kraken) `.pkg` payloads with uncompressed CRC32 checks.

## Installation

```sh
cargo add dspkg-pick
```

Or add to your `Cargo.toml`:

```toml
[dependencies]
dspkg-pick = "0.1"
```

## Usage

### Library

```rust,no_run
use dspkg_pick::{GamePicker, GameTarget, PickerOptions};

#[tokio::main]
async fn main() -> dspkg_pick::Result<()> {
    let mut picker = GamePicker::connect(GameTarget::MirKorabley, PickerOptions::default()).await?;
    let file = picker.extract_file("content/GameParams_py3.data").await?;
    println!("{} -> {} bytes", file.path, file.data.len());
    println!("stats: {:?}", picker.total_stats());
    Ok(())
}
```

### Example CLI

```sh
cargo run --example pick -- mk content/GameParams_py3.data
```

## How It Works & Supported Formats

1. **Remote `.dspkg` (7z) streaming**: Reads only the 7z archive directory header via HTTP Range requests, checks loose entries first, loads `.idx` indices lazily (ordered by smallest part and path-prefix heuristic), and streams compressed `.pkg` prefixes with early termination once all requested byte intervals are collected.
2. **PFS `.idx` (`ISFP` v2)**: 16-byte header (`ISFP` magic, version `0x02000000`, and MurmurHash3-x86-32 payload checksum) followed by relative-offset resource, file-info, and volume tables.
3. **`.pkg` compression codecs**: Supports `Store` (`0`), raw `DEFLATE` (`1`), 64 KiB `BlockDeflate` (`2`), and `Oodle` Mermaid/Kraken (`3..=7`), verified against uncompressed CRC32.

## License

Licensed under the GNU General Public License v3.0 only ([LICENSE](LICENSE)).
