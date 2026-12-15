use std::io::Write;

use dspkg_pick::pfs::decoder::decode_resource;
use dspkg_pick::pfs::idx::{murmur3_32, CompressionMethod, IdxArchive, PfsIndex};
use dspkg_pick::Error;
use flate2::write::DeflateEncoder;
use flate2::Compression;

fn build_synthetic_idx(
    volumes: &[(u64, &str)],
    resources: &[(u64, u64, &str)],
    files: &[(u64, u64, u64, u64, u32, u32, u32)],
) -> Vec<u8> {
    // Header (16) + Root (40)
    let mut buf = vec![0u8; 16 + 40];
    buf[0..4].copy_from_slice(b"ISFP");
    buf[4..8].copy_from_slice(&0x0200_0000u32.to_le_bytes());

    let base = 16usize;
    buf[base..base + 4].copy_from_slice(&(resources.len() as u32).to_le_bytes());
    buf[base + 4..base + 8].copy_from_slice(&(files.len() as u32).to_le_bytes());
    buf[base + 8..base + 12].copy_from_slice(&(volumes.len() as u32).to_le_bytes());

    let res_start = buf.len();
    buf[base + 16..base + 24].copy_from_slice(&((res_start - base) as i64).to_le_bytes());
    buf.resize(res_start + resources.len() * 32, 0);

    let fi_start = buf.len();
    buf[base + 24..base + 32].copy_from_slice(&((fi_start - base) as i64).to_le_bytes());
    buf.resize(fi_start + files.len() * 48, 0);

    let vol_start = buf.len();
    buf[base + 32..base + 40].copy_from_slice(&((vol_start - base) as i64).to_le_bytes());
    buf.resize(vol_start + volumes.len() * 24, 0);

    for (i, &(res_id, parent_id, name)) in resources.iter().enumerate() {
        let entry_off = res_start + i * 32;
        let str_off = buf.len();
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        let name_len = (name.len() + 1) as u32;
        let rel = (str_off as i64) - (entry_off as i64);
        buf[entry_off..entry_off + 4].copy_from_slice(&name_len.to_le_bytes());
        buf[entry_off + 8..entry_off + 16].copy_from_slice(&rel.to_le_bytes());
        buf[entry_off + 16..entry_off + 24].copy_from_slice(&res_id.to_le_bytes());
        buf[entry_off + 24..entry_off + 32].copy_from_slice(&parent_id.to_le_bytes());
    }

    for (i, &(vol_id, name)) in volumes.iter().enumerate() {
        let entry_off = vol_start + i * 24;
        let str_off = buf.len();
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        let name_len = (name.len() + 1) as u32;
        let rel = (str_off as i64) - (entry_off as i64);
        buf[entry_off..entry_off + 4].copy_from_slice(&name_len.to_le_bytes());
        buf[entry_off + 8..entry_off + 16].copy_from_slice(&rel.to_le_bytes());
        buf[entry_off + 16..entry_off + 24].copy_from_slice(&vol_id.to_le_bytes());
    }

    for (i, &(rid, vid, off, ci, csz, crc, usz)) in files.iter().enumerate() {
        let foff = fi_start + i * 48;
        buf[foff..foff + 8].copy_from_slice(&rid.to_le_bytes());
        buf[foff + 8..foff + 16].copy_from_slice(&vid.to_le_bytes());
        buf[foff + 16..foff + 24].copy_from_slice(&off.to_le_bytes());
        buf[foff + 24..foff + 32].copy_from_slice(&ci.to_le_bytes());
        buf[foff + 32..foff + 36].copy_from_slice(&csz.to_le_bytes());
        buf[foff + 36..foff + 40].copy_from_slice(&crc.to_le_bytes());
        buf[foff + 40..foff + 44].copy_from_slice(&usz.to_le_bytes());
    }

    let csum = murmur3_32(&buf[16..], 0);
    buf[8..12].copy_from_slice(&csum.to_le_bytes());
    buf
}

#[test]
fn murmur3_matches_standard_vectors() {
    assert_eq!(murmur3_32(b"", 0), 0);
    assert_eq!(murmur3_32(b"test", 0), 0xba6b_d213);
    assert_eq!(murmur3_32(b"hello", 0), 0x248b_fa47);
    assert_eq!(murmur3_32(b"hello world", 0), 0x5e92_8f0f);
}

#[test]
fn idx_parse_and_index_lookup() {
    let raw = build_synthetic_idx(
        &[(100, "basecontent_0001.pkg"), (200, "gui_0001.pkg")],
        &[
            (1, 1, ""),
            (2, 1, "content"),
            (3, 2, "GameParams_py3.data"),
            (4, 1, "gui"),
            (5, 4, "hud.xml"),
        ],
        &[
            (3, 100, 0, 6, 123, 0x1122_3344, 123),
            (5, 200, 4096, (1u64 << 32) | 5, 50, 0x5566_7788, 200),
        ],
    );

    let archive = IdxArchive::parse(&raw).expect("valid synthetic idx");
    assert_eq!(archive.volumes.len(), 2);
    assert_eq!(archive.files.len(), 2);
    assert_eq!(archive.files[0].path, "content/GameParams_py3.data");
    assert_eq!(archive.files[0].volume_name, "basecontent_0001.pkg");
    assert_eq!(archive.files[0].compression, CompressionMethod::Store);
    assert_eq!(archive.files[1].path, "gui/hud.xml");
    assert_eq!(
        archive.files[1].compression,
        CompressionMethod::Zlib { level: 5 }
    );

    let mut index = PfsIndex::new();
    index.insert_archive(archive);
    assert!(index.get("content/gameparams_py3.data").is_some());
    assert!(index.get("/res/Content\\GameParams_py3.data").is_some());
    assert_eq!(index.match_glob("gui/*.xml").len(), 1);
}

#[test]
fn idx_rejects_corrupt_header_and_checksum() {
    let mut raw = build_synthetic_idx(&[(1, "v.pkg")], &[(1, 1, "a.txt")], &[(1, 1, 0, 0, 1, 0, 1)]);
    assert!(IdxArchive::parse(&raw).is_ok());

    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    assert!(matches!(
        IdxArchive::parse(&raw),
        Err(Error::ChecksumMismatch { .. })
    ));

    raw[0] = b'X';
    assert!(matches!(IdxArchive::parse(&raw), Err(Error::InvalidIdx(_))));
}

#[test]
fn decode_store_and_raw_deflate() {
    let plain = b"Hello Mir Korabley and World of Warships!";
    let crc = crc32fast::hash(plain);

    let out_store = decode_resource(plain, CompressionMethod::Store, plain.len() as u32, Some(crc))
        .expect("store decode");
    assert_eq!(out_store, plain);

    let bad_crc = decode_resource(
        plain,
        CompressionMethod::Store,
        plain.len() as u32,
        Some(crc ^ 1),
    );
    assert!(matches!(bad_crc, Err(Error::ChecksumMismatch { .. })));

    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(plain).unwrap();
    let compressed = enc.finish().unwrap();

    let out_zlib = decode_resource(
        &compressed,
        CompressionMethod::Zlib { level: 5 },
        plain.len() as u32,
        Some(crc),
    )
    .expect("raw deflate decode");
    assert_eq!(out_zlib, plain);
}

#[test]
fn decode_block_deflate_mixed_chunks() {
    let mut plain = vec![0u8; 65536 + 100];
    for (i, b) in plain.iter_mut().enumerate() {
        *b = ((i * 17) ^ (i >> 5)) as u8;
    }
    let crc = crc32fast::hash(&plain);

    let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&plain[..65536]).unwrap();
    let block0 = enc.finish().unwrap();
    let block1 = &plain[65536..];

    let mut blob = Vec::new();
    blob.extend_from_slice(&0u32.to_le_bytes()); // header u32
    blob.extend_from_slice(&2u32.to_le_bytes()); // num_blocks = 2
    let desc0: u32 = (1 << 16) | ((block0.len() as u32) - 1);
    let desc1: u32 = (block1.len() as u32) - 1;
    blob.extend_from_slice(&desc0.to_le_bytes());
    blob.extend_from_slice(&desc1.to_le_bytes());
    blob.extend_from_slice(&block0);
    blob.extend_from_slice(block1);

    let out = decode_resource(
        &blob,
        CompressionMethod::BlockDeflate,
        plain.len() as u32,
        Some(crc),
    )
    .expect("block deflate decode");
    assert_eq!(out, plain);
}

#[test]
fn decode_oodle_rejects_truncated_blob() {
    let err = decode_resource(
        &[1, 2, 3],
        CompressionMethod::Oodle {
            codec_id: 7,
            level: 6,
        },
        16,
        None,
    );
    assert!(matches!(err, Err(Error::Decompression(_))));
}
