//! Pick and extract minimal-size Mir Korabley / World of Warships resource files
//! directly from remote GameCenter `.dspkg` (7z) archives.
//!
//! `dspkg-pick` resolves game manifests via [`gc_download`], fetches only the 7z
//! archive headers and targeted PFS `.idx` indices via HTTP Range requests,
//! streams compressed `.pkg` prefixes with early termination once all requested
//! byte intervals are collected, and decodes Store, Raw DEFLATE, BlockDeflate,
//! and Oodle payloads with optional CRC32 verification.
//!
//! # Quick Start
//!
//! ```rust,no_run
//! use dspkg_pick::{GamePicker, GameTarget, PickerOptions};
//!
//! #[tokio::main]
//! async fn main() -> dspkg_pick::Result<()> {
//!     let mut picker = GamePicker::connect(GameTarget::MirKorabley, PickerOptions::default()).await?;
//!     let file = picker.extract_file("content/GameParams_py3.data").await?;
//!     println!("{} -> {} bytes", file.path, file.data.len());
//!     Ok(())
//! }
//! ```

/// Remote 7z (`.dspkg`) HTTP Range reader and streaming interval extractor.
pub mod dspkg;
/// Error and result types for `dspkg-pick`.
pub mod error;
/// PFS `.idx` (`ISFP` v2) parser and `.pkg` resource decoders.
pub mod pfs;
/// High-level GameCenter resource picker API.
pub mod picker;

pub use dspkg::{ByteInterval, RemoteDspkg, TransferStats};
pub use error::{Error, Result};
pub use gc_download::types::{Backend, Game, Manifest};
pub use pfs::idx::{CompressionMethod, IdxArchive, IdxFileInfo, PfsIndex};
pub use picker::{
    ExtractResult, ExtractedFile, GamePicker, GameTarget, IdxDescriptor, PickerOptions,
    ResourceEntry, ResourceLocation,
};
