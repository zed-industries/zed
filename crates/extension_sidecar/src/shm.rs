//! Shared-memory / fast temporary-file tile transport for zero-copy-friendly RGBA pixel transfer.

use crate::protocol::TilePayload;
use anyhow::{Context as _, Result, ensure};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use tempfile::{Builder, NamedTempFile};

/// Maximum allowed byte size for a single decoded tile payload (64 MiB).
pub const MAX_TILE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum allowed width or height (in pixels) for a single tile.
pub const MAX_TILE_DIMENSION: u32 = 16_384;

/// Maximum bytes written to a single backing segment before rotating to a new file.
const DEFAULT_MAX_SEGMENT_BYTES: usize = MAX_TILE_BYTES;
/// Maximum number of backing segment files retained simultaneously.
const MAX_RETAINED_SEGMENTS: usize = 4;

/// Writes RGBA8 tile buffers into fast shared-memory-backed temporary files and
/// produces [`TilePayload::SharedMemory`] descriptors for the host.
///
/// On Linux, `/dev/shm` is preferred when writable so tiles stay in tmpfs/RAM
/// without hitting disk. On other platforms (or if `/dev/shm` is unavailable),
/// [`std::env::temp_dir`] is used as a fallback.
///
/// All temporary files created by this writer are automatically deleted when
/// the writer is dropped or [`ShmTileWriter::clear`] is called.
pub struct ShmTileWriter {
    dir: PathBuf,
    max_segment_bytes: usize,
    segments: Vec<NamedTempFile>,
    current_offset: usize,
}

impl ShmTileWriter {
    /// Creates a new writer using the fastest writable directory available
    /// (`/dev/shm` on Linux when writable, otherwise [`std::env::temp_dir`]).
    pub fn new() -> Result<Self> {
        let dir = preferred_shm_dir();
        Self::new_in(dir)
    }

    /// Creates a new writer storing tile segments inside `dir`.
    pub fn new_in(dir: PathBuf) -> Result<Self> {
        ensure!(
            dir.is_dir(),
            "shared memory directory does not exist or is not a directory: {}",
            dir.display()
        );
        Ok(Self {
            dir,
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
            segments: Vec::new(),
            current_offset: 0,
        })
    }

    /// Overrides the per-segment rotation threshold (in bytes).
    pub fn with_max_segment_bytes(mut self, max_bytes: usize) -> Self {
        self.max_segment_bytes = max_bytes.max(1);
        self
    }

    /// Returns the backing directory where tile segments are created.
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// Returns the number of live backing segment files currently owned by this writer.
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Writes `rgba` pixel data for a `width x height` tile and returns a
    /// [`TilePayload::SharedMemory`] pointing to the written region.
    pub fn write_tile(&mut self, rgba: &[u8], width: u32, height: u32) -> Result<TilePayload> {
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("tile dimensions overflow byte size")?;
        ensure!(
            rgba.len() == expected_len,
            "RGBA buffer length mismatch: expected {expected_len} bytes for {width}x{height}, got {}",
            rgba.len()
        );

        let needs_new_segment = self.segments.is_empty()
            || self
                .current_offset
                .checked_add(rgba.len())
                .is_none_or(|end| end > self.max_segment_bytes && self.current_offset > 0);

        if needs_new_segment {
            while self.segments.len() >= MAX_RETAINED_SEGMENTS {
                self.segments.remove(0);
            }
            let file = Builder::new()
                .prefix("zed-sidecar-tile-")
                .suffix(".rgba")
                .tempfile_in(&self.dir)
                .with_context(|| {
                    format!(
                        "failed to create shared-memory tile file in {}",
                        self.dir.display()
                    )
                })?;
            self.segments.push(file);
            self.current_offset = 0;
        }

        let offset = self.current_offset;
        let segment = self
            .segments
            .last_mut()
            .expect("segment list is guaranteed non-empty");
        segment
            .as_file_mut()
            .write_all(rgba)
            .context("failed to write RGBA tile data to shared-memory file")?;
        segment
            .as_file_mut()
            .flush()
            .context("failed to flush shared-memory tile file")?;

        self.current_offset = offset + rgba.len();
        let path = segment.path().to_string_lossy().into_owned();

        Ok(TilePayload::SharedMemory {
            path,
            offset,
            len: rgba.len(),
            width,
            height,
        })
    }

    /// Removes all backing segment files immediately.
    ///
    /// Any previously emitted [`TilePayload::SharedMemory`] paths become invalid.
    pub fn clear(&mut self) {
        self.segments.clear();
        self.current_offset = 0;
    }
}

/// Reads `len` bytes starting at `offset` from a shared-memory tile file.
pub fn read_shm_tile(path: impl AsRef<Path>, offset: usize, len: usize) -> Result<Vec<u8>> {
    ensure!(
        len > 0 && len <= MAX_TILE_BYTES,
        "shared-memory tile length {len} is out of bounds (must be 1..={MAX_TILE_BYTES} bytes)"
    );

    let path = path.as_ref();
    let canonical_path = std::fs::canonicalize(path).with_context(|| {
        format!(
            "failed to canonicalize shared-memory tile path: {}",
            path.display()
        )
    })?;
    ensure!(
        is_allowed_shm_path(&canonical_path),
        "shared-memory tile path is outside allowed directories (/dev/shm or temp dir): {}",
        canonical_path.display()
    );

    let mut file = File::open(&canonical_path).with_context(|| {
        format!(
            "failed to open shared-memory tile file: {}",
            canonical_path.display()
        )
    })?;
    file.seek(SeekFrom::Start(offset as u64)).with_context(|| {
        format!(
            "failed to seek to offset {offset} in shared-memory tile file: {}",
            canonical_path.display()
        )
    })?;

    let mut buffer = vec![0u8; len];
    file.read_exact(&mut buffer).with_context(|| {
        format!(
            "failed to read {len} bytes at offset {offset} from shared-memory tile file: {}",
            canonical_path.display()
        )
    })?;
    Ok(buffer)
}

fn is_allowed_shm_path(canonical_path: &Path) -> bool {
    let mut allowed_dirs = Vec::with_capacity(2);
    if let Ok(temp_dir) = std::fs::canonicalize(std::env::temp_dir()) {
        allowed_dirs.push(temp_dir);
    }
    if let Ok(dev_shm) = std::fs::canonicalize(Path::new("/dev/shm")) {
        allowed_dirs.push(dev_shm);
    }
    allowed_dirs
        .iter()
        .any(|dir| canonical_path.starts_with(dir))
}

fn preferred_shm_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let dev_shm = Path::new("/dev/shm");
        if dev_shm.is_dir() && is_dir_writable(dev_shm) {
            return dev_shm.to_path_buf();
        }
    }
    std::env::temp_dir()
}

#[cfg(target_os = "linux")]
fn is_dir_writable(dir: &Path) -> bool {
    Builder::new()
        .prefix(".zed-sidecar-probe-")
        .tempfile_in(dir)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_read_multiple_tiles_and_cleanup_on_drop() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path_tile_1: PathBuf;
        let path_tile_2: PathBuf;

        {
            let mut writer = ShmTileWriter::new_in(temp_dir.path().to_path_buf()).unwrap();

            let rgba1 = vec![10, 20, 30, 255, 40, 50, 60, 255];
            let payload1 = writer.write_tile(&rgba1, 2, 1).unwrap();
            let TilePayload::SharedMemory {
                path,
                offset,
                len,
                width,
                height,
            } = payload1
            else {
                panic!("expected SharedMemory payload");
            };
            assert_eq!(offset, 0);
            assert_eq!(len, 8);
            assert_eq!(width, 2);
            assert_eq!(height, 1);
            assert_eq!(read_shm_tile(&path, offset, len).unwrap(), rgba1);
            path_tile_1 = PathBuf::from(&path);

            let rgba2 = vec![255, 128, 64, 255, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
            let payload2 = writer.write_tile(&rgba2, 2, 2).unwrap();
            let TilePayload::SharedMemory {
                path,
                offset,
                len,
                width,
                height,
            } = payload2
            else {
                panic!("expected SharedMemory payload");
            };
            assert_eq!(offset, 8);
            assert_eq!(len, 16);
            assert_eq!(width, 2);
            assert_eq!(height, 2);
            assert_eq!(read_shm_tile(&path, offset, len).unwrap(), rgba2);
            path_tile_2 = PathBuf::from(&path);

            assert_eq!(path_tile_1, path_tile_2);
            assert!(path_tile_1.exists());
        }

        assert!(
            !path_tile_1.exists(),
            "temporary SHM file should be removed on drop"
        );
    }

    #[test]
    fn rotates_segment_when_threshold_exceeded() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut writer = ShmTileWriter::new_in(temp_dir.path().to_path_buf())
            .unwrap()
            .with_max_segment_bytes(8);

        let rgba = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let p1 = writer.write_tile(&rgba, 2, 1).unwrap();
        let p2 = writer.write_tile(&rgba, 2, 1).unwrap();
        assert_eq!(writer.segment_count(), 2);

        match (p1, p2) {
            (
                TilePayload::SharedMemory {
                    path: path1,
                    offset: off1,
                    ..
                },
                TilePayload::SharedMemory {
                    path: path2,
                    offset: off2,
                    ..
                },
            ) => {
                assert_ne!(path1, path2);
                assert_eq!(off1, 0);
                assert_eq!(off2, 0);
                assert_eq!(read_shm_tile(&path1, 0, 8).unwrap(), rgba);
                assert_eq!(read_shm_tile(&path2, 0, 8).unwrap(), rgba);
            }
            _ => panic!("expected SharedMemory payloads"),
        }

        writer.clear();
        assert_eq!(writer.segment_count(), 0);
    }

    #[test]
    fn evicts_oldest_segment_when_retained_limit_exceeded() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut writer = ShmTileWriter::new_in(temp_dir.path().to_path_buf())
            .unwrap()
            .with_max_segment_bytes(8);

        let rgba = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let mut paths = Vec::new();
        for _ in 0..6 {
            let payload = writer.write_tile(&rgba, 2, 1).unwrap();
            let TilePayload::SharedMemory { path, .. } = payload else {
                panic!("expected SharedMemory payload");
            };
            paths.push(PathBuf::from(path));
        }

        assert_eq!(writer.segment_count(), MAX_RETAINED_SEGMENTS);
        assert!(
            !paths[0].exists(),
            "oldest segment should be evicted and deleted"
        );
        assert!(
            !paths[1].exists(),
            "second oldest segment should be evicted and deleted"
        );
        for retained in &paths[2..] {
            assert!(retained.exists(), "retained segment should still exist");
            assert_eq!(read_shm_tile(retained, 0, 8).unwrap(), rgba);
        }
    }

    #[test]
    fn rejects_mismatched_rgba_length() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut writer = ShmTileWriter::new_in(temp_dir.path().to_path_buf()).unwrap();
        let err = writer.write_tile(&[0u8; 5], 2, 1).unwrap_err();
        assert!(err.to_string().contains("length mismatch"));
    }

    #[test]
    fn default_constructor_uses_writable_directory() {
        let mut writer = ShmTileWriter::new().unwrap();
        let rgba = vec![255, 0, 0, 255];
        let payload = writer.write_tile(&rgba, 1, 1).unwrap();
        if let TilePayload::SharedMemory {
            path, offset, len, ..
        } = payload
        {
            assert_eq!(read_shm_tile(&path, offset, len).unwrap(), rgba);
        } else {
            panic!("expected SharedMemory payload");
        }
    }

    #[test]
    fn rejects_zero_and_oversize_tile_len() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut writer = ShmTileWriter::new_in(temp_dir.path().to_path_buf()).unwrap();
        let rgba = vec![255, 0, 0, 255];
        let TilePayload::SharedMemory { path, .. } = writer.write_tile(&rgba, 1, 1).unwrap() else {
            panic!("expected SharedMemory payload");
        };

        let zero_err = read_shm_tile(&path, 0, 0).unwrap_err();
        assert!(zero_err.to_string().contains("out of bounds"));

        let oversize_err = read_shm_tile(&path, 0, MAX_TILE_BYTES + 1).unwrap_err();
        assert!(oversize_err.to_string().contains("out of bounds"));
    }

    #[test]
    fn rejects_paths_outside_temp_and_shm() {
        let outside_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(
            outside_path.exists(),
            "expected Cargo.toml to exist for path validation test"
        );
        let err = read_shm_tile(&outside_path, 0, 16).unwrap_err();
        assert!(
            err.to_string().contains("outside allowed directories"),
            "unexpected error: {err:#}"
        );
    }
}
