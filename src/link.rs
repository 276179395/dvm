use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum LinkState {
    Missing,
    RealDir,
    /// A junction on Windows, or a directory symlink on Unix-like systems.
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
        // Resolve relative to the link's parent. If the target is absent, err on
        // the side of calling it a directory link: the profile is a directory.
        let absolute = if target.is_absolute() {
            target.clone()
        } else {
            path.parent().unwrap_or(Path::new(".")).join(&target)
        };
        return Ok(
            if fs::metadata(&absolute).map(|m| m.is_dir()).unwrap_or(true) {
                LinkState::DirLink(target)
            } else {
                LinkState::OtherLink(target)
            },
        );
    }
    if meta.is_dir() {
        Ok(LinkState::RealDir)
    } else {
        Ok(LinkState::Other)
    }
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
}
