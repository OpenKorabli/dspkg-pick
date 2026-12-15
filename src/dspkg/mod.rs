use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::AddAssign;

use gc_download::remote_file::RemoteFile;
use sevenz_rust2::{Archive, BlockDecoder, EncoderMethod, Password};

use crate::error::{Error, Result};

const HEADER_BLOCK_SIZE: u64 = 256 * 1024;
const STREAM_READ_BUF_SIZE: usize = 64 * 1024;

/// Cumulative HTTP transfer statistics recorded during remote operations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferStats {
    /// Number of HTTP Range requests issued.
    pub http_requests: u64,
    /// Total compressed/raw bytes downloaded over HTTP.
    pub bytes_downloaded: u64,
}

impl AddAssign for TransferStats {
    fn add_assign(&mut self, rhs: Self) {
        self.http_requests += rhs.http_requests;
        self.bytes_downloaded += rhs.bytes_downloaded;
    }
}

/// Byte interval inside a file stored in a remote `.dspkg` archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteInterval {
    /// Caller-assigned identifier returned as the key in [`RemoteDspkg::extract_ranges`].
    pub id: usize,
    /// Starting byte offset inside the uncompressed archive entry.
    pub offset: u64,
    /// Number of bytes to read starting at `offset`.
    pub size: u64,
}

struct UncachedRangeReader<'a> {
    rf: &'a mut RemoteFile,
    pos: u64,
    buf_start: u64,
    buf: Vec<u8>,
    chunk_size: usize,
    max_fetch_end: Option<u64>,
    bytes_downloaded: u64,
}

impl<'a> UncachedRangeReader<'a> {
    fn new(
        rf: &'a mut RemoteFile,
        initial_pos: u64,
        chunk_size: usize,
        max_fetch_end: Option<u64>,
    ) -> Self {
        Self {
            rf,
            pos: initial_pos,
            buf_start: 0,
            buf: Vec::new(),
            chunk_size: chunk_size.max(4096),
            max_fetch_end,
            bytes_downloaded: 0,
        }
    }

    fn effective_limit(&self) -> u64 {
        let file_size = self.rf.file_size();
        match self.max_fetch_end {
            Some(end) => end.min(file_size),
            None => file_size,
        }
    }
}

impl Read for UncachedRangeReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let limit = self.effective_limit();
        if self.pos >= limit {
            return Ok(0);
        }

        let buf_end = self.buf_start.saturating_add(self.buf.len() as u64);
        if self.pos < self.buf_start || self.pos >= buf_end {
            let fetch_start = self.pos;
            let remain = limit - fetch_start;
            let fetch_len = remain.min(self.chunk_size as u64);
            if fetch_len == 0 {
                return Ok(0);
            }
            let data = self
                .rf
                .fetch_range(fetch_start, fetch_len)
                .map_err(io::Error::other)?;
            self.bytes_downloaded += data.len() as u64;
            if data.is_empty() {
                return Ok(0);
            }
            self.buf_start = fetch_start;
            self.buf = data;
        }

        let off = (self.pos - self.buf_start) as usize;
        let avail = self.buf.len().saturating_sub(off);
        if avail == 0 {
            return Ok(0);
        }
        let to_copy = out.len().min(avail).min((limit - self.pos) as usize);
        out[..to_copy].copy_from_slice(&self.buf[off..off + to_copy]);
        self.pos += to_copy as u64;
        Ok(to_copy)
    }
}

impl Seek for UncachedRangeReader<'_> {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let file_size = self.rf.file_size() as i128;
        let target: i128 = match style {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::End(off) => file_size + off as i128,
            SeekFrom::Current(off) => self.pos as i128 + off as i128,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Attempted to seek before start of remote file",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

/// Normalizes an archive entry path (`\` -> `/` and strips leading `/`).
pub fn normalize_archive_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches('/').to_string()
}

/// Handle to a remote `.dspkg` (7z) archive backed by HTTP Range requests.
pub struct RemoteDspkg {
    url: String,
    rf: RemoteFile,
    archive: Archive,
    entry_map: HashMap<String, usize>,
    stats: TransferStats,
    chunk_size: usize,
}

impl RemoteDspkg {
    /// Opens a remote `.dspkg` archive and reads only its 7z directory header.
    pub fn open(url: &str, chunk_size: usize) -> Result<Self> {
        let mut rf = RemoteFile::new(url).map_err(|e| Error::RemoteIo(e.to_string()))?;
        let reqs_before = rf.requests;
        let archive = Archive::read(&mut rf, &Password::empty())
            .map_err(|e| Error::SevenZ(e.to_string()))?;
        let header_reqs = rf.requests.saturating_sub(reqs_before);
        let header_bytes = header_reqs
            .saturating_mul(HEADER_BLOCK_SIZE)
            .min(rf.file_size());

        let mut entry_map = HashMap::with_capacity(archive.files.len());
        for (idx, entry) in archive.files.iter().enumerate() {
            let norm = normalize_archive_path(&entry.name);
            entry_map.insert(norm.to_ascii_lowercase(), idx);
        }

        Ok(Self {
            url: url.to_string(),
            rf,
            archive,
            entry_map,
            stats: TransferStats {
                http_requests: header_reqs,
                bytes_downloaded: header_bytes,
            },
            chunk_size: chunk_size.max(4096),
        })
    }

    /// Returns the remote `.dspkg` URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns all parsed 7z archive entries from the header.
    pub fn entries(&self) -> &[sevenz_rust2::ArchiveEntry] {
        &self.archive.files
    }

    /// Finds an entry index by normalized, case-insensitive archive path.
    pub fn find_entry(&self, path: &str) -> Option<usize> {
        let norm = normalize_archive_path(path).to_ascii_lowercase();
        self.entry_map.get(&norm).copied()
    }

    /// Returns cumulative transfer statistics for this [`RemoteDspkg`] handle.
    pub fn stats(&self) -> TransferStats {
        self.stats
    }

    /// Extracts an entire archive entry by path, downloading only its containing 7z block.
    pub fn extract_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let file_idx = self
            .find_entry(path)
            .ok_or_else(|| Error::ResourceNotFound(path.to_string()))?;
        let file = &self.archive.files[file_idx];
        if !file.has_stream || file.size == 0 {
            return Ok(Vec::new());
        }

        let target_name = file.name.clone();
        let target_size = file.size;
        let block_index = self
            .archive
            .stream_map
            .file_block_index
            .get(file_idx)
            .copied()
            .flatten()
            .ok_or_else(|| Error::SevenZ(format!("No block mapped for '{}'", path)))?;

        let (abs_pack_offset, pack_size) = self.block_pack_bounds(block_index)?;

        let reqs_before = self.rf.requests;
        let mut reader = UncachedRangeReader::new(
            &mut self.rf,
            abs_pack_offset,
            self.chunk_size,
            Some(abs_pack_offset.saturating_add(pack_size)),
        );

        let mut out: Option<Vec<u8>> = None;
        BlockDecoder::new(
            1,
            block_index,
            &self.archive,
            &Password::empty(),
            &mut reader,
        )
        .for_each_entries(&mut |entry, entry_reader| {
            if entry.name == target_name {
                let mut buf = Vec::with_capacity(target_size as usize);
                entry_reader.read_to_end(&mut buf)?;
                out = Some(buf);
                Ok(false)
            } else {
                io::copy(entry_reader, &mut io::sink())?;
                Ok(true)
            }
        })
        .map_err(|e| Error::SevenZ(e.to_string()))?;

        let downloaded = reader.bytes_downloaded;
        let reqs_delta = self.rf.requests.saturating_sub(reqs_before);
        self.stats.http_requests += reqs_delta;
        self.stats.bytes_downloaded += downloaded;

        out.ok_or_else(|| Error::ResourceNotFound(path.to_string()))
    }

    /// Extracts one or more byte intervals from a file inside the `.dspkg` archive.
    ///
    /// - For uncompressed (`Copy`) 7z blocks, fetches exact byte ranges directly.
    /// - For compressed (e.g. LZMA2) 7z blocks, streams compressed chunks only up to
    ///   `max(offset + size)` and stops decompression immediately once all requested
    ///   intervals are populated.
    pub fn extract_ranges(
        &mut self,
        path: &str,
        ranges: &[ByteInterval],
    ) -> Result<HashMap<usize, Vec<u8>>> {
        let mut results: HashMap<usize, Vec<u8>> = HashMap::with_capacity(ranges.len());
        if ranges.is_empty() {
            return Ok(results);
        }

        let file_idx = self
            .find_entry(path)
            .ok_or_else(|| Error::ResourceNotFound(path.to_string()))?;
        let file = &self.archive.files[file_idx];

        let mut max_end: u64 = 0;
        for r in ranges {
            let end = r.offset.checked_add(r.size).ok_or_else(|| {
                Error::SevenZ(format!("Interval overflow for '{}' id={}", path, r.id))
            })?;
            if end > file.size {
                return Err(Error::SevenZ(format!(
                    "Requested interval {}..{} exceeds '{}' size {}",
                    r.offset, end, path, file.size
                )));
            }
            if end > max_end {
                max_end = end;
            }
            results.insert(r.id, Vec::with_capacity(r.size as usize));
        }

        if max_end == 0 || !file.has_stream || file.size == 0 {
            return Ok(results);
        }

        let target_name = file.name.clone();
        let block_index = self
            .archive
            .stream_map
            .file_block_index
            .get(file_idx)
            .copied()
            .flatten()
            .ok_or_else(|| Error::SevenZ(format!("No block mapped for '{}'", path)))?;

        let block = &self.archive.blocks[block_index];
        let (abs_pack_offset, pack_size) = self.block_pack_bounds(block_index)?;

        let is_copy_only = block.coders.len() == 1
            && block.coders[0].encoder_method_id() == EncoderMethod::ID_COPY;

        if is_copy_only {
            let first_file_in_block = *self
                .archive
                .stream_map
                .block_first_file_index
                .get(block_index)
                .ok_or_else(|| Error::SevenZ("Missing block_first_file_index".into()))?;
            let in_block_offset: u64 = self.archive.files[first_file_in_block..file_idx]
                .iter()
                .filter(|f| f.has_stream)
                .map(|f| f.size)
                .sum();

            for r in ranges {
                if r.size == 0 {
                    continue;
                }
                let abs_start = abs_pack_offset + in_block_offset + r.offset;
                let reqs_before = self.rf.requests;
                let data = self
                    .rf
                    .fetch_range(abs_start, r.size)
                    .map_err(|e| Error::RemoteIo(e.to_string()))?;
                self.stats.http_requests += self.rf.requests.saturating_sub(reqs_before);
                self.stats.bytes_downloaded += data.len() as u64;
                if data.len() as u64 != r.size {
                    return Err(Error::RemoteIo(format!(
                        "Short range read for '{}': expected {}, got {}",
                        path,
                        r.size,
                        data.len()
                    )));
                }
                results.insert(r.id, data);
            }
            return Ok(results);
        }

        let reqs_before = self.rf.requests;
        let mut reader = UncachedRangeReader::new(
            &mut self.rf,
            abs_pack_offset,
            self.chunk_size,
            Some(abs_pack_offset.saturating_add(pack_size)),
        );

        let mut found = false;
        let mut err_out: Option<Error> = None;
        BlockDecoder::new(
            1,
            block_index,
            &self.archive,
            &Password::empty(),
            &mut reader,
        )
        .for_each_entries(&mut |entry, entry_reader| {
            if entry.name != target_name {
                io::copy(entry_reader, &mut io::sink())?;
                return Ok(true);
            }
            found = true;
            let mut buf = vec![0u8; STREAM_READ_BUF_SIZE];
            let mut cursor: u64 = 0;

            while cursor < max_end {
                let n = entry_reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let chunk_start = cursor;
                let chunk_end = cursor + n as u64;
                for r in ranges {
                    if r.size == 0 {
                        continue;
                    }
                    let r_start = r.offset;
                    let r_end = r.offset + r.size;
                    let ov_start = chunk_start.max(r_start);
                    let ov_end = chunk_end.min(r_end);
                    if ov_start < ov_end {
                        let s = (ov_start - chunk_start) as usize;
                        let e = (ov_end - chunk_start) as usize;
                        if let Some(dst) = results.get_mut(&r.id) {
                            dst.extend_from_slice(&buf[s..e]);
                        }
                    }
                }
                cursor = chunk_end;
            }

            if cursor < max_end {
                err_out = Some(Error::SevenZ(format!(
                    "Unexpected EOF while streaming '{}' at {}/{}",
                    path, cursor, max_end
                )));
            }
            Ok(false)
        })
        .map_err(|e| Error::SevenZ(e.to_string()))?;

        let downloaded = reader.bytes_downloaded;
        self.stats.http_requests += self.rf.requests.saturating_sub(reqs_before);
        self.stats.bytes_downloaded += downloaded;

        if let Some(e) = err_out {
            return Err(e);
        }
        if !found {
            return Err(Error::ResourceNotFound(path.to_string()));
        }
        for r in ranges {
            let got = results.get(&r.id).map(|v| v.len() as u64).unwrap_or(0);
            if got != r.size {
                return Err(Error::SevenZ(format!(
                    "Incomplete interval id={} for '{}': expected {}, got {}",
                    r.id, path, r.size, got
                )));
            }
        }

        Ok(results)
    }

    fn block_pack_bounds(&self, block_index: usize) -> Result<(u64, u64)> {
        let pack_index = *self
            .archive
            .stream_map
            .block_first_pack_stream_index()
            .get(block_index)
            .ok_or_else(|| Error::SevenZ("Missing block_first_pack_stream_index".into()))?;
        let pack_offset = *self
            .archive
            .stream_map
            .pack_stream_offsets()
            .get(pack_index)
            .ok_or_else(|| Error::SevenZ("Missing pack_stream_offset".into()))?;
        let pack_size = *self
            .archive
            .pack_sizes()
            .get(pack_index)
            .ok_or_else(|| Error::SevenZ("Missing pack_size".into()))?;
        let abs_pack_offset = sevenz_rust2::SIGNATURE_HEADER_SIZE
            .checked_add(self.archive.pack_pos())
            .and_then(|v| v.checked_add(pack_offset))
            .ok_or_else(|| Error::SevenZ("Block pack offset overflow".into()))?;
        Ok((abs_pack_offset, pack_size))
    }
}
