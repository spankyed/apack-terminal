//! `libghostty-vt` backing engine for `apack-terminal` v2.
//!
//! Wraps unmodified `ghostty-vt-rs-sys` (`0.3.0`) behind [`apack_core::vt::VtEngine`], emitting
//! style-run [`apack_proto::types::PackedRow`]s in a single pass, deduplicating Kitty graphics
//! into a global content-addressed [`ImageStore`] (`256 MiB` cap), enforcing zero file/SHM reads
//! inside the VT core, and exposing bounded binary snapshots for v2 keyframes.

pub mod engine;
pub mod error;
pub mod image_store;
pub mod input;
pub mod placeholders;
pub mod rows;

#[cfg(test)]
mod tests;

pub use engine::{GhosttyConfig, GhosttyEngine, NamedImageProbe, VtFeatures, features};
pub use error::GhosttyError;
pub use image_store::{BlobChunk, ImageStore, decode_png_rgba, encode_png_rgba};

/// Most Kitty image placements a session's screen keeps (aligned with `MAX_IMAGES_REPLY`, the most
/// one `Images` reply can carry). Past it, the placements of the image with the most are deleted
/// until the screen is back under it, so the library's own work per placement stays bounded.
pub const MAX_IMAGE_PLACEMENTS: usize = apack_proto::MAX_IMAGES_REPLY;

/// Largest slice of input the engine writes to `libghostty-vt` at once (`4 KiB`): the Kitty
/// placement cap is checked between slices, and a paced feed reads its clock between them.
pub const MAX_FEED_SLICE_BYTES: usize = 4096;

/// Default broker-wide deduplicated image store cap (`256 MiB`).
pub const GLOBAL_IMAGE_STORE_BYTES: usize = 256 << 20;

/// Per-session `libghostty-vt` Kitty graphics storage limit (`64 MiB`).
pub const SESSION_IMAGE_STORAGE_BYTES: u64 = 64 << 20;

/// Most bytes of Kitty graphics APCs a screen may write during one transfer (about `90.7 MiB`):
/// the base64 size of [`SESSION_IMAGE_STORAGE_BYTES`] plus a sixteenth for the chunks' own keys and
/// terminators. A transfer past it could never be stored once decoded, so it is ended there.
pub const KITTY_TRANSFER_MAX_BYTES: u64 = {
    let base64 = SESSION_IMAGE_STORAGE_BYTES.div_ceil(3) * 4;
    base64 + base64 / 16
};

/// Per-session `libghostty-vt` scrollback memory cap (`256 MiB`, matching v1 `HISTORY_BYTES`).
pub const SCROLLBACK_MAX_BYTES: usize = 256 << 20;

/// Global scrollback memory pressure threshold (`512 MiB`) triggering eager compression across sessions.
pub const GLOBAL_SCROLLBACK_PRESSURE_BYTES: u64 = 512 << 20;

/// Maximum bytes of one unknown OSC sequence retained by `libghostty-vt` (matches v1 `PAYLOAD_CAP`).
pub const UNKNOWN_OSC_MAX_BYTES: usize = 4 * 1024;
