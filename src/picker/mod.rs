use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use gc_download::api::{get_manifest, resolve_game};
use gc_download::types::{Backend, Game, Manifest};

use crate::dspkg::{normalize_archive_path, ByteInterval, RemoteDspkg, TransferStats};
use crate::error::{Error, Result};
use crate::pfs::decoder::decode_resource;
use crate::pfs::idx::{normalize_resource_path, CompressionMethod, IdxArchive, IdxFileInfo, PfsIndex};

const DEFAULT_STREAM_CHUNK_SIZE: usize = 1024 * 1024;

/// Supported GameCenter distribution targets.
#[derive(Debug, Clone)]
pub enum GameTarget {
    /// Mir Korabley (`LGC`, `MK.RU.PRODUCTION`).
    MirKorabley,
    /// World of Warships (`WGC`, `WOWS.WW.PRODUCTION`) with optional mirror (`"asia"`, `"na"`).
    Wows {
        /// Optional WGC mirror region (defaults to EU when `None`).
        mirror: Option<String>,
    },
    /// World of Warships China (`Cn360`, `WOWS.CN.PRODUCTION`).
    WowsCn,
    /// Custom GameCenter backend, application ID, and optional mirror.
    Custom {
        /// GameCenter backend provider.
        backend: Backend,
        /// Application identifier (e.g. `MK.RU.PRODUCTION`).
        app_id: String,
        /// Optional regional mirror name.
        mirror: Option<String>,
    },
}

impl GameTarget {
    /// Returns the `(Backend, app_id, mirror)` tuple used by `gc_download`.
    pub fn resolve_params(&self) -> (Backend, &str, Option<&str>) {
        match self {
            GameTarget::MirKorabley => (Backend::Lgc, "MK.RU.PRODUCTION", None),
            GameTarget::Wows { mirror } => (Backend::Wgc, "WOWS.WW.PRODUCTION", mirror.as_deref()),
            GameTarget::WowsCn => (Backend::Cn360, "WOWS.CN.PRODUCTION", None),
            GameTarget::Custom {
                backend,
                app_id,
                mirror,
            } => (*backend, app_id.as_str(), mirror.as_deref()),
        }
    }
}

/// Configuration options for [`GamePicker`].
#[derive(Debug, Clone)]
pub struct PickerOptions {
    /// Restrict inspection to specific `.dspkg` part names (e.g. `client`, `sdcontent`, `locale`, `hotfix`).
    pub parts: Option<Vec<String>>,
    /// Override the build number under `bin/<build>/`; `None` auto-selects the highest build.
    pub build: Option<u64>,
    /// Verify uncompressed CRC32 checksums against `.idx` metadata when extracting `.pkg` payloads.
    pub verify_crc32: bool,
    /// Chunk size (in bytes) per HTTP Range request when streaming compressed 7z blocks.
    pub stream_chunk_size: usize,
}

impl Default for PickerOptions {
    fn default() -> Self {
        Self {
            parts: None,
            build: None,
            verify_crc32: true,
            stream_chunk_size: DEFAULT_STREAM_CHUNK_SIZE,
        }
    }
}

/// Storage location of a game resource across remote `.dspkg` archives.
#[derive(Debug, Clone)]
pub enum ResourceLocation {
    /// Stored directly as a loose entry inside a `.dspkg` archive.
    Loose {
        /// Patch part name (e.g. `locale`, `client`).
        part: String,
        /// Entry path inside the `.dspkg` 7z archive.
        archive_path: String,
    },
    /// Packed inside a `.pkg` volume referenced by an `.idx` archive.
    Packed {
        /// Patch part name hosting the `.pkg` volume.
        part: String,
        /// Source `.idx` filename (e.g. `basecontent.idx`).
        idx_name: String,
        /// Backing `.pkg` volume name (e.g. `basecontent_0001.pkg`).
        volume_name: String,
        /// Byte offset of the payload inside the uncompressed `.pkg` volume.
        offset: u64,
        /// Compressed payload size inside the `.pkg` volume.
        compressed_size: u32,
        /// Uncompressed resource size in bytes.
        unpacked_size: u32,
        /// Compression codec used inside the `.pkg` volume.
        compression: CompressionMethod,
    },
}

/// Summary metadata for a resource discovered via [`GamePicker::list_resources`].
#[derive(Debug, Clone)]
pub struct ResourceEntry {
    /// Normalized relative game resource path.
    pub path: String,
    /// Uncompressed file size in bytes.
    pub unpacked_size: u64,
    /// Archive/volume location metadata.
    pub location: ResourceLocation,
}

/// Extracted resource payload and its source metadata.
#[derive(Debug, Clone)]
pub struct ExtractedFile {
    /// Normalized relative game resource path.
    pub path: String,
    /// Decompressed resource bytes.
    pub data: Vec<u8>,
    /// Source archive/volume location metadata.
    pub location: ResourceLocation,
}

/// Batch extraction result together with network transfer statistics.
#[derive(Debug, Clone)]
pub struct ExtractResult {
    /// Extracted files in the requested order (or matched order for glob queries).
    pub files: Vec<ExtractedFile>,
    /// Transfer statistics incurred by this extraction call.
    pub stats: TransferStats,
}

/// Descriptor for an `.idx` index file discovered inside a `.dspkg` part.
#[derive(Debug, Clone)]
pub struct IdxDescriptor {
    /// Patch part name containing this `.idx` file.
    pub part: String,
    /// Entry path inside the `.dspkg` archive.
    pub archive_path: String,
    /// `.idx` filename (e.g. `basecontent.idx`).
    pub idx_name: String,
    /// Build number parsed from `bin/<build>/idx/...`, if present.
    pub build: Option<u64>,
    /// Compressed byte size inside the `.dspkg` archive.
    pub compressed_size: u64,
    /// Uncompressed byte size of the `.idx` file.
    pub uncompressed_size: u64,
}

struct PartSource {
    part_name: String,
    url: String,
    total_size: u64,
    archive: Option<RemoteDspkg>,
}

struct LooseEntry {
    part_name: String,
    archive_path: String,
    rel_path: String,
    size: u64,
}

struct PickerInner {
    options: PickerOptions,
    parts: Vec<PartSource>,
    loaded_idx_paths: HashSet<(String, String)>,
    index: PfsIndex,
    idx_origin: HashMap<String, (String, String)>,
    loose_cache: HashMap<String, LooseEntry>,
    volume_part_cache: HashMap<String, String>,
    cumulative_stats: TransferStats,
}

impl PickerInner {
    fn ensure_part_opened(&mut self, part_idx: usize) -> Result<TransferStats> {
        if self.parts[part_idx].archive.is_some() {
            return Ok(TransferStats::default());
        }
        let url = self.parts[part_idx].url.clone();
        let dspkg = RemoteDspkg::open(&url, self.options.stream_chunk_size)?;
        let open_stats = dspkg.stats();
        self.cumulative_stats += open_stats;

        let part_name = self.parts[part_idx].part_name.clone();
        let active_build = self.options.build.or_else(|| detect_max_build(&dspkg));

        for entry in dspkg.entries() {
            if entry.is_directory || !entry.has_stream {
                continue;
            }
            let norm = normalize_archive_path(&entry.name);
            let lower = norm.to_ascii_lowercase();

            if let Some(rest) = lower.strip_prefix("res_packages/") {
                if rest.ends_with(".pkg") {
                    self.volume_part_cache
                        .entry(rest.to_string())
                        .or_insert_with(|| part_name.clone());
                }
            }

            if let Some((build, rel)) = split_bin_res(&norm) {
                if active_build.is_none_or(|b| b == build) {
                    let key = normalize_resource_path(rel);
                    let rel_path = rel.trim_start_matches('/').to_string();
                    self.loose_cache.entry(key).or_insert_with(|| LooseEntry {
                        part_name: part_name.clone(),
                        archive_path: norm.clone(),
                        rel_path,
                        size: entry.size,
                    });
                }
            } else if !lower.starts_with("bin/") && !lower.starts_with("res_packages/") {
                let key = normalize_resource_path(&norm);
                self.loose_cache.entry(key).or_insert_with(|| LooseEntry {
                    part_name: part_name.clone(),
                    archive_path: norm.clone(),
                    rel_path: norm.clone(),
                    size: entry.size,
                });
            }
        }

        self.parts[part_idx].archive = Some(dspkg);
        Ok(open_stats)
    }

    fn collect_idx_descriptors(&mut self, run_stats: &mut TransferStats) -> Result<Vec<IdxDescriptor>> {
        let mut out = Vec::new();
        for i in 0..self.parts.len() {
            *run_stats += self.ensure_part_opened(i)?;
            let part_name = self.parts[i].part_name.clone();
            let dspkg = self.parts[i].archive.as_ref().expect("part just opened");
            let active_build = self.options.build.or_else(|| detect_max_build(dspkg));

            for entry in dspkg.entries() {
                if entry.is_directory || !entry.has_stream {
                    continue;
                }
                let norm = normalize_archive_path(&entry.name);
                let lower = norm.to_ascii_lowercase();
                if !lower.ends_with(".idx") {
                    continue;
                }
                let build = extract_build(&lower);
                if let (Some(sel), Some(b)) = (active_build, build) {
                    if sel != b {
                        continue;
                    }
                }
                let idx_name = norm
                    .rsplit('/')
                    .next()
                    .unwrap_or(&norm)
                    .to_string();
                out.push(IdxDescriptor {
                    part: part_name.clone(),
                    archive_path: norm,
                    idx_name,
                    build,
                    compressed_size: entry.compressed_size,
                    uncompressed_size: entry.size,
                });
            }
        }
        Ok(out)
    }

    fn load_idx_descriptor(
        &mut self,
        desc: &IdxDescriptor,
        run_stats: &mut TransferStats,
    ) -> Result<()> {
        let cache_key = (desc.part.clone(), desc.archive_path.to_ascii_lowercase());
        if self.loaded_idx_paths.contains(&cache_key) {
            return Ok(());
        }
        let part_idx = self
            .parts
            .iter()
            .position(|p| p.part_name == desc.part)
            .ok_or_else(|| Error::GameCenter(format!("Unknown part '{}'", desc.part)))?;
        *run_stats += self.ensure_part_opened(part_idx)?;

        let dspkg = self.parts[part_idx].archive.as_mut().expect("opened");
        let before = dspkg.stats();
        let bytes = dspkg.extract_file(&desc.archive_path)?;
        let after = dspkg.stats();
        let delta = TransferStats {
            http_requests: after.http_requests.saturating_sub(before.http_requests),
            bytes_downloaded: after.bytes_downloaded.saturating_sub(before.bytes_downloaded),
        };
        *run_stats += delta;
        self.cumulative_stats += delta;

        let parsed = IdxArchive::parse(&bytes)?;
        for info in &parsed.files {
            let norm_key = normalize_resource_path(&info.path);
            self.idx_origin
                .insert(norm_key, (desc.part.clone(), desc.idx_name.clone()));
            let vol_lower = info.volume_name.to_ascii_lowercase();
            self.volume_part_cache
                .entry(vol_lower)
                .or_insert_with(|| desc.part.clone());
        }
        self.index.insert_archive(parsed);
        self.loaded_idx_paths.insert(cache_key);
        Ok(())
    }

    fn find_part_for_volume(
        &mut self,
        volume_name: &str,
        preferred_part: &str,
        run_stats: &mut TransferStats,
    ) -> Result<usize> {
        let vol_archive_path = format!("res_packages/{}", volume_name);
        if let Some(idx) = self.parts.iter().position(|p| p.part_name == preferred_part) {
            *run_stats += self.ensure_part_opened(idx)?;
            if self.parts[idx]
                .archive
                .as_ref()
                .is_some_and(|a| a.find_entry(&vol_archive_path).is_some())
            {
                return Ok(idx);
            }
        }
        let vol_lower = volume_name.to_ascii_lowercase();
        if let Some(cached_part) = self.volume_part_cache.get(&vol_lower).cloned() {
            if let Some(idx) = self.parts.iter().position(|p| p.part_name == cached_part) {
                *run_stats += self.ensure_part_opened(idx)?;
                if self.parts[idx]
                    .archive
                    .as_ref()
                    .is_some_and(|a| a.find_entry(&vol_archive_path).is_some())
                {
                    return Ok(idx);
                }
            }
        }
        for i in 0..self.parts.len() {
            *run_stats += self.ensure_part_opened(i)?;
            if self.parts[i]
                .archive
                .as_ref()
                .is_some_and(|a| a.find_entry(&vol_archive_path).is_some())
            {
                return Ok(i);
            }
        }
        Err(Error::VolumeNotFound(volume_name.to_string()))
    }

    fn extract_files(&mut self, paths: &[String]) -> Result<ExtractResult> {
        let mut run_stats = TransferStats::default();
        if paths.is_empty() {
            return Ok(ExtractResult {
                files: Vec::new(),
                stats: run_stats,
            });
        }

        let mut remaining_keys: Vec<(String, String)> = paths
            .iter()
            .map(|p| (p.clone(), normalize_resource_path(p)))
            .collect();

        let mut extracted_map: HashMap<String, ExtractedFile> = HashMap::new();

        // Phase 1: Check loose files starting from smallest parts (e.g., hotfix, locale)
        // before touching huge client/sdcontent parts.
        for i in 0..self.parts.len() {
            let pending_any = remaining_keys
                .iter()
                .any(|(_, k)| !extracted_map.contains_key(k));
            if !pending_any {
                break;
            }
            // Only eagerly open small parts (< 256 MiB) in Phase 1; if already open, check too.
            if self.parts[i].archive.is_none() && self.parts[i].total_size > 256 * 1024 * 1024 {
                continue;
            }
            run_stats += self.ensure_part_opened(i)?;
            let part_name = self.parts[i].part_name.clone();

            let mut to_extract_loose: Vec<(String, String, String)> = Vec::new();
            for (_, key) in &remaining_keys {
                if extracted_map.contains_key(key) {
                    continue;
                }
                if let Some(le) = self.loose_cache.get(key) {
                    if le.part_name == part_name {
                        to_extract_loose.push((
                            key.clone(),
                            le.archive_path.clone(),
                            le.rel_path.clone(),
                        ));
                    }
                }
            }

            if !to_extract_loose.is_empty() {
                let dspkg = self.parts[i].archive.as_mut().expect("opened");
                for (key, arch_path, rel_path) in to_extract_loose {
                    let before = dspkg.stats();
                    let data = dspkg.extract_file(&arch_path)?;
                    let after = dspkg.stats();
                    let delta = TransferStats {
                        http_requests: after.http_requests.saturating_sub(before.http_requests),
                        bytes_downloaded: after
                            .bytes_downloaded
                            .saturating_sub(before.bytes_downloaded),
                    };
                    run_stats += delta;
                    self.cumulative_stats += delta;
                    extracted_map.insert(
                        key,
                        ExtractedFile {
                            path: rel_path,
                            data,
                            location: ResourceLocation::Loose {
                                part: part_name.clone(),
                                archive_path: arch_path,
                            },
                        },
                    );
                }
            }
        }

        // Phase 2: Check already-cached PFS index, then lazily load ranked .idx files
        // until all remaining targets are resolved.
        let mut unresolved: Vec<String> = remaining_keys
            .iter()
            .filter(|(_, k)| !extracted_map.contains_key(k) && self.index.get(k).is_none())
            .map(|(_, k)| k.clone())
            .collect();

        if !unresolved.is_empty() {
            let mut idx_descs = self.collect_idx_descriptors(&mut run_stats)?;

            // Check loose cache again in case Phase 2 opened large parts that contain loose files.
            let mut newly_loose: Vec<(String, String, String, String)> = Vec::new();
            for key in &unresolved {
                if let Some(le) = self.loose_cache.get(key) {
                    newly_loose.push((
                        key.clone(),
                        le.part_name.clone(),
                        le.archive_path.clone(),
                        le.rel_path.clone(),
                    ));
                }
            }
            for (key, l_part, arch_path, rel_path) in newly_loose {
                let part_idx = self
                    .parts
                    .iter()
                    .position(|p| p.part_name == l_part)
                    .ok_or_else(|| Error::GameCenter(format!("Missing part {l_part}")))?;
                let dspkg = self.parts[part_idx].archive.as_mut().expect("opened");
                let before = dspkg.stats();
                let data = dspkg.extract_file(&arch_path)?;
                let after = dspkg.stats();
                let delta = TransferStats {
                    http_requests: after.http_requests.saturating_sub(before.http_requests),
                    bytes_downloaded: after
                        .bytes_downloaded
                        .saturating_sub(before.bytes_downloaded),
                };
                run_stats += delta;
                self.cumulative_stats += delta;
                extracted_map.insert(
                    key,
                    ExtractedFile {
                        path: rel_path,
                        data,
                        location: ResourceLocation::Loose {
                            part: l_part,
                            archive_path: arch_path,
                        },
                    },
                );
            }

            unresolved.retain(|k| !extracted_map.contains_key(k) && self.index.get(k).is_none());

            if !unresolved.is_empty() {
                idx_descs.sort_by_key(|d| score_idx_candidate(d, &unresolved));
                for desc in idx_descs {
                    if unresolved.is_empty() {
                        break;
                    }
                    self.load_idx_descriptor(&desc, &mut run_stats)?;
                    unresolved.retain(|k| self.index.get(k).is_none());
                }
            }
        }

        // Verify all requested paths exist before transferring .pkg payloads.
        let mut packed_targets: Vec<(String, IdxFileInfo, String, String)> = Vec::new();
        for (orig, key) in &mut remaining_keys {
            if extracted_map.contains_key(key) {
                continue;
            }
            let info = self
                .index
                .get(key)
                .cloned()
                .ok_or_else(|| Error::ResourceNotFound(orig.clone()))?;
            let (part_name, idx_name) = self
                .idx_origin
                .get(key)
                .cloned()
                .unwrap_or_else(|| (String::new(), String::new()));
            packed_targets.push((key.clone(), info, part_name, idx_name));
        }

        struct PackedTarget {
            id: usize,
            key: String,
            info: IdxFileInfo,
            idx_name: String,
        }

        // Phase 3: Group by (part, volume_name), sort by offset, fetch minimal byte ranges
        // per volume, and decode each resource.
        let mut grouped: BTreeMap<(usize, String), Vec<PackedTarget>> = BTreeMap::new();
        for (idx_in_list, (key, info, pref_part, idx_name)) in
            packed_targets.into_iter().enumerate()
        {
            let part_idx = self.find_part_for_volume(&info.volume_name, &pref_part, &mut run_stats)?;
            grouped
                .entry((part_idx, info.volume_name.clone()))
                .or_default()
                .push(PackedTarget {
                    id: idx_in_list,
                    key,
                    info,
                    idx_name,
                });
        }

        for ((part_idx, volume_name), mut items) in grouped {
            items.sort_by_key(|item| item.info.offset);
            let intervals: Vec<ByteInterval> = items
                .iter()
                .map(|item| ByteInterval {
                    id: item.id,
                    offset: item.info.offset,
                    size: item.info.compressed_size as u64,
                })
                .collect();

            let part_name = self.parts[part_idx].part_name.clone();
            let vol_archive_path = format!("res_packages/{}", volume_name);
            let dspkg = self.parts[part_idx].archive.as_mut().expect("opened");
            let before = dspkg.stats();
            let mut raw_chunks = dspkg.extract_ranges(&vol_archive_path, &intervals)?;
            let after = dspkg.stats();
            let delta = TransferStats {
                http_requests: after.http_requests.saturating_sub(before.http_requests),
                bytes_downloaded: after.bytes_downloaded.saturating_sub(before.bytes_downloaded),
            };
            run_stats += delta;
            self.cumulative_stats += delta;

            for item in items {
                let raw = raw_chunks
                    .remove(&item.id)
                    .ok_or_else(|| Error::ResourceNotFound(item.info.path.clone()))?;
                let expected_crc = if self.options.verify_crc32 {
                    Some(item.info.crc32)
                } else {
                    None
                };
                let data = decode_resource(
                    &raw,
                    item.info.compression,
                    item.info.unpacked_size,
                    expected_crc,
                )?;
                let path = item.info.path.clone();
                let loc = ResourceLocation::Packed {
                    part: part_name.clone(),
                    idx_name: item.idx_name,
                    volume_name: volume_name.clone(),
                    offset: item.info.offset,
                    compressed_size: item.info.compressed_size,
                    unpacked_size: item.info.unpacked_size,
                    compression: item.info.compression,
                };
                extracted_map.insert(
                    item.key,
                    ExtractedFile {
                        path,
                        data,
                        location: loc,
                    },
                );
            }
        }

        let mut files = Vec::with_capacity(remaining_keys.len());
        for (_, key) in remaining_keys {
            if let Some(f) = extracted_map.remove(&key) {
                files.push(f);
            }
        }

        Ok(ExtractResult {
            files,
            stats: run_stats,
        })
    }

    fn extract_glob(&mut self, pattern: &str, idx_filter: Option<&str>) -> Result<ExtractResult> {
        let mut run_stats = TransferStats::default();
        let norm_pat = normalize_resource_path(pattern);

        // Load matching .idx descriptors (this also opens parts and populates loose_cache)
        let descs = self.collect_idx_descriptors(&mut run_stats)?;
        for desc in &descs {
            if let Some(filt) = idx_filter {
                let stem = desc.idx_name.strip_suffix(".idx").unwrap_or(&desc.idx_name);
                if !glob_match::glob_match(filt, &desc.idx_name)
                    && !glob_match::glob_match(filt, stem)
                {
                    continue;
                }
            }
            self.load_idx_descriptor(desc, &mut run_stats)?;
        }

        let mut matched_paths: Vec<String> = Vec::new();
        let mut seen = HashSet::new();

        for key in self.loose_cache.keys() {
            if glob_match::glob_match(&norm_pat, key) && seen.insert(key.clone()) {
                matched_paths.push(key.clone());
            }
        }
        for info in self.index.match_glob(&norm_pat) {
            let key = normalize_resource_path(&info.path);
            if seen.insert(key) {
                matched_paths.push(info.path.clone());
            }
        }

        if matched_paths.is_empty() {
            return Ok(ExtractResult {
                files: Vec::new(),
                stats: run_stats,
            });
        }

        let mut inner_res = self.extract_files(&matched_paths)?;
        inner_res.stats += run_stats;
        Ok(inner_res)
    }

    fn list_resources(&mut self, idx_filter: Option<&str>) -> Result<Vec<ResourceEntry>> {
        let mut run_stats = TransferStats::default();
        let descs = self.collect_idx_descriptors(&mut run_stats)?;
        for desc in &descs {
            if let Some(filt) = idx_filter {
                let stem = desc.idx_name.strip_suffix(".idx").unwrap_or(&desc.idx_name);
                if !glob_match::glob_match(filt, &desc.idx_name)
                    && !glob_match::glob_match(filt, stem)
                {
                    continue;
                }
            }
            self.load_idx_descriptor(desc, &mut run_stats)?;
        }

        let mut out = Vec::new();
        if idx_filter.is_none() {
            for le in self.loose_cache.values() {
                out.push(ResourceEntry {
                    path: le.rel_path.clone(),
                    unpacked_size: le.size,
                    location: ResourceLocation::Loose {
                        part: le.part_name.clone(),
                        archive_path: le.archive_path.clone(),
                    },
                });
            }
        }

        for info in self.index.iter() {
            let key = normalize_resource_path(&info.path);
            if let Some(filt) = idx_filter {
                let (_, idx_name) = self
                    .idx_origin
                    .get(&key)
                    .cloned()
                    .unwrap_or_default();
                let stem = idx_name.strip_suffix(".idx").unwrap_or(&idx_name);
                if !glob_match::glob_match(filt, &idx_name) && !glob_match::glob_match(filt, stem) {
                    continue;
                }
            }
            let (part, idx_name) = self
                .idx_origin
                .get(&key)
                .cloned()
                .unwrap_or_default();
            out.push(ResourceEntry {
                path: info.path.clone(),
                unpacked_size: info.unpacked_size as u64,
                location: ResourceLocation::Packed {
                    part,
                    idx_name,
                    volume_name: info.volume_name.clone(),
                    offset: info.offset,
                    compressed_size: info.compressed_size,
                    unpacked_size: info.unpacked_size,
                    compression: info.compression,
                },
            });
        }

        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }
}

/// High-level client for listing and extracting game resources from remote `.dspkg` packages.
pub struct GamePicker {
    game: Option<Game>,
    manifest: Option<Manifest>,
    inner: Option<PickerInner>,
}

impl GamePicker {
    /// Connects to GameCenter (LGC / WGC / CN360), resolves the game manifest,
    /// and prepares lazy remote `.dspkg` handles ordered from smallest part to largest.
    pub async fn connect(target: GameTarget, options: PickerOptions) -> Result<Self> {
        let (backend, app_id, mirror) = target.resolve_params();
        let game = resolve_game(backend, app_id, mirror)
            .await
            .map_err(|e| Error::GameCenter(e.to_string()))?;
        let manifest = get_manifest(backend, &game.api_base, &game.app_id)
            .await
            .map_err(|e| Error::GameCenter(e.to_string()))?;

        let mut parts_vec = Vec::new();
        for (part_name, patch_part) in &manifest.patches {
            if let Some(ref allowed) = options.parts {
                if !allowed.iter().any(|p| p.eq_ignore_ascii_case(part_name)) {
                    continue;
                }
            }
            let total_size: u64 = patch_part.files.iter().map(|f| f.size).sum();
            for f in &patch_part.files {
                if let Some(ref url) = f.download_url {
                    parts_vec.push((part_name.clone(), url.clone(), total_size));
                }
            }
        }

        if parts_vec.is_empty() {
            return Err(Error::GameCenter(format!(
                "No downloadable .dspkg parts found for '{}'",
                app_id
            )));
        }

        Ok(Self::from_part_tuples(
            Some(game),
            Some(manifest),
            parts_vec,
            options,
        ))
    }

    /// Creates a `GamePicker` directly from explicit `(part_name, dspkg_url)` pairs.
    pub fn from_parts(parts: Vec<(String, String)>, options: PickerOptions) -> Self {
        let tuples = parts
            .into_iter()
            .map(|(name, url)| (name, url, 0))
            .collect();
        Self::from_part_tuples(None, None, tuples, options)
    }

    fn from_part_tuples(
        game: Option<Game>,
        manifest: Option<Manifest>,
        parts: Vec<(String, String, u64)>,
        options: PickerOptions,
    ) -> Self {
        let mut sources: Vec<PartSource> = parts
            .into_iter()
            .map(|(part_name, url, total_size)| PartSource {
                part_name,
                url,
                total_size,
                archive: None,
            })
            .collect();

        sources.sort_by_key(|p| (part_priority(&p.part_name), p.total_size));

        Self {
            game,
            manifest,
            inner: Some(PickerInner {
                options,
                parts: sources,
                loaded_idx_paths: HashSet::new(),
                index: PfsIndex::new(),
                idx_origin: HashMap::new(),
                loose_cache: HashMap::new(),
                volume_part_cache: HashMap::new(),
                cumulative_stats: TransferStats::default(),
            }),
        }
    }

    /// Returns resolved GameCenter game metadata if constructed via [`GamePicker::connect`].
    pub fn game(&self) -> Option<&Game> {
        self.game.as_ref()
    }

    /// Returns resolved GameCenter manifest if constructed via [`GamePicker::connect`].
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    /// Returns the latest game version string reported by the GameCenter manifest, if available.
    pub fn latest_version(&self) -> Option<&str> {
        self.manifest
            .as_ref()
            .and_then(|m| m.latest_version.as_deref())
    }

    async fn with_inner<F, T>(&mut self, f: F) -> Result<T>
    where
        F: FnOnce(&mut PickerInner) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let mut inner = self
            .inner
            .take()
            .ok_or_else(|| Error::RemoteIo("GamePicker internal state missing".into()))?;
        let (inner, res) = tokio::task::spawn_blocking(move || {
            let res = f(&mut inner);
            (inner, res)
        })
        .await
        .map_err(|e| Error::RemoteIo(format!("Worker task failed: {e}")))?;
        self.inner = Some(inner);
        res
    }

    /// Returns cumulative network transfer statistics across all operations on this picker.
    pub fn total_stats(&self) -> TransferStats {
        self.inner
            .as_ref()
            .map(|i| i.cumulative_stats)
            .unwrap_or_default()
    }

    /// Lists all `.idx` files available in the selected build across configured parts.
    pub async fn list_idx_files(&mut self) -> Result<Vec<IdxDescriptor>> {
        self.with_inner(|inner| {
            let mut stats = TransferStats::default();
            inner.collect_idx_descriptors(&mut stats)
        })
        .await
    }

    /// Lists resource entries from matching `.idx` archives (and loose files when `idx_filter` is `None`).
    pub async fn list_resources(&mut self, idx_filter: Option<&str>) -> Result<Vec<ResourceEntry>> {
        let filt = idx_filter.map(str::to_string);
        self.with_inner(move |inner| inner.list_resources(filt.as_deref()))
            .await
    }

    /// Extracts a single resource file by game path (e.g., `"content/GameParams_py3.data"`).
    pub async fn extract_file(&mut self, path: &str) -> Result<ExtractedFile> {
        let mut res = self.extract_files(&[path.to_string()]).await?;
        res.files
            .pop()
            .ok_or_else(|| Error::ResourceNotFound(path.to_string()))
    }

    /// Extracts multiple resource files, stopping `.idx` loading as soon as all paths are found
    /// and batching `.pkg` range reads per volume.
    pub async fn extract_files(&mut self, paths: &[String]) -> Result<ExtractResult> {
        let owned = paths.to_vec();
        self.with_inner(move |inner| inner.extract_files(&owned))
            .await
    }

    /// Extracts all resource files matching a glob pattern, optionally restricting which `.idx` files are parsed.
    pub async fn extract_glob(
        &mut self,
        pattern: &str,
        idx_filter: Option<&str>,
    ) -> Result<ExtractResult> {
        let pat = pattern.to_string();
        let filt = idx_filter.map(str::to_string);
        self.with_inner(move |inner| inner.extract_glob(&pat, filt.as_deref()))
            .await
    }

    /// Extracts requested paths directly to an output directory, preserving relative resource paths.
    pub async fn extract_to_dir(
        &mut self,
        paths: &[String],
        out_dir: impl AsRef<Path>,
    ) -> Result<ExtractResult> {
        let result = self.extract_files(paths).await?;
        let base = out_dir.as_ref();
        for file in &result.files {
            let rel = normalize_resource_path(&file.path);
            let dest = base.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&dest, &file.data).await?;
        }
        Ok(result)
    }
}

fn part_priority(part_name: &str) -> u8 {
    match part_name.to_ascii_lowercase().as_str() {
        "hotfix" => 0,
        "locale" => 1,
        "client" => 2,
        "sdcontent" => 3,
        _ => 4,
    }
}

fn extract_build(norm_lower: &str) -> Option<u64> {
    let rest = norm_lower.strip_prefix("bin/")?;
    let seg = rest.split('/').next()?;
    seg.parse::<u64>().ok()
}

fn split_bin_res(norm: &str) -> Option<(u64, &str)> {
    let lower = norm.to_ascii_lowercase();
    let rest_lower = lower.strip_prefix("bin/")?;
    let slash1 = rest_lower.find('/')?;
    let build: u64 = rest_lower[..slash1].parse().ok()?;
    let after_build_lower = &rest_lower[slash1 + 1..];
    if !after_build_lower.starts_with("res/") {
        return None;
    }
    let prefix_len = 4 + slash1 + 1 + 4; // "bin/" + build + "/" + "res/"
    Some((build, &norm[prefix_len..]))
}

fn detect_max_build(dspkg: &RemoteDspkg) -> Option<u64> {
    dspkg
        .entries()
        .iter()
        .filter_map(|e| {
            let norm = normalize_archive_path(&e.name).to_ascii_lowercase();
            extract_build(&norm)
        })
        .max()
}

fn score_idx_candidate(desc: &IdxDescriptor, unresolved: &[String]) -> (u8, u64) {
    let stem = desc
        .idx_name
        .strip_suffix(".idx")
        .unwrap_or(&desc.idx_name)
        .to_ascii_lowercase();

    for path in unresolved {
        let mut segs = path.split('/');
        let first = segs.next().unwrap_or("");
        let second = segs.next().unwrap_or("");

        if first == stem {
            return (0, desc.compressed_size);
        }
        if first == "spaces" && !second.is_empty() && stem == format!("spaces_{second}") {
            return (0, desc.compressed_size);
        }
        if stem == "basecontent"
            && (path.starts_with("content/gameparams")
                || path.starts_with("content/uiparams")
                || !path.contains('/'))
        {
            return (0, desc.compressed_size);
        }
        if !first.is_empty() && stem.contains(first) {
            return (1, desc.compressed_size);
        }
    }

    if stem == "basecontent" || stem == "gui" {
        return (2, desc.compressed_size);
    }

    (3, desc.compressed_size)
}
