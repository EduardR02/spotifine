//! Atomic single-file replacement shared by engine and shell writers.
//! Standard rename replaces existing files on Windows too. Only durable
//! user-state commits need the additional Windows write-through flag.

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

/// Writes `bytes` to a sibling temp file and atomically renames it into place
/// without `sync_all` or `MOVEFILE_WRITE_THROUGH`. Prevents partial/truncated
/// reads on crash while avoiding periodic `FlushFileBuffers` disk barriers.
pub fn write_bytes_atomic_fast(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = sibling_temp_path(destination);
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        drop(file);
        replace_file_atomically(&temp, destination, false)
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
    fn atomic_replacement_overwrites_existing_destination_for_both_durability_modes() {
        let directory = std::env::temp_dir().join(format!(
            "renderer-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir(&directory).unwrap();
        let destination = directory.join("destination");
        let source = directory.join("source");
        std::fs::write(&destination, b"old").unwrap();
        for (durable, bytes) in [(false, b"cache".as_slice()), (true, b"durable".as_slice())] {
            std::fs::write(&source, bytes).unwrap();
            super::replace_file_atomically(&source, &destination, durable).unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), bytes);
            assert!(!source.exists());
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn write_bytes_atomic_fast_creates_and_replaces_without_leaving_temps() {
        let directory = std::env::temp_dir().join(format!(
            "renderer-atomic-fast-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let destination = directory.join("nested").join("state.json");
        super::write_bytes_atomic_fast(&destination, b"first").unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"first");
        super::write_bytes_atomic_fast(&destination, b"second").unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"second");
        let entries: Vec<_> = std::fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1, "no leftover temp files");
        std::fs::remove_dir_all(directory).unwrap();
    }
}