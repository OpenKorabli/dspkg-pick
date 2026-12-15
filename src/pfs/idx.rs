use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};

const IDX_MAGIC: &[u8; 4] = b"ISFP";
const IDX_VERSION: u32 = 0x0200_0000;
const HEADER_SIZE: usize = 16;
const ROOT_STRUCT_SIZE: usize = 40;
const RESOURCE_ENTRY_SIZE: usize = 32;
const FILE_INFO_ENTRY_SIZE: usize = 48;
const VOLUME_ENTRY_SIZE: usize = 24;

/// Compression method stored in a PFS `.idx` file entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionMethod {
    /// Uncompressed raw payload (`codec_id = 0`).
    Store,
    /// Raw DEFLATE stream without zlib wrapper (`codec_id = 1`).
    Zlib {
        /// Compression level recorded in the lower 16 bits.
        level: u16,
    },
    /// 64 KiB chunked raw DEFLATE stream (`codec_id = 2`).
    BlockDeflate,
    /// OodleLZ stream (Mermaid/Kraken, `codec_id = 3..=7`).
    Oodle {
        /// Numeric Oodle codec identifier (`3..=7`).
        codec_id: u32,
        /// Compression level recorded in the lower 16 bits.
        level: u16,
    },
}

impl CompressionMethod {
    /// Decodes a packed 64-bit `compressionInfo` field from a PFS file entry.
    pub fn from_raw(compression_info: u64) -> Result<Self> {
        let codec_id = (compression_info >> 32) as u32;
        let level = (compression_info & 0xFFFF) as u16;
        match codec_id {
            0 => Ok(Self::Store),
            1 => Ok(Self::Zlib { level }),
            2 => Ok(Self::BlockDeflate),
            3..=7 => Ok(Self::Oodle { codec_id, level }),
            other => Err(Error::UnsupportedCodec(other)),
        }
    }
}

/// Metadata for a single packed resource resolved from an `.idx` archive.
#[derive(Debug, Clone)]
pub struct IdxFileInfo {
    /// Normalized relative game resource path (e.g. `content/GameParams_py3.data`).
    pub path: String,
    /// 64-bit resource node identifier.
    pub resource_id: u64,
    /// 64-bit volume identifier.
    pub volume_id: u64,
    /// Name of the backing `.pkg` volume (e.g. `basecontent_0001.pkg`).
    pub volume_name: String,
    /// Byte offset inside the uncompressed `.pkg` volume.
    pub offset: u64,
    /// Compression codec used by the payload.
    pub compression: CompressionMethod,
    /// Byte length of the compressed payload in the `.pkg` volume.
    pub compressed_size: u32,
    /// Expected CRC32 checksum of the uncompressed resource bytes.
    pub crc32: u32,
    /// Uncompressed size in bytes.
    pub unpacked_size: u32,
}

/// Parsed contents of a single `ISFP` v2 `.idx` file.
#[derive(Debug, Clone)]
pub struct IdxArchive {
    /// Map of volume ID to `.pkg` filename.
    pub volumes: HashMap<u64, String>,
    /// All file entries contained in this `.idx` archive.
    pub files: Vec<IdxFileInfo>,
}

/// Computes the MurmurHash3 x86 32-bit checksum used by PFS `.idx` headers.
pub fn murmur3_32(data: &[u8], seed: u32) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    const N: u32 = 0xe654_6b64;

    let mut h = seed;
    let (chunks, rem) = data.as_chunks::<4>();

    for &chunk in chunks {
        let k = u32::from_le_bytes(chunk);
        let k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h ^= k;
        h = h.rotate_left(13).wrapping_mul(5).wrapping_add(N);
    }

    if !rem.is_empty() {
        let mut k = 0u32;
        for (i, &b) in rem.iter().enumerate() {
            k |= (b as u32) << (8 * i);
        }
        let k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h ^= k;
    }

    h ^= data.len() as u32;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

fn read_u16_le(data: &[u8], off: usize) -> Result<u16> {
    let bytes: [u8; 2] = data
        .get(off..off + 2)
        .ok_or_else(|| Error::InvalidIdx("Unexpected EOF reading u16".into()))?
        .try_into()
        .map_err(|_| Error::InvalidIdx("Slice conversion failed".into()))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], off: usize) -> Result<u32> {
    let bytes: [u8; 4] = data
        .get(off..off + 4)
        .ok_or_else(|| Error::InvalidIdx("Unexpected EOF reading u32".into()))?
        .try_into()
        .map_err(|_| Error::InvalidIdx("Slice conversion failed".into()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(data: &[u8], off: usize) -> Result<u64> {
    let bytes: [u8; 8] = data
        .get(off..off + 8)
        .ok_or_else(|| Error::InvalidIdx("Unexpected EOF reading u64".into()))?
        .try_into()
        .map_err(|_| Error::InvalidIdx("Slice conversion failed".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_i64_le(data: &[u8], off: usize) -> Result<i64> {
    let bytes: [u8; 8] = data
        .get(off..off + 8)
        .ok_or_else(|| Error::InvalidIdx("Unexpected EOF reading i64".into()))?
        .try_into()
        .map_err(|_| Error::InvalidIdx("Slice conversion failed".into()))?;
    Ok(i64::from_le_bytes(bytes))
}

fn resolve_rel_offset(base: usize, rel: i64, total_len: usize) -> Result<usize> {
    let target = (base as i128)
        .checked_add(rel as i128)
        .ok_or_else(|| Error::InvalidIdx("Relative offset overflow".into()))?;
    if target < 0 || target > total_len as i128 {
        return Err(Error::InvalidIdx(format!(
            "Relative offset {rel} from {base} points out of bounds (len={total_len})"
        )));
    }
    Ok(target as usize)
}

fn resolve_table(
    data: &[u8],
    base: usize,
    rel: i64,
    count: usize,
    entry_size: usize,
    label: &str,
) -> Result<usize> {
    if count == 0 {
        return Ok(base);
    }
    if rel == 0 {
        return Err(Error::InvalidIdx(format!(
            "Non-zero {label} count ({count}) with null offset"
        )));
    }
    let start = resolve_rel_offset(base, rel, data.len())?;
    let span = count
        .checked_mul(entry_size)
        .ok_or_else(|| Error::InvalidIdx(format!("{label} table size overflow")))?;
    let end = start
        .checked_add(span)
        .ok_or_else(|| Error::InvalidIdx(format!("{label} table end overflow")))?;
    if end > data.len() {
        return Err(Error::InvalidIdx(format!(
            "{label} table ({start}..{end}) exceeds index length {}",
            data.len()
        )));
    }
    Ok(start)
}

fn read_rel_cstr(data: &[u8], entry_base: usize, name_rel: i64, name_len: usize) -> Result<String> {
    let start = resolve_rel_offset(entry_base, name_rel, data.len())?;
    let end = start
        .checked_add(name_len)
        .ok_or_else(|| Error::InvalidIdx("String length overflow".into()))?;
    let raw = data
        .get(start..end)
        .ok_or_else(|| Error::InvalidIdx("String slice out of bounds".into()))?;
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    Ok(String::from_utf8_lossy(trimmed).into_owned())
}

impl IdxArchive {
    /// Parses a binary PFS `.idx` file (`ISFP` v2).
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < HEADER_SIZE + ROOT_STRUCT_SIZE {
            return Err(Error::InvalidIdx(format!(
                "Index too short: {} bytes",
                data.len()
            )));
        }
        if &data[0..4] != IDX_MAGIC {
            return Err(Error::InvalidIdx("Mismatching magic (expected ISFP)".into()));
        }
        let version = read_u32_le(data, 4)?;
        if version != IDX_VERSION {
            return Err(Error::InvalidIdx(format!(
                "Unsupported index version: 0x{version:08x}"
            )));
        }
        let expected_checksum = read_u32_le(data, 8)?;
        let endianness = read_u16_le(data, 14)?;
        if endianness != 0 {
            return Err(Error::InvalidIdx(format!(
                "Unsupported index endianness: {endianness}"
            )));
        }

        let actual_checksum = murmur3_32(&data[HEADER_SIZE..], 0);
        if actual_checksum != expected_checksum {
            return Err(Error::ChecksumMismatch {
                expected: expected_checksum,
                actual: actual_checksum,
            });
        }

        let base = HEADER_SIZE;
        let res_count = read_u32_le(data, base)? as usize;
        let fi_count = read_u32_le(data, base + 4)? as usize;
        let vol_count = read_u32_le(data, base + 8)? as usize;
        let res_rel = read_i64_le(data, base + 16)?;
        let fi_rel = read_i64_le(data, base + 24)?;
        let vol_rel = read_i64_le(data, base + 32)?;

        let res_start = resolve_table(data, base, res_rel, res_count, RESOURCE_ENTRY_SIZE, "resources")?;
        let fi_start = resolve_table(data, base, fi_rel, fi_count, FILE_INFO_ENTRY_SIZE, "fileInfos")?;
        let vol_start = resolve_table(data, base, vol_rel, vol_count, VOLUME_ENTRY_SIZE, "volumes")?;

        let mut volumes = HashMap::with_capacity(vol_count);
        for i in 0..vol_count {
            let vbase = vol_start + i * VOLUME_ENTRY_SIZE;
            let name_len = read_u32_le(data, vbase)? as usize;
            let name_rel = read_i64_le(data, vbase + 8)?;
            let vol_id = read_u64_le(data, vbase + 16)?;
            let vname = read_rel_cstr(data, vbase, name_rel, name_len)?;
            volumes.insert(vol_id, vname);
        }

        let mut nodes: HashMap<u64, (String, u64)> = HashMap::with_capacity(res_count);
        for i in 0..res_count {
            let nbase = res_start + i * RESOURCE_ENTRY_SIZE;
            let name_len = read_u32_le(data, nbase)? as usize;
            let name_rel = read_i64_le(data, nbase + 8)?;
            let res_id = read_u64_le(data, nbase + 16)?;
            let parent_id = read_u64_le(data, nbase + 24)?;
            let nname = read_rel_cstr(data, nbase, name_rel, name_len)?;
            nodes.insert(res_id, (nname, parent_id));
        }

        let mut files = Vec::with_capacity(fi_count);
        for i in 0..fi_count {
            let fbase = fi_start + i * FILE_INFO_ENTRY_SIZE;
            let resource_id = read_u64_le(data, fbase)?;
            let volume_id = read_u64_le(data, fbase + 8)?;
            let offset = read_u64_le(data, fbase + 16)?;
            let compression_info = read_u64_le(data, fbase + 24)?;
            let compressed_size = read_u32_le(data, fbase + 32)?;
            let crc32 = read_u32_le(data, fbase + 36)?;
            let unpacked_size = read_u32_le(data, fbase + 40)?;

            let compression = CompressionMethod::from_raw(compression_info)?;
            let volume_name = volumes
                .get(&volume_id)
                .cloned()
                .ok_or_else(|| Error::VolumeNotFound(format!("0x{volume_id:016x}")))?;
            let path = reconstruct_path(&nodes, resource_id)?;

            files.push(IdxFileInfo {
                path,
                resource_id,
                volume_id,
                volume_name,
                offset,
                compression,
                compressed_size,
                crc32,
                unpacked_size,
            });
        }

        Ok(Self { volumes, files })
    }
}

fn reconstruct_path(nodes: &HashMap<u64, (String, u64)>, resource_id: u64) -> Result<String> {
    let mut parts = Vec::new();
    let mut cur = resource_id;
    let mut visited = HashSet::new();

    while let Some((name, parent_id)) = nodes.get(&cur) {
        if !visited.insert(cur) {
            return Err(Error::InvalidIdx(format!(
                "Cycle detected in resource parent chain at 0x{cur:016x}"
            )));
        }
        if !name.is_empty() {
            parts.push(name.as_str());
        }
        if *parent_id == cur || !nodes.contains_key(parent_id) {
            break;
        }
        cur = *parent_id;
    }

    if parts.is_empty() {
        return Err(Error::InvalidIdx(format!(
            "Missing resource node for file resource_id 0x{resource_id:016x}"
        )));
    }

    parts.reverse();
    Ok(parts.join("/"))
}

/// Normalizes a game resource path for lookup (`\` -> `/`, trims leading `/` and optional `res/`).
pub fn normalize_resource_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim_start_matches('/');
    let stripped = trimmed
        .strip_prefix("res/")
        .or_else(|| trimmed.strip_prefix("RES/"))
        .unwrap_or(trimmed);
    stripped.to_ascii_lowercase()
}

/// Aggregated lookup index over one or more parsed [`IdxArchive`] files.
#[derive(Debug, Default, Clone)]
pub struct PfsIndex {
    entries: HashMap<String, IdxFileInfo>,
}

impl PfsIndex {
    /// Creates an empty [`PfsIndex`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts all entries from a parsed [`IdxArchive`].
    pub fn insert_archive(&mut self, archive: IdxArchive) {
        for info in archive.files {
            let key = normalize_resource_path(&info.path);
            self.entries.insert(key, info);
        }
    }

    /// Looks up a file entry by resource path (case-insensitive, normalized).
    pub fn get(&self, path: &str) -> Option<&IdxFileInfo> {
        let key = normalize_resource_path(path);
        self.entries.get(&key)
    }

    /// Returns all entries whose normalized path matches a glob pattern, sorted by path.
    pub fn match_glob(&self, pattern: &str) -> Vec<&IdxFileInfo> {
        let pat = normalize_resource_path(pattern);
        let mut matched: Vec<&IdxFileInfo> = self
            .entries
            .iter()
            .filter(|(k, _)| glob_match::glob_match(&pat, k))
            .map(|(_, v)| v)
            .collect();
        matched.sort_by(|a, b| a.path.cmp(&b.path));
        matched
    }

    /// Iterates over all indexed [`IdxFileInfo`] entries.
    pub fn iter(&self) -> impl Iterator<Item = &IdxFileInfo> {
        self.entries.values()
    }

    /// Returns the number of indexed entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no entries have been indexed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
