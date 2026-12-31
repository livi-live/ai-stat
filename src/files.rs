//! Opening files that must be ordinary ones. Through a link, a read or a write
//! would reach a file that was never meant; a pipe or device could stall it.
//! Folders on the way to a file may still be links.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// A regular file. `meta` is from `symlink_metadata`, so links are not followed.
pub fn is_plain(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_file()
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "it is a link or not a regular file",
    )
}

/// An error if something other than a regular file has this name.
pub fn refuse_link(file: &Path) -> io::Result<()> {
    match fs::symlink_metadata(file) {
        Ok(meta) if !is_plain(&meta) => Err(refused()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `options.open(file)`, for a regular file only. A file this creates can be
/// read and written by its owner alone (Unix).
pub fn open(file: &Path, options: &mut OpenOptions) -> io::Result<File> {
    refuse_link(file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // In case a link or a pipe has taken the name since it was looked at.
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let handle = options.open(file)?;
    if !handle.metadata()?.is_file() {
        return Err(refused());
    }
    Ok(handle)
}

/// `open` for a file that is about to be written to. One that was already there
/// is made readable and writable by its owner alone (Unix).
pub fn open_to_write(file: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let handle = open(file, options)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Some file systems and other owners' files do not allow the change;
        // that is no reason to lose the record.
        let _ = handle.set_permissions(fs::Permissions::from_mode(0o600));
    }
    Ok(handle)
}

/// The whole of a regular file.
pub fn read(file: &Path) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    open(file, OpenOptions::new().read(true))?.read_to_end(&mut content)?;
    Ok(content)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn links_are_refused_and_new_files_are_private() {
        let dir = TempDir::new("files");
        dir.raw("target", "secret");
        let link = dir.path().join("link");
        symlink(dir.path().join("target"), &link).unwrap();
        assert!(read(&link).is_err());
        assert!(open(&link, OpenOptions::new().append(true)).is_err());
        assert!(read(dir.path()).is_err(), "a folder");

        // A link to nothing is not created through.
        let dangling = dir.path().join("dangling");
        symlink(dir.path().join("absent"), &dangling).unwrap();
        assert!(open(&dangling, OpenOptions::new().append(true).create(true)).is_err());
        assert!(!dir.path().join("absent").exists());

        let new = dir.path().join("new");
        open(&new, OpenOptions::new().append(true).create(true)).unwrap();
        assert_eq!(fs::metadata(new).unwrap().permissions().mode() & 0o077, 0);
    }

    #[test]
    fn an_existing_file_is_made_private_when_written_to() {
        let dir = TempDir::new("files-mode");
        dir.raw("old", "x");
        let old = dir.path().join("old");
        fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
        let mode = || fs::metadata(&old).unwrap().permissions().mode() & 0o777;
        read(&old).unwrap();
        assert_eq!(mode(), 0o644, "reading changes nothing");
        open_to_write(&old, OpenOptions::new().append(true)).unwrap();
        assert_eq!(mode(), 0o600);
    }
}
