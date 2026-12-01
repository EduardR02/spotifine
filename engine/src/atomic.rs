//! Atomic single-file replacement shared by engine and shell writers.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn sibling_temp_path(destination: &Path) -> PathBuf {
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    destination.with_file_name(format!("{name}.{}.{seq}.tmp", std::process::id()))
}

/// Writes `bytes` to a sibling temp file and atomically renames it into place.
/// When `durable` is true, flushes data with `sync_all` and uses Windows write-through rename.
pub fn write_bytes_atomic(destination: &Path, bytes: &[u8], durable: bool) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = sibling_temp_path(destination);
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        replace_file_atomically(&temp, destination, durable)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub fn replace_file_atomically(source: &Path, destination: &Path, durable: bool) -> io::Result<()> {
    #[cfg(windows)]
    if durable {
        return replace_durably(source, destination);
    }
    #[cfg(not(windows))]
    let _ = durable;
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_durably(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn write_bytes_atomic_creates_and_replaces_for_both_durability_modes() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let dest = dir.join("nested").join("state.json");
        for (durable, bytes) in [(false, b"fast".as_slice()), (true, b"durable".as_slice())] {
            super::write_bytes_atomic(&dest, bytes, durable).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        }
        let entries: Vec<_> = std::fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1, "no leftover temp files");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
