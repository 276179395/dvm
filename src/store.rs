use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::link::{self, LinkState};
use crate::paths::{Paths, canonical_or_absolute, is_path_within};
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
    pub fn is_active(&self, name: &str) -> bool {
        matches!(self, Self::Managed(active) if active.eq_ignore_ascii_case(name))
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Managed(name) => format!("{name}（受管）"),
            Self::UnmanagedDir => "未接管的真实目录".into(),
            Self::UnmanagedLink(p) => {
                format!("指向未接管目标的链接 {}", display_path(p))
            }
            Self::DanglingLink(p) => format!("悬空链接 -> {}", display_path(p)),
            Self::Missing => "不存在".into(),
            Self::Other => "不是目录".into(),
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
                && matches!(link::inspect(&paths.version(&name))?, LinkState::RealDir)
            {
                return Ok(CurrentProfile::Managed(name));
            }
            match fs::metadata(&abs_target) {
                Ok(_) => Ok(CurrentProfile::UnmanagedLink(abs_target)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    Ok(CurrentProfile::DanglingLink(abs_target))
                }
                Err(e) => Err(e),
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
    // Windows paths are case-insensitive and canonical paths may carry a
    // verbatim prefix, so compare normalized paths component by component.
    let target = normalize_lexical(&canonical_or_absolute(target));
    let versions = normalize_lexical(&canonical_or_absolute(&paths.versions));
    let rel = relative_to(&target, &versions)?;
    let mut parts = rel.components();
    let Component::Normal(first) = parts.next()? else {
        return None;
    };
    if parts.next().is_some() {
        return None;
    }
    let name = first.to_str()?;
    validate_name(name).ok()?;
    Some(name.to_string())
}

/// Also protect an unmanaged entry inside a version, and a dangling entry
/// that would silently become active when a new directory is published.
pub fn ensure_inactive(paths: &Paths, name: &str) -> Result<(), String> {
    let current = current_profile(paths).map_err(|e| format!("无法检查 desktop profile: {e}"))?;
    if current.is_active(name) {
        return Err(format!("版本 '{name}' 正在使用中；请先切换到其他版本"));
    }
    if let LinkState::DirLink(target) = link::inspect(&paths.profile).map_err(|e| e.to_string())? {
        let target = resolve_link_target(&paths.profile, &target);
        let version = paths.version(name);
        // An internal junction can resolve outside the version while the
        // desktop entry still depends on the path through that version.
        if relative_to(&normalize_lexical(&target), &normalize_lexical(&version)).is_some()
            || is_path_within(&target, &version)
        {
            return Err(format!(
                "desktop 入口指向版本 '{name}' 或其子目录，请先用 dvm use 切换到其他版本"
            ));
        }
    }
    Ok(())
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
        if name.starts_with('.') || validate_name(&name).is_err() {
            continue;
        }
        // Versions are real directories. Do not follow a directory link.
        if matches!(link::inspect(&entry.path())?, LinkState::RealDir) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn version_exists(paths: &Paths, name: &str) -> Result<bool, String> {
    link::inspect(&paths.version(name))
        .map(|state| matches!(state, LinkState::RealDir))
        .map_err(|e| format!("无法检查版本 '{name}': {e}"))
}

/// True if anything (real directory, file, or link) already occupies the
/// version name slot. Unlike `version_exists`, this also rejects stale links
/// and files so a rename/copy can never replace them.
pub fn version_occupied(paths: &Paths, name: &str) -> Result<bool, String> {
    let describe_error = |e| format!("无法检查版本 '{name}': {e}");
    match fs::symlink_metadata(paths.version(name)) {
        Ok(_) => return Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(describe_error(e)),
    }

    // On Linux the filesystem permits case-only duplicates, but the active
    // version name is compared without ASCII case.
    #[cfg(target_os = "linux")]
    {
        let entries = match fs::read_dir(&paths.versions) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(describe_error(e)),
        };
        for entry in entries {
            if entry
                .map_err(describe_error)?
                .file_name()
                .eq_ignore_ascii_case(name)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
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

fn unique_sibling(base: &Path, tag: &str) -> Result<PathBuf, String> {
    for n in 0..128 {
        let candidate = base.join(format!(
            ".dvm-{tag}-{}-{}-{}",
            std::process::id(),
            now_ms(),
            n
        ));
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(e) => {
                return Err(format!(
                    "无法检查临时路径 {}: {e}",
                    display_path(&candidate)
                ));
            }
            Ok(_) => {}
        }
    }
    Err(format!("无法在 {} 分配临时路径", display_path(base)))
}

pub(crate) fn remove_owned_tree(path: &Path) -> io::Result<()> {
    match link::inspect(path)? {
        LinkState::Missing => Ok(()),
        LinkState::RealDir => fs::remove_dir_all(path),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "拒绝递归删除不是真实目录的路径",
        )),
    }
}

#[cfg(windows)]
fn component_key(component: Component<'_>) -> String {
    component.as_os_str().to_string_lossy().to_lowercase()
}

#[cfg(not(windows))]
fn relative_to(path: &Path, base: &Path) -> Option<PathBuf> {
    path.strip_prefix(base).ok().map(Path::to_path_buf)
}

#[cfg(windows)]
fn relative_to(path: &Path, base: &Path) -> Option<PathBuf> {
    let path_parts: Vec<_> = path.components().collect();
    let base_parts: Vec<_> = base.components().collect();
    if path_parts.len() < base_parts.len() {
        return None;
    }
    if !path_parts
        .iter()
        .zip(&base_parts)
        .all(|(p, b)| component_key(*p) == component_key(*b))
    {
        return None;
    }
    let mut rel = PathBuf::new();
    for part in &path_parts[base_parts.len()..] {
        rel.push(part.as_os_str());
    }
    Some(rel)
}

/// Take an unmanaged real desktop profile, move it into the version store, and
/// leave a directory link at the original path. If the move cannot be done,
/// the original directory is left where it is.
pub fn adopt_current<F>(
    paths: &Paths,
    name: &str,
    mut before_change: F,
) -> Result<ImportOutcome, String>
where
    F: FnMut() -> Result<(), String>,
{
    validate_name(name)?;
    if version_occupied(paths, name)? {
        return Err(format!("版本 '{name}' 已存在或被占用"));
    }
    match link::inspect(&paths.profile)
        .map_err(|e| format!("无法检查 {}: {e}", display_path(&paths.profile)))?
    {
        LinkState::RealDir => {}
        LinkState::Missing => {
            return Err(format!(
                "{} 不存在；无可接管的目录",
                display_path(&paths.profile)
            ));
        }
        LinkState::DirLink(_) => {
            return Err("desktop profile 已经是目录链接（可能已经初始化过）；不能重复接管".into());
        }
        _ => {
            return Err(format!("{} 不是真实目录", display_path(&paths.profile)));
        }
    }
    paths
        .ensure_store()
        .map_err(|e| format!("无法创建版本库: {e}"))?;
    let version = paths.version(name);
    // Prepare the junction away from the live entry. junction::create can
    // leave an empty directory behind when setting the reparse point fails.
    let incoming = prepare_link(paths, &version, "incoming")?;
    if let Err(e) = before_change() {
        return Err(cleanup_link_error(&incoming, e));
    }
    match fs::rename(&paths.profile, &version) {
        Ok(()) => {
            if let Err(e) = link::move_dir_link(&incoming, &paths.profile) {
                let rollback = fs::rename(&version, &paths.profile);
                let message = match rollback {
                    Ok(()) => format!("无法安装 profile 链接: {e}；原目录已恢复"),
                    Err(re) => format!(
                        "无法安装 profile 链接: {e}；也无法恢复原目录: {re}。原目录保留在 {}",
                        display_path(&version)
                    ),
                };
                return Err(cleanup_link_error(&incoming, message));
            }
            if let Err(e) = verify_profile_link(paths, name)
                .and_then(|()| rebase_moved_links(&paths.profile, &version))
            {
                if let Err(rem) = link::remove_dir_link(&paths.profile) {
                    return Err(format!(
                        "{e}；移除新 profile 链接失败: {rem}；原目录在 {}",
                        display_path(&version)
                    ));
                }
                return Err(match fs::rename(&version, &paths.profile) {
                    Ok(()) => format!("{e}；原 profile 已恢复"),
                    Err(re) => format!(
                        "{e}；恢复原 profile 失败（原目录在 {}）: {re}",
                        display_path(&version)
                    ),
                });
            }
            Ok(ImportOutcome {
                moved: true,
                stats: None,
                cleanup_warning: None,
            })
        }
        Err(rename_error) if rename_error.kind() == io::ErrorKind::CrossesDevices => {
            if let Err(e) = link::remove_dir_link(&incoming) {
                return Err(format!(
                    "无法清理临时链接 {}: {e}；原目录未改动",
                    display_path(&incoming)
                ));
            }
            cross_device_adopt(paths, name, &version, &mut before_change)
        }
        Err(e) => Err(cleanup_link_error(
            &incoming,
            format!("无法把 profile 移入版本库: {e}"),
        )),
    }
}

fn prepare_link(paths: &Paths, version: &Path, tag: &str) -> Result<PathBuf, String> {
    let temp = unique_sibling(paths.profile_parent(), tag)?;
    link::create_dir_link(version, &temp).map_err(|e| {
        format!(
            "无法准备临时链接 {}: {e}；请检查该临时路径是否残留空目录",
            display_path(&temp)
        )
    })?;
    Ok(temp)
}

fn cleanup_link_error(temp: &Path, message: String) -> String {
    match link::remove_dir_link(temp) {
        Ok(()) => message,
        Err(e) => format!("{message}；清理临时链接 {} 失败: {e}", display_path(temp)),
    }
}

fn cross_device_adopt<F>(
    paths: &Paths,
    name: &str,
    version: &Path,
    before_change: &mut F,
) -> Result<ImportOutcome, String>
where
    F: FnMut() -> Result<(), String>,
{
    let backup = unique_sibling(paths.profile_parent(), "oldprofile")?;
    fs::create_dir(version).map_err(|e| format!("无法创建跨卷版本目录: {e}"))?;
    let stats = copy_tree(&paths.profile, version).map_err(|e| {
        let cleanup = remove_owned_tree(version);
        match cleanup {
            Ok(()) => format!("无法跨卷复制 profile: {e}"),
            Err(re) => format!(
                "无法跨卷复制 profile: {e}；临时版本目录 {} 清理失败: {re}",
                display_path(version)
            ),
        }
    })?;
    let temp_link = prepare_link(paths, version, "incoming").map_err(|e| {
        let cleanup = remove_owned_tree(version);
        match cleanup {
            Ok(()) => e,
            Err(re) => format!("{e}；临时版本目录 {} 清理失败: {re}", display_path(version)),
        }
    })?;
    if let Err(e) = before_change() {
        let temp_cleanup = link::remove_dir_link(&temp_link);
        let version_cleanup = remove_owned_tree(version);
        let mut notes = Vec::new();
        if let Err(re) = temp_cleanup {
            notes.push(format!(
                "临时链接 {} 清理失败: {re}",
                display_path(&temp_link)
            ));
        }
        if let Err(re) = version_cleanup {
            notes.push(format!(
                "临时版本目录 {} 清理失败: {re}",
                display_path(version)
            ));
        }
        return Err(if notes.is_empty() {
            e
        } else {
            format!("{e}；{}", notes.join("；"))
        });
    }
    if let Err(e) = fs::rename(&paths.profile, &backup) {
        let temp_cleanup = link::remove_dir_link(&temp_link);
        let cleanup = remove_owned_tree(version);
        return Err(match (temp_cleanup, cleanup) {
            (Ok(()), Ok(())) => format!("无法暂时移开原 profile: {e}"),
            (Err(temp), Ok(())) => format!(
                "无法暂时移开原 profile: {e}；临时链接 {} 清理失败: {temp}",
                display_path(&temp_link)
            ),
            (Ok(()), Err(re)) => format!(
                "无法暂时移开原 profile: {e}；临时版本目录 {} 清理失败: {re}",
                display_path(version)
            ),
            (Err(temp), Err(re)) => format!(
                "无法暂时移开原 profile: {e}；临时链接 {} 清理失败: {temp}；临时版本目录 {} 清理失败: {re}",
                display_path(&temp_link),
                display_path(version)
            ),
        });
    }
    if let Err(e) = link::move_dir_link(&temp_link, &paths.profile) {
        let rollback = fs::rename(&backup, &paths.profile);
        let temp_cleanup = link::remove_dir_link(&temp_link);
        let version_cleanup = remove_owned_tree(version);
        let mut notes = Vec::new();
        if let Err(re) = temp_cleanup {
            notes.push(format!(
                "临时链接 {} 清理失败: {re}",
                display_path(&temp_link)
            ));
        }
        if let Err(re) = version_cleanup {
            notes.push(format!(
                "复制出的版本目录 {} 清理失败: {re}",
                display_path(version)
            ));
        }
        let mut message = match rollback {
            Ok(()) => format!("无法安装 profile 链接: {e}；原目录已恢复"),
            Err(re) => format!(
                "无法安装 profile 链接: {e}；也无法恢复原目录: {re}；原目录备份在 {}",
                display_path(&backup)
            ),
        };
        for note in notes {
            message.push('；');
            message.push_str(&note);
        }
        return Err(message);
    }
    if let Err(e) = verify_profile_link(paths, name) {
        if let Err(rem) = link::remove_dir_link(&paths.profile) {
            return Err(format!(
                "{e}；移除新 profile 链接失败: {rem}；原 profile 备份在 {}；复制出的版本目录在 {}",
                display_path(&backup),
                display_path(version)
            ));
        }
        return Err(match fs::rename(&backup, &paths.profile) {
            Ok(()) => {
                let cleanup = remove_owned_tree(version);
                match cleanup {
                    Ok(()) => format!("{e}；原 profile 已恢复"),
                    Err(re) => format!(
                        "{e}；原 profile 已恢复，但复制出的版本目录 {} 清理失败: {re}",
                        display_path(version)
                    ),
                }
            }
            Err(re) => format!(
                "{e}；恢复原 profile 失败（备份在 {}）: {re}；复制出的版本目录在 {}",
                display_path(&backup),
                display_path(version)
            ),
        });
    }
    let cleanup_warning = match remove_owned_tree(&backup) {
        Ok(()) => None,
        Err(e) => Some(format!(
            "原 profile 副本保留在 {}: {e}",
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
            if !version_exists(paths, name)? {
                return Err(format!("版本 '{name}' 已不存在或不再是真实目录"));
            }
            let got = fs::canonicalize(resolve_link_target(&paths.profile, &target))
                .map_err(|e| format!("无法核对 profile 链接目标: {e}"))?;
            let want = fs::canonicalize(paths.version(name))
                .map_err(|e| format!("无法核对版本 '{name}': {e}"))?;
            if got == want {
                Ok(())
            } else {
                Err(format!(
                    "profile 链接指向 {}，预期 {}",
                    display_path(&got),
                    display_path(&want)
                ))
            }
        }
        other => Err(format!("切换后 profile 不是目录链接（{other:?}）")),
    }
}

/// The empty directory is the complete version. One exclusive mkdir publishes
/// it without a source profile, staging files or a cleanup path.
pub fn create_empty_version(
    paths: &Paths,
    name: &str,
    before_create: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    validate_name(name)?;
    if version_occupied(paths, name)? {
        return Err(format!("版本 '{name}' 已存在或被占用，请换一个名字"));
    }
    ensure_inactive(paths, name)?;
    before_create()?;
    fs::create_dir(paths.version(name)).map_err(|e| format!("无法创建空白版本 '{name}': {e}"))
}

pub fn create_version<F>(
    paths: &Paths,
    name: &str,
    source: &Path,
    mut before_finalize: F,
) -> Result<CopyStats, String>
where
    F: FnMut() -> Result<(), String>,
{
    validate_name(name)?;
    if version_occupied(paths, name)? {
        return Err(format!("版本 '{name}' 已存在或被占用"));
    }
    ensure_inactive(paths, name)?;
    let source_meta =
        fs::metadata(source).map_err(|e| format!("无法读取来源 {}: {e}", display_path(source)))?;
    if !source_meta.is_dir() {
        return Err(format!("来源 {} 不是目录", display_path(source)));
    }
    paths
        .ensure_store()
        .map_err(|e| format!("无法创建版本库: {e}"))?;
    before_finalize()?;
    let staging = unique_sibling(&paths.versions, "copy")?;
    let dest = paths.version(name);
    // Links inside the cloned tree must target where the version will live
    // after the staging directory is renamed, not the staging path itself.
    fs::create_dir(&staging).map_err(|e| format!("无法创建临时版本目录: {e}"))?;
    let stats = match copy_tree_as(source, &staging, &dest) {
        Ok(stats) => stats,
        Err(e) => {
            let cleanup = remove_owned_tree(&staging);
            return Err(match cleanup {
                Ok(()) => format!("无法复制 {}: {e}", display_path(source)),
                Err(re) => format!(
                    "无法复制 {}: {e}；临时目录 {} 清理失败: {re}",
                    display_path(source),
                    display_path(&staging)
                ),
            });
        }
    };
    if let Err(e) = before_finalize().and_then(|()| ensure_inactive(paths, name)) {
        let cleanup = remove_owned_tree(&staging);
        return Err(match cleanup {
            Ok(()) => e,
            Err(re) => format!("{e}；临时目录 {} 清理失败: {re}", display_path(&staging)),
        });
    }
    if let Err(e) = fs::rename(&staging, &dest) {
        let cleanup = remove_owned_tree(&staging);
        return Err(match cleanup {
            Ok(()) => format!("无法完成复制版本的最终重命名: {e}"),
            Err(re) => format!(
                "无法完成复制版本的最终重命名: {e}；临时目录 {} 清理失败: {re}",
                display_path(&staging)
            ),
        });
    }
    Ok(stats)
}

/// Point the desktop profile link at `name`. The existing link is removed only
/// after a replacement link has been prepared, and restored on failure.
pub fn switch_to<F>(paths: &Paths, name: &str, before_replace: F) -> Result<SwitchOutcome, String>
where
    F: FnOnce() -> Result<(), String>,
{
    validate_name(name)?;
    let target = paths.version(name);
    if !version_exists(paths, name)? {
        return Err(match link::inspect(&target) {
            Ok(LinkState::Missing) => format!("版本 '{name}' 不存在"),
            Ok(_) => format!("版本 '{name}' 不是真实目录"),
            Err(e) => format!("无法检查版本 '{name}': {e}"),
        });
    }
    paths
        .ensure_store()
        .map_err(|e| format!("无法创建版本库: {e}"))?;
    let before = link::inspect(&paths.profile).map_err(|e| format!("无法检查 profile: {e}"))?;
    let previous = current_profile(paths).map_err(|e| format!("无法检查 profile: {e}"))?;
    if previous.is_active(name) {
        return Ok(SwitchOutcome { previous });
    }
    if matches!(before, LinkState::RealDir) {
        return Err(
            "desktop profile 仍是未接管的真实目录；请先运行 `dvm adopt <名字>` 或 `dvm init <名字>`"
                .into(),
        );
    }
    if !matches!(before, LinkState::DirLink(_) | LinkState::Missing) {
        return Err(format!("desktop profile 路径不是目录链接: {before:?}"));
    }

    let backup = match &before {
        LinkState::DirLink(_) => Some(unique_sibling(paths.profile_parent(), "previous")?),
        _ => None,
    };
    let temp = prepare_link(paths, &target, "next")?;
    if let Err(e) = before_replace() {
        return Err(cleanup_link_error(&temp, e));
    }

    if let Some(old) = &backup
        && let Err(e) = link::move_dir_link(&paths.profile, old)
    {
        return Err(match link::remove_dir_link(&temp) {
            Ok(()) => format!("无法替换旧的 profile 链接: {e}"),
            Err(re) => format!(
                "无法替换旧的 profile 链接: {e}；临时链接 {} 清理失败: {re}",
                display_path(&temp)
            ),
        });
    }
    if let Err(e) = link::move_dir_link(&temp, &paths.profile) {
        let temp_cleanup = link::remove_dir_link(&temp);
        let mut message = format!("无法安装新的 profile 链接: {e}");
        if let Err(re) = temp_cleanup {
            message.push_str(&format!(
                "；临时链接 {} 清理失败: {re}",
                display_path(&temp)
            ));
        }
        if let Some(old) = &backup {
            match link::move_dir_link(old, &paths.profile) {
                Ok(()) => message.push_str("；旧链接已恢复"),
                Err(re) => message.push_str(&format!(
                    "；无法恢复旧链接（备份 {}）: {re}",
                    display_path(old)
                )),
            }
        }
        return Err(message);
    }
    if let Err(e) = verify_profile_link(paths, name) {
        if let Err(rem) = link::remove_dir_link(&paths.profile) {
            let recovery = match &backup {
                Some(old) => format!("旧链接未恢复，备份在 {}", display_path(old)),
                None => "原入口不存在".into(),
            };
            return Err(format!(
                "{e}；移除新 profile 链接失败: {rem}；{recovery}；请检查 {}",
                display_path(&paths.profile)
            ));
        }
        return Err(match &backup {
            None => format!("{e}；profile 链接已移除（原来不存在）"),
            Some(old) => match link::move_dir_link(old, &paths.profile) {
                Ok(()) => format!("{e}；旧链接已恢复"),
                Err(re) => format!("{e}；无法恢复旧链接（备份 {}）: {re}", display_path(old)),
            },
        });
    }
    if let Some(old) = backup
        && let Err(e) = link::remove_dir_link(&old)
    {
        eprintln!(
            "警告：切换成功，旧链接 {} 清理失败: {e}",
            display_path(&old)
        );
    }
    Ok(SwitchOutcome { previous })
}

pub fn remove_version(
    paths: &Paths,
    name: &str,
    recycle: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    validate_name(name)?;
    if !version_exists(paths, name)? {
        return Err(format!("版本 '{name}' 不存在"));
    }
    ensure_inactive(paths, name)?;
    // Never remove anything that is not the direct child we just validated.
    let version = paths.version(name);
    if !matches!(link::inspect(&version), Ok(LinkState::RealDir)) {
        return Err("拒绝删除不是真实目录的版本".into());
    }
    let parent = version.parent().unwrap_or(Path::new(""));
    if parent != paths.versions {
        return Err("拒绝删除版本库之外的路径".into());
    }
    recycle(&version)
}

pub fn rename_version(paths: &Paths, old: &str, new: &str) -> Result<(), String> {
    validate_name(old)?;
    validate_name(new)?;
    if !version_exists(paths, old)? {
        return Err(format!("版本 '{old}' 不存在"));
    }
    ensure_inactive(paths, old)?;
    if old == new {
        return Ok(());
    }
    if version_occupied(paths, new)? {
        return Err(format!("版本 '{new}' 已存在或被占用"));
    }
    ensure_inactive(paths, new)?;
    let src = paths.version(old);
    let dst = paths.version(new);
    fs::rename(&src, &dst).map_err(|e| format!("无法重命名版本: {e}"))?;
    if let Err(e) = rebase_moved_links(&src, &dst) {
        return Err(match fs::rename(&dst, &src) {
            Ok(()) => format!("{e}；已恢复原目录名"),
            Err(re) => format!("{e}；恢复原目录名失败: {re}，请检查 {}", display_path(&dst)),
        });
    }
    Ok(())
}

// Rebase absolute links after a same-volume move. Keep the original reparse
// points until every replacement has been installed. Relative links still work.
fn rebase_moved_links(old: &Path, new: &Path) -> Result<(), String> {
    let mut dir_links = Vec::new();
    let mut file_links = Vec::new();
    walk(
        new,
        Path::new(""),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut dir_links,
        &mut file_links,
    )
    .map_err(|e| format!("无法检查内部链接: {e}"))?;
    let old = normalize_lexical(old);
    let replacements: Vec<_> = dir_links
        .into_iter()
        .map(|pair| (pair, true))
        .chain(file_links.into_iter().map(|pair| (pair, false)))
        .filter_map(|((rel, target), dir)| {
            let inside = relative_to(&normalize_lexical(&target), &old)?;
            Some((new.join(rel), new.join(inside), dir))
        })
        .collect();
    if replacements.is_empty() {
        return Ok(());
    }
    replace_links(new.parent().ok_or("版本目录缺少父目录")?, &replacements)
}

fn replace_links(parent: &Path, replacements: &[(PathBuf, PathBuf, bool)]) -> Result<(), String> {
    let staging = unique_sibling(parent, "links")?;
    fs::create_dir(&staging).map_err(|e| format!("无法暂存内部链接: {e}"))?;
    let mut backups = Vec::new();
    let result = (|| -> io::Result<()> {
        for (i, (path, target, dir)) in replacements.iter().enumerate() {
            let next = staging.join(format!("next-{i}"));
            let backup = staging.join(format!("old-{i}"));
            if *dir {
                link::create_dir_link(target, &next)?;
            } else {
                create_file_link(target, &next)?;
            }
            fs::rename(path, &backup)?;
            let install = fs::rename(&next, path);
            backups.push((path, backup, next, install.is_ok()));
            install?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let mut message = format!("无法更新内部链接: {e}");
        let mut failed = false;
        for (path, backup, next, installed) in backups.into_iter().rev() {
            let restore = (|| -> io::Result<()> {
                if installed {
                    fs::rename(path, &next)?;
                }
                fs::rename(backup, path)
            })();
            if let Err(re) = restore {
                failed = true;
                message.push_str(&format!("；恢复 {} 失败: {re}", display_path(path)));
            }
        }
        if failed {
            message.push_str(&format!("；原链接备份保留在 {}", display_path(&staging)));
        } else if let Err(re) = remove_owned_tree(&staging) {
            message.push_str(&format!("；清理 {} 失败: {re}", display_path(&staging)));
        }
        return Err(message);
    }
    if let Err(e) = remove_owned_tree(&staging) {
        eprintln!("警告：旧链接备份保留在 {}: {e}", display_path(&staging));
    }
    Ok(())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    // junction::get_target (and canonicalize on Windows) may use a verbatim
    // `\\?\` prefix. Strip it so containment checks compare the same spelling.
    #[cfg(windows)]
    let cleaned = display_path(path);
    #[cfg(windows)]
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
    // `src` is often the `profiles/desktop` junction while links inside the
    // profile target the real directory in `dvm/versions/<name>`. Map both
    // spellings back into the clone.
    let src_canonical = fs::canonicalize(src).ok().map(|p| normalize_lexical(&p));
    let dst_abs = normalize_lexical(&std::path::absolute(final_dst)?);
    let inside_src = |resolved: &Path| {
        relative_to(resolved, &src_abs)
            .or_else(|| {
                src_canonical
                    .as_ref()
                    .and_then(|root| relative_to(resolved, root))
            })
            .or_else(|| {
                let physical = normalize_lexical(&fs::canonicalize(resolved).ok()?);
                relative_to(&physical, src_canonical.as_ref()?)
            })
    };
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
        let new_target = if let Some(inside) = inside_src(&resolved) {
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
        let new_target = if let Some(inside) = inside_src(&resolved) {
            normalize_lexical(&dst_abs.join(inside))
        } else {
            resolved.clone()
        };
        let destination = dst.join(rel);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Err(e) = create_file_link(&new_target, &destination) {
            // ERROR_PRIVILEGE_NOT_HELD can be distinct from PermissionDenied.
            if e.kind() != io::ErrorKind::PermissionDenied && e.raw_os_error() != Some(1314) {
                return Err(e);
            }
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

    // Keep ordinary tests out of the user's system Recycle Bin.
    fn remove_version(paths: &Paths, name: &str) -> Result<(), String> {
        super::remove_version(paths, name, |path| {
            fs::rename(path, paths.dsh_home.join("test-recycled")).map_err(|e| e.to_string())
        })
    }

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
    fn empty_version_needs_no_source_and_can_be_activated_later() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(dir.path());
        p.ensure_store().unwrap();
        create_empty_version(&p, "fresh", || Ok(())).unwrap();
        assert_eq!(current_profile(&p).unwrap(), CurrentProfile::Missing);
        assert_eq!(list_versions(&p).unwrap(), ["fresh"]);
        assert!(version_exists(&p, "fresh").unwrap());
        assert!(fs::read_dir(p.version("fresh")).unwrap().next().is_none());
        switch_to(&p, "fresh", || Ok(())).unwrap();
        assert!(current_profile(&p).unwrap().is_active("fresh"));
        assert!(fs::read_dir(&p.profile).unwrap().next().is_none());
        link::remove_dir_link(&p.profile).unwrap();
    }

    #[test]
    fn empty_version_rejects_cancellation_collisions_and_dangling_entry() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(dir.path());
        p.ensure_store().unwrap();
        assert!(create_empty_version(&p, "../bad", || Ok(())).is_err());
        assert!(create_empty_version(&p, "cancelled", || Err("取消".into())).is_err());
        assert!(fs::read_dir(&p.versions).unwrap().next().is_none());

        let target = p.version("fresh");
        assert!(
            create_empty_version(&p, "fresh", || {
                fs::write(&target, "keep").unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        fs::remove_file(&target).unwrap();

        fs::create_dir(&target).unwrap();
        link::create_dir_link(&target, &p.profile).unwrap();
        link::create_dir_link(&target, &p.version("occupied")).unwrap();
        fs::remove_dir(&target).unwrap();
        assert!(create_empty_version(&p, "occupied", || Ok(())).is_err());
        assert!(create_empty_version(&p, "fresh", || Ok(())).is_err());
        assert!(!target.exists());
        assert!(matches!(
            current_profile(&p).unwrap(),
            CurrentProfile::DanglingLink(_)
        ));
        link::remove_dir_link(&p.profile).unwrap();
        link::remove_dir_link(&p.version("occupied")).unwrap();
    }

    #[test]
    fn adopt_switch_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        let out = adopt_current(&p, "default", || Ok(())).unwrap();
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
        let stats = create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        assert_eq!(stats.files, 1);
        assert_eq!(
            fs::read_to_string(p.version("work").join("marker.txt")).unwrap(),
            "changed-default"
        );

        let sw = switch_to(&p, "work", || Ok(())).unwrap();
        assert_eq!(sw.previous, CurrentProfile::Managed("default".into()));
        assert_eq!(
            current_profile(&p).unwrap(),
            CurrentProfile::Managed("work".into())
        );
        assert_eq!(
            switch_to(&p, "work", || Ok(())).unwrap().previous,
            CurrentProfile::Managed("work".into())
        );
        fs::write(p.profile.join("marker.txt"), "work-only").unwrap();
        assert_eq!(
            fs::read_to_string(p.version("default").join("marker.txt")).unwrap(),
            "changed-default"
        );
        assert!(remove_version(&p, "work").is_err());
        switch_to(&p, "default", || Ok(())).unwrap();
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
        let stats = create_version(&p, "copy", &p.profile, || Ok(())).unwrap();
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

    #[cfg(windows)]
    #[test]
    fn create_redirects_case_variant_and_file_links_inside_clone() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        fs::create_dir_all(p.profile.join("target")).unwrap();
        fs::write(p.profile.join("target").join("a.txt"), "a").unwrap();
        fs::create_dir(p.profile.join("nested")).unwrap();
        let upper_target = PathBuf::from(
            p.profile
                .join("target")
                .to_string_lossy()
                .to_ascii_uppercase(),
        );
        link::create_dir_link(&upper_target, &p.profile.join("nested").join("link")).unwrap();

        let source_file = p.profile.join("target").join("a.txt");
        let file_link = p.profile.join("nested").join("file-link");
        let file_link_created = create_file_link(&source_file, &file_link).is_ok();

        create_version(&p, "copy", &p.profile, || Ok(())).unwrap();
        fs::remove_dir_all(p.profile.join("target")).unwrap();
        fs::create_dir(p.profile.join("target")).unwrap();
        fs::write(p.profile.join("target").join("a.txt"), "SOURCE-CHANGED").unwrap();
        assert_eq!(
            fs::read_to_string(p.version("copy").join("nested").join("link").join("a.txt"))
                .unwrap(),
            "a"
        );
        if file_link_created {
            let redirected =
                fs::read_link(p.version("copy").join("nested").join("file-link")).unwrap();
            assert_eq!(
                normalize_lexical(&redirected),
                normalize_lexical(&p.version("copy").join("target").join("a.txt"))
            );
            assert_eq!(
                fs::read_to_string(p.version("copy").join("nested").join("file-link")).unwrap(),
                "a"
            );
        }
    }

    #[test]
    fn cancelled_switch_and_create_leave_no_partial_profile_or_staging() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        adopt_current(&p, "default", || Ok(())).unwrap();
        create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        assert!(switch_to(&p, "work", || Err("已取消".into())).is_err());
        assert_eq!(
            current_profile(&p).unwrap(),
            CurrentProfile::Managed("default".into())
        );
        assert!(fs::read_dir(p.profile_parent()).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".dvm-next")
        }));

        let mut calls = 0;
        let err = create_version(&p, "other", &p.profile, || {
            calls += 1;
            if calls == 2 {
                Err("已取消".into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(err.contains("已取消"));
        assert!(!p.version("other").exists());
        assert!(fs::read_dir(&p.versions).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".dvm-copy")
        }));
    }

    #[test]
    fn refuses_real_dir_without_adopt() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        create_version(&p, "copy", &p.profile, || Ok(())).unwrap();
        let e = switch_to(&p, "copy", || Ok(())).unwrap_err();
        assert!(e.contains("adopt"));
        assert!(matches!(
            link::inspect(&p.profile).unwrap(),
            LinkState::RealDir
        ));
    }

    #[test]
    fn nested_entry_protects_parent_and_dangling_entry_blocks_publication() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        adopt_current(&p, "work", || Ok(())).unwrap();
        let nested = p.version("work").join("data");
        fs::create_dir(&nested).unwrap();
        link::remove_dir_link(&p.profile).unwrap();
        link::create_dir_link(&nested, &p.profile).unwrap();
        assert!(remove_version(&p, "work").is_err());
        assert!(rename_version(&p, "work", "other").is_err());
        assert!(nested.is_dir());
        link::remove_dir_link(&p.profile).unwrap();
        link::create_dir_link(&p.version("future"), &p.profile).unwrap();
        assert!(create_version(&p, "future", &p.version("work"), || Ok(())).is_err());
        assert!(rename_version(&p, "work", "future").is_err());
        assert!(!p.version("future").exists());
        assert!(matches!(
            current_profile(&p).unwrap(),
            CurrentProfile::DanglingLink(_)
        ));
        assert_eq!(
            fs::read_to_string(p.version("work").join("marker.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn failed_recycling_preserves_the_entire_version() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        let err = super::remove_version(&p, "work", |_| Err("无法回收".into())).unwrap_err();
        assert_eq!(err, "无法回收");
        assert_eq!(
            fs::read_to_string(p.version("work").join("marker.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(p.profile.join("marker.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn store_under_profile_is_rejected_before_creating_directories() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = paths(dir.path());
        let store = p.profile.join("dvm");
        p.versions = store.join("versions");
        p.lock_file = store.join("lock");
        assert!(p.ensure_store().is_err());
        assert!(!p.profile.exists());
        fs::create_dir_all(&p.profile).unwrap();
        let alias = dir.path().join("alias");
        link::create_dir_link(&p.profile, &alias).unwrap();
        p.versions = alias.join("dvm/versions");
        p.lock_file = alias.join("dvm/lock");
        assert!(p.ensure_store().is_err());
        assert!(!store.exists());
    }

    #[test]
    fn failed_adopt_install_restores_original_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        let result = adopt_current(&p, "default", || {
            assert!(matches!(
                link::inspect(&p.profile).unwrap(),
                LinkState::RealDir
            ));
            let incoming = fs::read_dir(p.profile_parent())
                .unwrap()
                .flatten()
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".dvm-incoming")
                })
                .unwrap();
            link::remove_dir_link(&incoming.path()).unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().contains("原目录已恢复"));
        assert!(!p.version("default").exists());
        assert_eq!(fs::read_dir(p.profile_parent()).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(p.profile.join("marker.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn cross_device_copy_cancelled_before_install_cleans_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        p.ensure_store().unwrap();
        let version = p.version("default");
        let result = cross_device_adopt(&p, "default", &version, &mut || {
            assert_eq!(
                fs::read_to_string(version.join("marker.txt")).unwrap(),
                "original"
            );
            Err("已取消".into())
        });
        assert!(result.is_err());
        assert!(!version.exists());
        assert_eq!(fs::read_dir(p.profile_parent()).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(p.profile.join("marker.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn occupied_non_real_version_targets_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        p.ensure_store().unwrap();
        fs::write(p.version("occupied"), "keep").unwrap();
        assert!(adopt_current(&p, "occupied", || Ok(())).is_err());
        assert!(matches!(
            link::inspect(&p.profile).unwrap(),
            LinkState::RealDir
        ));
        assert_eq!(fs::read_to_string(p.version("occupied")).unwrap(), "keep");
        assert!(create_version(&p, "occupied", &p.profile, || Ok(())).is_err());
        assert_eq!(fs::read_to_string(p.version("occupied")).unwrap(), "keep");

        adopt_current(&p, "default", || Ok(())).unwrap();
        create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        assert!(rename_version(&p, "work", "occupied").is_err());
        assert!(version_exists(&p, "work").unwrap());
        assert_eq!(fs::read_to_string(p.version("occupied")).unwrap(), "keep");

        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        link::create_dir_link(&outside, &p.version("linked")).unwrap();
        assert!(remove_version(&p, "linked").is_err());
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
        assert!(matches!(
            link::inspect(&p.version("linked")).unwrap(),
            LinkState::DirLink(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn active_version_matching_ignores_windows_path_case() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        adopt_current(&p, "default", || Ok(())).unwrap();
        create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        switch_to(&p, "work", || Ok(())).unwrap();
        assert_eq!(
            current_profile(&p).unwrap(),
            CurrentProfile::Managed("work".into())
        );
        let upper = PathBuf::from(p.version("work").to_string_lossy().to_ascii_uppercase());
        assert_eq!(
            version_name_for_target(&p, &upper),
            Some("work".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn case_variants_cannot_change_active_version() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        adopt_current(&p, "work", || Ok(())).unwrap();
        assert!(remove_version(&p, "WORK").is_err());
        assert!(rename_version(&p, "WORK", "new").is_err());
        switch_to(&p, "WORK", || panic!("active version must be a no-op")).unwrap();
        assert_eq!(
            fs::read_to_string(p.profile.join("marker.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn empty_source_and_missing_rename() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        create_version(&p, "empty", &empty, || Ok(())).unwrap();
        assert!(version_exists(&p, "empty").unwrap());
        assert!(rename_version(&p, "missing", "missing").is_err());
    }

    #[test]
    fn adopt_clone_by_name_and_rename_rebase_only_internal_links() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        let outside = dir.path().join("shared");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(p.profile.join("data")).unwrap();
        fs::write(p.profile.join("data/value"), "original").unwrap();
        link::create_dir_link(&p.profile.join("data"), &p.profile.join("internal")).unwrap();
        link::create_dir_link(&outside, &p.profile.join("external")).unwrap();
        adopt_current(&p, "default", || Ok(())).unwrap();
        let source = p.version("default");
        // Profiles adopted by older releases can still use the public alias.
        link::create_dir_link(&p.profile.join("data"), &source.join("alias")).unwrap();
        create_version(&p, "work", &source, || Ok(())).unwrap();
        rename_version(&p, "work", "renamed").unwrap();
        let renamed = p.version("renamed");
        fs::write(renamed.join("internal/value"), "changed").unwrap();
        assert_eq!(
            fs::read_to_string(renamed.join("alias/value")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(renamed.join("data/value")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::canonicalize(renamed.join("external")).unwrap(),
            fs::canonicalize(&outside).unwrap()
        );
        switch_to(&p, "renamed", || Ok(())).unwrap();
        assert_eq!(
            fs::read_to_string(source.join("internal/value")).unwrap(),
            "original"
        );
        remove_version(&p, "default").unwrap();
        assert_eq!(
            fs::read_to_string(p.profile.join("internal/value")).unwrap(),
            "changed"
        );
        assert!(outside.exists());
    }

    #[test]
    fn failed_install_restores_old_link_and_cleans_temporary_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = setup(dir.path());
        adopt_current(&p, "default", || Ok(())).unwrap();
        create_version(&p, "work", &p.profile, || Ok(())).unwrap();
        let result = switch_to(&p, "work", || {
            let temp = fs::read_dir(p.profile_parent())
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().starts_with(".dvm-next"))
                .unwrap();
            link::remove_dir_link(&temp.path()).unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().contains("旧链接已恢复"));
        assert!(current_profile(&p).unwrap().is_active("default"));
        assert_eq!(fs::read_dir(p.profile_parent()).unwrap().count(), 1);
    }

    #[test]
    fn replacing_internal_links_rolls_back_on_later_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = root.join("old");
        let new = root.join("new");
        let first = root.join("first");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        link::create_dir_link(&old, &first).unwrap();
        let changes = [
            (first.clone(), new.clone(), true),
            (root.join("gone"), new, true),
        ];
        assert!(replace_links(root, &changes).is_err());
        assert_eq!(
            fs::canonicalize(first).unwrap(),
            fs::canonicalize(old).unwrap()
        );
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }
}
