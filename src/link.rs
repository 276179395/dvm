use std::fs;
use std::io;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum LinkState {
    Missing,
    RealDir,
    /// An NTFS junction.
    DirLink(PathBuf),
    /// A file symlink, or a symlink to a non-directory.
    OtherLink(PathBuf),
    Other,
}

pub fn inspect(path: &Path) -> io::Result<LinkState> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LinkState::Missing),
        Err(e) => return Err(e),
    };

    if meta.file_type().is_symlink() {
        // On Windows this covers directory symlinks and NTFS junctions alike.
        // Do not use `junction::exists`/`get_target` here: that crate opens the
        // path with share mode 0, which fails with a sharing violation while
        // DSH Desktop has its live profile directory open.
        let target = fs::read_link(path)?;
        // The reparse point itself records the kind, even for dangling links.
        #[cfg(windows)]
        let directory = meta.file_type().is_symlink_dir();
        #[cfg(unix)]
        let directory = match fs::metadata(path) {
            Ok(meta) => meta.is_dir(),
            // Linux symlinks lack a stored type. Treat dangling links as
            // potential directory links so a missing target remains protected.
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
        };
        return Ok(if directory {
            LinkState::DirLink(target)
        } else {
            LinkState::OtherLink(target)
        });
    }
    if meta.is_dir() {
        Ok(LinkState::RealDir)
    } else {
        Ok(LinkState::Other)
    }
}

pub fn move_dir_link(from: &Path, to: &Path) -> io::Result<()> {
    if !matches!(inspect(from)?, LinkState::DirLink(_))
        || !matches!(inspect(to)?, LinkState::Missing)
    {
        return Err(io::Error::other("目录链接已改变或目标已被占用"));
    }
    fs::rename(from, to)
}

/// Create a directory link. On Windows this is an NTFS junction, which does not
/// require Administrator or Developer Mode. Elsewhere it is a symlink.
pub fn create_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        junction::create(target, link)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

/// Remove only the link itself; never touch its target.
pub fn remove_dir_link(link: &Path) -> io::Result<()> {
    match inspect(link)? {
        LinkState::Missing => Ok(()),
        LinkState::DirLink(_) => {
            // On Windows `remove_dir` removes a junction/symlink directory
            // itself and never its target. (Do not use junction::delete: it
            // only clears the reparse point and leaves an empty directory.)
            #[cfg(windows)]
            {
                fs::remove_dir(link)
            }
            #[cfg(not(windows))]
            {
                fs::remove_file(link)
            }
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to remove a path that is not a directory link",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            inspect(&dir.path().join("nope")).unwrap(),
            LinkState::Missing
        ));
    }

    #[test]
    fn create_inspect_and_remove_link_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), "keep").unwrap();
        create_dir_link(&target, &link).unwrap();
        assert!(matches!(inspect(&link).unwrap(), LinkState::DirLink(_)));
        assert_eq!(fs::read_to_string(link.join("keep.txt")).unwrap(), "keep");
        remove_dir_link(&link).unwrap();
        assert!(!link.exists());
        assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
    }

    #[cfg(windows)]
    #[test]
    fn inspect_works_while_profile_directory_is_open_without_sharing() {
        use std::fs::OpenOptions;
        #[cfg(windows)]
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        fs::create_dir(&target).unwrap();
        create_dir_link(&target, &link).unwrap();
        // A running Desktop holds its profile directory open. Sharing mode 0
        // reproduces the restrictive case that broke junction::exists.
        let _held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(&link)
            .unwrap();
        assert!(matches!(inspect(&link).unwrap(), LinkState::DirLink(_)));
    }

    #[cfg(windows)]
    #[test]
    fn dangling_file_link_keeps_its_kind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file-link");
        if std::os::windows::fs::symlink_file(dir.path().join("missing"), &path).is_ok() {
            assert!(matches!(inspect(&path).unwrap(), LinkState::OtherLink(_)));
            assert!(remove_dir_link(&path).is_err());
        }
    }
}
