use std::io::Read;

use flate2::read::DeflateDecoder;
use oozextract::Extractor;

use crate::error::{Error, Result};
use crate::pfs::idx::CompressionMethod;

const BLOCK_DEFLATE_CHUNK_SIZE: usize = 65536;

/// Decodes a raw resource blob extracted from a `.pkg` volume.
pub fn decode_resource(
    raw: &[u8],
    compression: CompressionMethod,
    unpacked_size: u32,
    expected_crc32: Option<u32>,
) -> Result<Vec<u8>> {
    let decoded = match compression {
        CompressionMethod::Store => decode_store(raw, unpacked_size)?,
        CompressionMethod::Zlib { .. } => decode_raw_deflate(raw, unpacked_size)?,
        CompressionMethod::BlockDeflate => decode_block_deflate(raw, unpacked_size)?,
        CompressionMethod::Oodle { .. } => decode_oodle(raw, unpacked_size)?,
    };

    if let Some(expected) = expected_crc32 {
        let actual = crc32fast::hash(&decoded);
        if actual != expected {
            return Err(Error::ChecksumMismatch { expected, actual });
        }
    }

    Ok(decoded)
}

fn decode_store(raw: &[u8], unpacked_size: u32) -> Result<Vec<u8>> {
    let expected = unpacked_size as usize;
    if raw.len() != expected {
        return Err(Error::Decompression(format!(
            "Store size mismatch: expected {expected} bytes, got {}",
            raw.len()
        )));
    }
    Ok(raw.to_vec())
}

fn decode_raw_deflate(raw: &[u8], unpacked_size: u32) -> Result<Vec<u8>> {
    let expected = unpacked_size as usize;
    let mut decoder = DeflateDecoder::new(raw);
    let mut out = Vec::with_capacity(expected);
    decoder
        .read_to_end(&mut out)
        .map_err(|e| Error::Decompression(format!("DEFLATE error: {e}")))?;
    if out.len() != expected {
        return Err(Error::Decompression(format!(
            "DEFLATE unpacked size mismatch: expected {expected}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

fn decode_block_deflate(raw: &[u8], unpacked_size: u32) -> Result<Vec<u8>> {
    let expected = unpacked_size as usize;
    if expected == 0 {
        return Ok(Vec::new());
    }
    if raw.len() < 8 {
        return Err(Error::Decompression(
            "BlockDeflate stream shorter than 8-byte header".into(),
        ));
    }

    let num_blocks = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let table_end = 8usize
        .checked_add(
            num_blocks
                .checked_mul(4)
                .ok_or_else(|| Error::Decompression("BlockDeflate table overflow".into()))?,
        )
        .ok_or_else(|| Error::Decompression("BlockDeflate header overflow".into()))?;
    if table_end > raw.len() {
        return Err(Error::Decompression(format!(
            "BlockDeflate descriptor table ({table_end}) exceeds input ({})",
            raw.len()
        )));
    }

    let mut out = Vec::with_capacity(expected);
    let mut payload_off = table_end;

    for i in 0..num_blocks {
        let d_off = 8 + i * 4;
        let desc = u32::from_le_bytes([raw[d_off], raw[d_off + 1], raw[d_off + 2], raw[d_off + 3]]);
        let chunk_len = ((desc & 0xFFFF) as usize) + 1;
        let flags = (desc >> 16) & 3;

        let chunk_end = payload_off
            .checked_add(chunk_len)
            .ok_or_else(|| Error::Decompression("BlockDeflate chunk offset overflow".into()))?;
        let chunk = raw.get(payload_off..chunk_end).ok_or_else(|| {
            Error::Decompression(format!(
                "BlockDeflate chunk {i} ({payload_off}..{chunk_end}) out of bounds ({})",
                raw.len()
            ))
        })?;
        payload_off = chunk_end;

        let remaining = expected.saturating_sub(out.len());
        let expected_chunk_out = remaining.min(BLOCK_DEFLATE_CHUNK_SIZE);

        match flags {
            0 => {
                out.extend_from_slice(chunk);
            }
            1 => {
                let mut dec = DeflateDecoder::new(chunk);
                let prev_len = out.len();
                out.reserve(expected_chunk_out);
                dec.read_to_end(&mut out).map_err(|e| {
                    Error::Decompression(format!("BlockDeflate chunk {i} DEFLATE error: {e}"))
                })?;
                let got = out.len() - prev_len;
                if got != expected_chunk_out && out.len() != expected {
                    return Err(Error::Decompression(format!(
                        "BlockDeflate chunk {i} size mismatch: expected {expected_chunk_out}, got {got}"
                    )));
                }
            }
            other => {
                return Err(Error::Decompression(format!(
                    "Unsupported BlockDeflate chunk flags: {other}"
                )));
            }
        }
    }

    if out.len() != expected {
        return Err(Error::Decompression(format!(
            "BlockDeflate total unpacked size mismatch: expected {expected}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

fn decode_oodle(raw: &[u8], unpacked_size: u32) -> Result<Vec<u8>> {
    let expected = unpacked_size as usize;
    if expected == 0 {
        return Ok(Vec::new());
    }
    if raw.len() < 8 {
        return Err(Error::Decompression(
            "Oodle blob shorter than 8-byte header size prefix".into(),
        ));
    }

    let hdr_size = u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]) as usize;
    let payload_start = 8usize
        .checked_add(hdr_size)
        .ok_or_else(|| Error::Decompression("Oodle header size overflow".into()))?;
    if payload_start > raw.len() {
        return Err(Error::Decompression(format!(
            "Oodle header ({payload_start}) exceeds blob length {}",
            raw.len()
        )));
    }

    let hdr = &raw[8..payload_start];
    let payload = &raw[payload_start..];
    let mut out = vec![0u8; expected];

    if hdr.len() >= 0x30 {
        let num_chunks = i32::from_le_bytes([hdr[0x18], hdr[0x19], hdr[0x1A], hdr[0x1B]]);
        let chunk_unpacked = i32::from_le_bytes([hdr[0x1C], hdr[0x1D], hdr[0x1E], hdr[0x1F]]);

        if num_chunks > 1 {
            if chunk_unpacked <= 0 {
                return Err(Error::Decompression(format!(
                    "Invalid Oodle chunk_unpacked size: {chunk_unpacked}"
                )));
            }
            let nchunks = num_chunks as usize;
            let sizes_end = 0x30usize
                .checked_add(
                    nchunks
                        .checked_mul(4)
                        .ok_or_else(|| Error::Decompression("Oodle chunk table overflow".into()))?,
                )
                .ok_or_else(|| Error::Decompression("Oodle chunk table end overflow".into()))?;
            if hdr.len() < sizes_end {
                return Err(Error::Decompression(format!(
                    "Oodle header len {} smaller than chunk table end {sizes_end}",
                    hdr.len()
                )));
            }

            let mut in_off = 0usize;
            let mut out_off = 0usize;
            for i in 0..nchunks {
                let s_off = 0x30 + i * 4;
                let csize = u32::from_le_bytes([
                    hdr[s_off],
                    hdr[s_off + 1],
                    hdr[s_off + 2],
                    hdr[s_off + 3],
                ]) as usize;
                let in_end = in_off
                    .checked_add(csize)
                    .ok_or_else(|| Error::Decompression("Oodle chunk input overflow".into()))?;
                let chunk_in = payload.get(in_off..in_end).ok_or_else(|| {
                    Error::Decompression(format!(
                        "Oodle chunk {i} ({in_off}..{in_end}) exceeds payload len {}",
                        payload.len()
                    ))
                })?;

                let remaining = expected.saturating_sub(out_off);
                let this_out_len = remaining.min(chunk_unpacked as usize);
                let mut extractor = Extractor::new();
                let written = extractor
                    .read_from_slice(chunk_in, &mut out[out_off..out_off + this_out_len])
                    .map_err(|e| Error::Decompression(format!("Oodle chunk {i} error: {e}")))?;
                if written != this_out_len {
                    return Err(Error::Decompression(format!(
                        "Oodle chunk {i} output mismatch: expected {this_out_len}, got {written}"
                    )));
                }
                in_off = in_end;
                out_off += written;
            }

            if out_off != expected {
                return Err(Error::Decompression(format!(
                    "Oodle total output mismatch: expected {expected}, got {out_off}"
                )));
            }
            return Ok(out);
        } else if num_chunks == 1 && hdr.len() >= 0x34 {
            let csize = u32::from_le_bytes([hdr[0x30], hdr[0x31], hdr[0x32], hdr[0x33]]) as usize;
            let chunk_in = payload.get(..csize).ok_or_else(|| {
                Error::Decompression(format!(
                    "Oodle single chunk size {csize} exceeds payload len {}",
                    payload.len()
                ))
            })?;
            let mut extractor = Extractor::new();
            let written = extractor
                .read_from_slice(chunk_in, &mut out)
                .map_err(|e| Error::Decompression(format!("Oodle error: {e}")))?;
            if written != expected {
                return Err(Error::Decompression(format!(
                    "Oodle output mismatch: expected {expected}, got {written}"
                )));
            }
            return Ok(out);
        }
    }

    let mut extractor = Extractor::new();
    let written = extractor
        .read_from_slice(payload, &mut out)
        .map_err(|e| Error::Decompression(format!("Oodle error: {e}")))?;
    if written != expected {
        return Err(Error::Decompression(format!(
            "Oodle output mismatch: expected {expected}, got {written}"
        )));
    }
    Ok(out)
}
