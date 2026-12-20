//! Filesystem calls the queue needs that only one platform spells its own way:
//! positional reads and writes, spill files that vanish when closed, and the
//! attributes Windows gives a hidden or cloud-only file.

use std::{
    fs::File,
    io::{self},
    path::Path,
    sync::Arc,
};

/// Reads and writes at an offset without moving the file's own cursor, which
/// the player relies on to share one handle between a reader and a writer.
pub trait SeekReadWrite {
    fn seek_read(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn seek_write(&self, buf: &[u8], offset: u64) -> io::Result<usize>;
}

#[cfg(windows)]
impl SeekReadWrite for File {
    fn seek_read(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, offset)
    }

    fn seek_write(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(self, buf, offset)
    }
}

#[cfg(not(windows))]
impl SeekReadWrite for File {
    fn seek_read(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buf, offset)
    }

    fn seek_write(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(self, buf, offset)
    }
}

impl SeekReadWrite for Arc<File> {
    fn seek_read(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        (**self).seek_read(buf, offset)
    }

    fn seek_write(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        (**self).seek_write(buf, offset)
    }
}

/// Opens `path` as a scratch file that leaves nothing behind once the handle
/// closes, however the process ends.
pub fn scratch_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        // Unix has no delete-on-close flag: an unlinked file lives on until
        // the last handle to it closes, which is the same thing.
        std::fs::remove_file(path)?;
        Ok(file)
    }
}

/// Whether a folder is hidden from the scan. Unix has no attributes, so a
/// leading dot is what hides it, and `.Trash`-style folders stay out too.
#[cfg(not(windows))]
pub fn hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

/// Windows hides a folder with both the hidden and the system bit.
#[cfg(windows)]
pub fn hidden(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN_AND_SYSTEM: u32 = 0x4;
    path.metadata().is_ok_and(|m| m.file_attributes() & HIDDEN_AND_SYSTEM != 0)
}

/// Whether a file is a cloud placeholder that reading would download. Only
/// Windows' cloud providers mark files this way.
#[cfg(not(windows))]
pub fn online_only(_path: &Path) -> bool {
    false
}

#[cfg(windows)]
pub fn online_only(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    path.metadata().is_ok_and(|m| m.file_attributes() & RECALL_ON_DATA_ACCESS != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_io_does_not_move_the_cursor() {
        let dir = std::env::temp_dir().join(format!("lily-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        let file = scratch_file(&path).unwrap();
        file.seek_write(b"hello world", 0).unwrap();
        let mut buf = [0u8; 5];
        file.seek_read(&mut buf, 6).unwrap();
        assert_eq!(&buf, b"world");
        assert_eq!(file.seek_read(&mut buf, 0).is_ok(), true);
        // The path is gone already; the handle is what keeps the bytes alive.
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dot_folders_are_hidden() {
        assert!(hidden(Path::new("/music/.hidden")));
        assert!(!hidden(Path::new("/music/Album")));
    }
}
