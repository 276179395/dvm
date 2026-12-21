use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::link::{self, LinkState};
use crate::paths::{Paths, canonical_or_absolute};
use crate::util::{display_path, now_ms, validate_name};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentProfile {
    Managed(String),
    UnmanagedDir,
    UnmanagedLink(PathBuf),
    DanglingLink(PathBuf),
    Missing,
    Other,
}

impl CurrentProfile {
    pub fn describe(&self) -> String {
        match self {
            Self::Managed(name) => format!("{name} (managed)"),
            Self::UnmanagedDir => "unmanaged real directory".into(),
            Self::UnmanagedLink(p) => format!("link to unmanaged target {}", display_path(p)),
            Self::DanglingLink(p) => format!("dangling link -> {}", display_path(p)),
            Self::Missing => "missing".into(),
            Self::Other => "not a directory".into(),
        }
    }
}

/// Resolve which managed version (if any) the desktop profile link points at.
pub fn current_profile(paths: &Paths) -> io::Result<CurrentProfile> {
    match link::inspect(&paths.profile)? {
        LinkState::Missing => Ok(CurrentProfile::Missing),
        LinkState::RealDir => Ok(CurrentProfile::UnmanagedDir),
        LinkState::OtherLink(_) | LinkState::Other => Ok(CurrentProfile::Other),
        LinkState::DirLink(target) => {
            let abs_target = resolve_link_target(&paths.profile, &target);
            if let Some(name) = version_name_for_target(paths, &abs_target)
                && fs::metadata(paths.version(&name))
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
            {
                return Ok(CurrentProfile::Managed(name));
            }
            if fs::metadata(&abs_target).is_ok() {
                Ok(CurrentProfile::UnmanagedLink(abs_target))
            } else {
                Ok(CurrentProfile::DanglingLink(abs_target))
            }
        }
    }
}

fn resolve_link_target(link_path: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path.parent().unwrap_or(Path::new(".")).join(target)
    }
}

fn version_name_for_target(paths: &Paths, target: &Path) -> Option<String> {
    let target = canonical_or_absolute(target);
    let versions = canonical_or_absolute(&paths.versions);
    let rel = target.strip_prefix(&versions).ok()?;
    let mut parts = rel.components();
    let Component::Normal(first) = parts.next()? else {
        return None;
    };
    if parts.next().is_some() {
        return None;
    }
    first.to_str().map(str::to_string)
}

pub fn list_versions(paths: &Paths) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let rd = match fs::read_dir(&paths.versions) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e),
    };
    for entry in rd {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        // Versions are real directories. Do not follow a directory link.
        if matches!(link::inspect(&entry.path()), Ok(LinkState::RealDir)) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn version_exists(paths: &Paths, name: &str) -> bool {
    matches!(link::inspect(&paths.version(name)), Ok(LinkState::RealDir))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CopyStats {
    pub files: usize,
    pub dirs: usize,
    pub dir_links: usize,
}

#[derive(Debug)]
pub struct ImportOutcome {
    pub moved: bool,
    pub stats: Option<CopyStats>,
    pub cleanup_warning: Option<String>,
}

#[derive(Debug)]
pub struct SwitchOutcome {
    pub previous: CurrentProfile,
}

fn unique_sibling(base: &Path, tag: &str) -> PathBuf {
    let mut n = 0u32;
    loop {
        let candidate = base.join(format!(
            ".dvm-{tag}-{}-{}-{}",
            std::process::id(),
            now_ms(),
            n
        ));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Take an unmanaged real desktop profile, move it into the version store, and
/// leave a directory link at the original path. If the move cannot be done,
/// the original directory is left where it is.
pub fn adopt_current(paths: &Paths, name: &str) -> Result<ImportOutcome, String> {
    validate_name(name)?;
    if version_exists(paths, name) {
        return Err(format!("version '{name}' already exists"));
    }
    match link::inspect(&paths.profile)
        .map_err(|e| format!("cannot inspect {}: {e}", display_path(&paths.profile)))?
    {
        LinkState::RealDir => {}
        LinkState::Missing => {
            return Err(format!(
                "{} does not exist; nothing to adopt",
                display_path(&paths.profile)
            ));
        }
        LinkState::DirLink(_) => {
            return Err(
                "the desktop profile is already a directory link; it cannot be adopted again"
                    .into(),
            );
        }
        _ => {
            return Err(format!(
                "{} is not a real directory",
                display_path(&paths.profile)
            ));
        }
    }
    paths
        .ensure_store()
        .map_err(|e| format!("cannot create version store: {e}"))?;
    let version = paths.version(name);

    match fs::rename(&paths.profile, &version) {
        Ok(()) => {
            if let Err(e) = link::create_dir_link(&version, &paths.profile) {
                let rollback = fs::rename(&version, &paths.profile);
                return Err(match rollback {
                    Ok(()) => format!(
                        "could not create the profile link: {e}; the original directory was restored"
                    ),
                    Err(re) => format!(
                        "could not create the profile link: {e}; ALSO could not restore the original directory: {re}. Your profile is at {}",
                        display_path(&version)
                    ),
                });
            }
            verify_profile_link(paths, name)?;
            Ok(ImportOutcome {
                moved: true,
                stats: None,
                cleanup_warning: None,
            })
        }
        Err(rename_error) if rename_error.kind() == io::ErrorKind::CrossesDevices => {
            cross_device_adopt(paths, name, &version)
        }
        Err(e) => Err(format!(
            "could not move profile into the version store: {e}"
        )),
    }
}

fn cross_device_adopt(paths: &Paths, name: &str, version: &Path) -> Result<ImportOutcome, String> {
    let stats = copy_tree(&paths.profile, version).map_err(|e| {
        let _ = fs::remove_dir_all(version);
        format!("could not copy profile across volumes: {e}")
    })?;
    let temp_link = unique_sibling(paths.profile_parent(), "incoming");
    if let Err(e) = link::create_dir_link(version, &temp_link) {
        let _ = fs::remove_dir_all(version);
        return Err(format!("could not prepare the profile link: {e}"));
    }
    let backup = unique_sibling(paths.profile_parent(), "oldprofile");
    if let Err(e) = fs::rename(&paths.profile, &backup) {
        let _ = link::remove_dir_link(&temp_link);
        let _ = fs::remove_dir_all(version);
        return Err(format!("could not set the original profile aside: {e}"));
    }
    if let Err(e) = fs::rename(&temp_link, &paths.profile) {
        let rollback = fs::rename(&backup, &paths.profile);
        let _ = link::remove_dir_link(&temp_link);
        let _ = fs::remove_dir_all(version);
        return Err(match rollback {
            Ok(()) => format!("could not install the profile link: {e}; original restored"),
            Err(re) => format!(
                "could not install the profile link: {e}; also failed to restore original: {re}"
            ),
        });
    }
    if let Err(e) = verify_profile_link(paths, name) {
        return Err(format!(
            "{e}; original directory is kept at {}",
            display_path(&backup)
        ));
    }
    let cleanup_warning = match fs::remove_dir_all(&backup) {
        Ok(()) => None,
        Err(e) => Some(format!(
            "old profile copy left at {}: {e}",
            display_path(&backup)
        )),
    };
    Ok(ImportOutcome {
        moved: false,
        stats: Some(stats),
        cleanup_warning,
    })
}

fn verify_profile_link(paths: &Paths, name: &str) -> Result<(), String> {
    match link::inspect(&paths.profile).map_err(|e| e.to_string())? {
        LinkState::DirLink(target) => {
            let got = canonical_or_absolute(&resolve_link_target(&paths.profile, &target));
            let want = canonical_or_absolute(&paths.version(name));
            if got == want {
                Ok(())
            } else {
                Err(format!(
                    "profile link points to {}, expected {}",
                    display_path(&got),
                    display_path(&want)
                ))
            }
        }
        other => Err(format!(
            "profile is not a directory link after switching ({other:?})"
        )),
    }
}

pub fn create_version(paths: &Paths, name: &str, source: &Path) -> Result<CopyStats, String> {
    validate_name(name)?;
    if version_exists(paths, name) {
        return Err(format!("version '{name}' already exists"));
    }
    let source_meta = fs::metadata(source)
        .map_err(|e| format!("cannot read source {}: {e}", display_path(source)))?;
    if !source_meta.is_dir() {
        return Err(format!(
            "source {} is not a directory",
            display_path(source)
        ));
    }
    paths
        .ensure_store()
        .map_err(|e| format!("cannot create version store: {e}"))?;
    let staging = unique_sibling(&paths.versions, "copy");
    let dest = paths.version(name);
    // Links inside the cloned tree must target where the version will live
    // after the staging directory is renamed, not the staging path itself.
    let stats = match copy_tree_as(source, &staging, &dest) {
        Ok(stats) => stats,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("could not copy {}: {e}", display_path(source)));
        }
    };
    if let Err(e) = fs::rename(&staging, &dest) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("could not finalize copied version: {e}"));
    }
    Ok(stats)
}

/// Point the desktop profile link at `name`. The existing link is removed only
/// after a replacement link has been prepared, and restored on failure.
pub fn switch_to(paths: &Paths, name: &str) -> Result<SwitchOutcome, String> {
    validate_name(name)?;
    let target = paths.version(name);
    if !version_exists(paths, name) {
        return Err(match link::inspect(&target) {
            Ok(LinkState::Missing) => format!("version '{name}' does not exist"),
            Ok(_) => format!("version '{name}' is not a real directory"),
            Err(e) => format!("cannot inspect version '{name}': {e}"),
        });
    }
    paths
        .ensure_store()
        .map_err(|e| format!("cannot create version store: {e}"))?;
    let before =
        link::inspect(&paths.profile).map_err(|e| format!("cannot inspect profile: {e}"))?;
    let previous = current_profile(paths).map_err(|e| format!("cannot inspect profile: {e}"))?;
    if let LinkState::DirLink(current) = &before {
        let now = canonical_or_absolute(&resolve_link_target(&paths.profile, current));
        if now == canonical_or_absolute(&target)
            && previous == CurrentProfile::Managed(name.to_string())
        {
            return Ok(SwitchOutcome { previous });
        }
    }
    if matches!(before, LinkState::RealDir) {
        return Err(
            "the desktop profile is an unmanaged real directory; run `dvm adopt <name>` first"
                .into(),
        );
    }
    if !matches!(before, LinkState::DirLink(_) | LinkState::Missing) {
        return Err(format!(
            "the desktop profile path is not a directory link: {before:?}"
        ));
    }

    let old_link_target = match &before {
        LinkState::DirLink(t) => Some(resolve_link_target(&paths.profile, t)),
        _ => None,
    };
    let temp = unique_sibling(paths.profile_parent(), "next");
    link::create_dir_link(&target, &temp)
        .map_err(|e| format!("could not create replacement profile link: {e}"))?;

    if let LinkState::DirLink(_) = before
        && let Err(e) = link::remove_dir_link(&paths.profile)
    {
        let _ = link::remove_dir_link(&temp);
        return Err(format!("could not replace the old profile link: {e}"));
    }
    if let Err(e) = fs::rename(&temp, &paths.profile) {
        let _ = link::remove_dir_link(&temp);
        let mut restored = false;
        if let Some(old) = &old_link_target {
            restored = link::create_dir_link(old, &paths.profile).is_ok();
        }
        return Err(format!(
            "could not install the new profile link: {e}{}",
            if restored {
                "; old link restored"
            } else {
                "; old link could not be restored"
            }
        ));
    }
    verify_profile_link(paths, name)?;
    Ok(SwitchOutcome { previous })
}

pub fn remove_version(paths: &Paths, name: &str) -> Result<(), String> {
    validate_name(name)?;
    if !version_exists(paths, name) {
        return Err(format!("version '{name}' does not exist"));
    }
    if let CurrentProfile::Managed(active) = current_profile(paths).map_err(|e| e.to_string())?
        && active == name
    {
        return Err(format!(
            "version '{name}' is active; switch to another profile first"
        ));
    }
    // Never remove anything that is not the direct child we just validated.
    let version = paths.version(name);
    if !matches!(link::inspect(&version), Ok(LinkState::RealDir)) {
        return Err("refusing to remove a version that is not a real directory".into());
    }
    let parent = version.parent().unwrap_or(Path::new(""));
    if parent != paths.versions {
        return Err("refusing to remove a path outside the version store".into());
    }
    fs::remove_dir_all(&version)
        .map_err(|e| format!("could not remove {}: {e}", display_path(&version)))
}

pub fn rename_version(paths: &Paths, old: &str, new: &str) -> Result<(), String> {
    validate_name(old)?;
    validate_name(new)?;
    if old == new {
        return Ok(());
    }
    if !version_exists(paths, old) {
        return Err(format!("version '{old}' does not exist"));
    }
    if version_exists(paths, new) {
        return Err(format!("version '{new}' already exists"));
    }
    if let CurrentProfile::Managed(active) = current_profile(paths).map_err(|e| e.to_string())?
        && active == old
    {
        return Err(format!(
            "version '{old}' is active; switch to another profile before renaming it"
        ));
    }
    fs::rename(paths.version(old), paths.version(new))
        .map_err(|e| format!("could not rename version: {e}"))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    // junction::get_target (and canonicalize on Windows) may use a verbatim
    // `\\?\` prefix. Strip it so containment checks compare the same spelling.
    let cleaned = display_path(path);
    let path = Path::new(&cleaned);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Recursively copy a profile while preserving symlinks/junctions. A directory
/// link that pointed inside the source tree is redirected to the same relative
/// place in the copy, so the clone no longer depends on the source version.
fn copy_tree(src: &Path, dst: &Path) -> io::Result<CopyStats> {
    copy_tree_as(src, dst, dst)
}

fn copy_tree_as(src: &Path, dst: &Path, final_dst: &Path) -> io::Result<CopyStats> {
    let src_abs = normalize_lexical(&std::path::absolute(src)?);
    let dst_abs = normalize_lexical(&std::path::absolute(final_dst)?);
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut dir_links: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut file_links: Vec<(PathBuf, PathBuf)> = Vec::new();
    walk(
        src,
        Path::new(""),
        &mut dirs,
        &mut files,
        &mut dir_links,
        &mut file_links,
    )?;

    let mut stats = CopyStats::default();
    for rel in &dirs {
        fs::create_dir_all(dst.join(rel))?;
        stats.dirs += 1;
    }
    for rel in &files {
        let from = src.join(rel);
        let to = dst.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&from, &to)?;
        if let Ok(meta) = fs::metadata(&from) {
            let _ = fs::set_permissions(&to, meta.permissions());
        }
        stats.files += 1;
    }

    for (rel, original_target) in &dir_links {
        let source_link = src.join(rel);
        let resolved = if original_target.is_absolute() {
            normalize_lexical(original_target)
        } else {
            normalize_lexical(&source_link.parent().unwrap_or(src).join(original_target))
        };
        let new_target = if let Ok(inside) = resolved.strip_prefix(&src_abs) {
            normalize_lexical(&dst_abs.join(inside))
        } else {
            resolved
        };
        let destination = dst.join(rel);
        link::create_dir_link(&new_target, &destination)?;
        stats.dir_links += 1;
    }

    // File symlinks are rare in profiles. Preserve them where the OS allows it;
    // otherwise copy the file content so the clone remains usable without the
    // symlink privilege.
    for (rel, original_target) in &file_links {
        let source_link = src.join(rel);
        let resolved = if original_target.is_absolute() {
            normalize_lexical(original_target)
        } else {
            normalize_lexical(&source_link.parent().unwrap_or(src).join(original_target))
        };
        let destination = dst.join(rel);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let linked = create_file_link(&resolved, &destination).is_ok();
        if !linked {
            fs::copy(&resolved, &destination)?;
        }
        stats.files += 1;
    }
    Ok(stats)
}

fn walk(
    root: &Path,
    rel: &Path,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
    dir_links: &mut Vec<(PathBuf, PathBuf)>,
    file_links: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let rd = fs::read_dir(root.join(rel))?;
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name();
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink()
            || link::inspect(&path)
                .map(|s| matches!(s, LinkState::DirLink(_)))
                .unwrap_or(false)
        {
            match link::inspect(&path)? {
                LinkState::DirLink(target) => dir_links.push((child_rel, target)),
                LinkState::OtherLink(target) => file_links.push((child_rel, target)),
                _ => {}
            }
            continue;
        }
        if meta.is_dir() {
            dirs.push(child_rel.clone());
            walk(root, &child_rel, dirs, files, dir_links, file_links)?;
        } else if meta.is_file() {
            files.push(child_rel);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn create_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(windows))]
fn create_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[allow(dead_code)]
fn _keep_os_string(_: OsString) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> Paths {
        let dsh = root.join("home");
        let store = dsh.join("dvm");
        Paths {
            dsh_home: dsh.clone(),
            profile: dsh.join("profiles").join("desktop"),
            versions: store.join("versions"),
            lock_file: store.join("lock"),
            sessions: dsh.join("sessions"),
        }
    }

    fn setup(dir: &Path) -> Paths {
        let p = paths(dir);
        fs::create_dir_all(&p.profile).unwrap();
        fs::write(p.profile.join("marker.txt"), "original").unwrap();
        p
    }

    #[test]
    fn adopt_switch_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        let out = adopt_current(&p, "default").unwrap();
        assert!(out.moved);
        assert_eq!(
            current_profile(&p).unwrap(),
            CurrentProfile::Managed("default".into())
        );
        assert_eq!(
            fs::read_to_string(p.profile.join("marker.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(p.version("default").join("marker.txt")).unwrap(),
            "original"
        );

        fs::write(p.profile.join("marker.txt"), "changed-default").unwrap();
        let stats = create_version(&p, "work", &p.profile).unwrap();
        assert_eq!(stats.files, 1);
        assert_eq!(
            fs::read_to_string(p.version("work").join("marker.txt")).unwrap(),
            "changed-default"
        );

        let sw = switch_to(&p, "work").unwrap();
        assert_eq!(sw.previous, CurrentProfile::Managed("default".into()));
        assert_eq!(
            current_profile(&p).unwrap(),
            CurrentProfile::Managed("work".into())
        );
        assert_eq!(
            switch_to(&p, "work").unwrap().previous,
            CurrentProfile::Managed("work".into())
        );
        fs::write(p.profile.join("marker.txt"), "work-only").unwrap();
        assert_eq!(
            fs::read_to_string(p.version("default").join("marker.txt")).unwrap(),
            "changed-default"
        );
        assert!(remove_version(&p, "work").is_err());
        switch_to(&p, "default").unwrap();
        remove_version(&p, "work").unwrap();
        assert!(!p.version("work").exists());
    }

    #[test]
    fn create_preserves_internal_dir_link_inside_clone() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        fs::create_dir_all(p.profile.join("target")).unwrap();
        fs::write(p.profile.join("target").join("a.txt"), "a").unwrap();
        fs::create_dir(p.profile.join("nested")).unwrap();
        link::create_dir_link(
            &p.profile.join("target"),
            &p.profile.join("nested").join("link"),
        )
        .unwrap();
        let stats = create_version(&p, "copy", &p.profile).unwrap();
        assert!(stats.dir_links >= 1);
        // Remove the source profile's directory link and point its target at a
        // distinct value, then prove the clone no longer depends on the source.
        fs::remove_dir_all(p.profile.join("target")).unwrap();
        fs::create_dir(p.profile.join("target")).unwrap();
        fs::write(p.profile.join("target").join("a.txt"), "SOURCE-CHANGED").unwrap();
        assert_eq!(
            fs::read_to_string(p.version("copy").join("nested").join("link").join("a.txt"))
                .unwrap(),
            "a"
        );
    }

    #[test]
    fn refuses_real_dir_without_adopt() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        create_version(&p, "copy", &p.profile).unwrap();
        let e = switch_to(&p, "copy").unwrap_err();
        assert!(e.contains("adopt"));
        assert!(matches!(
            link::inspect(&p.profile).unwrap(),
            LinkState::RealDir
        ));
    }
}
