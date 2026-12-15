//! Files only this user can read. Recordings, transcripts and settings are created 0600 inside
//! 0700 folders on unix. Windows has no mode bits; files there inherit the folder's ACL (the
//! per-user profile), and tokens go to the Credential Manager instead of a file (`secrets`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Creates `dir` and any missing parents as 0700. A folder that already exists keeps its
/// permissions: it may be one the user chose, like Documents.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Opens `path` for writing from the start. A new file is created 0600, so it is never readable by
/// others, not even briefly.
pub fn create_private(path: &Path) -> io::Result<File> {
    private_options().create(true).truncate(true).open(path)
}

pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_private(path)?.write_all(bytes)
}

/// Replaces `path` with `bytes` all at once: they are written to a new 0600 file next to it, which
/// is then renamed over it. A failed write (a full disk) leaves the old file and no temp file.
pub fn replace_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // A temp file left by a crash would keep its old permissions; start from a fresh one.
    let _ = fs::remove_file(&tmp);
    let written = private_options()
        .create_new(true)
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn new_files_and_folders_are_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&root.path().join("a")), 0o700, "missing parents too");

        write_private(&dir.join("x.md"), b"hi").unwrap();
        assert_eq!(mode(&dir.join("x.md")), 0o600);

        // A world-readable file from an older version is replaced by a private one.
        let config = dir.join("config.json");
        fs::write(&config, b"old").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        replace_private(&config, b"new").unwrap();
        assert_eq!((fs::read(&config).unwrap(), mode(&config)), (b"new".to_vec(), 0o600));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "no temp file left behind");
    }

    #[test]
    fn an_existing_folder_keeps_its_permissions() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(root.path()).unwrap();
        assert_eq!(mode(root.path()), 0o755);
    }
}
