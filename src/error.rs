use thiserror::Error;

/// Convenience result alias using [`enum@Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by `dspkg-pick` operations.
#[derive(Debug, Error)]
pub enum Error {
    /// Failed to resolve game metadata or manifest from GameCenter.
    #[error("GameCenter API error: {0}")]
    GameCenter(String),

    /// HTTP range fetch or remote stream I/O failed.
    #[error("Remote I/O error: {0}")]
    RemoteIo(String),

    /// Failed to parse or decompress a 7z `.dspkg` archive.
    #[error("7z archive error: {0}")]
    SevenZ(String),

    /// Malformed or unsupported PFS `.idx` index data.
    #[error("Invalid PFS .idx archive: {0}")]
    InvalidIdx(String),

    /// CRC32 or MurmurHash3 checksum verification failed.
    #[error("Checksum mismatch: expected 0x{expected:08x}, got 0x{actual:08x}")]
    ChecksumMismatch {
        /// Expected checksum from the archive or index.
        expected: u32,
        /// Actual checksum computed from the bytes.
        actual: u32,
    },

    /// Encountered an unsupported PFS compression codec ID.
    #[error("Unsupported PFS compression codec: {0}")]
    UnsupportedCodec(u32),

    /// Failed to decompress a `.pkg` resource payload.
    #[error("Decompression failed: {0}")]
    Decompression(String),

    /// Requested resource path was not found in loose files or `.idx` indices.
    #[error("Resource not found: {0}")]
    ResourceNotFound(String),

    /// Referenced `.pkg` volume could not be found in `.idx` or `.dspkg` parts.
    #[error("Volume not found: {0}")]
    VolumeNotFound(String),

    /// Standard I/O error (for example when writing extracted files to disk).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
