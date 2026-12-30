//! Manage one relative plugin entry in the Desktop profile's user patch.
//! Callers lock the store, check Desktop and pass the real version directory.
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use tempfile::NamedTempFile;
use yaml_rust2::{
    Yaml, YamlLoader,
    parser::{Event, Parser},
};

use crate::util::display_path;

const MODULE: &str = "dvm-bridge.mjs";
const SOURCE: &str = include_str!("../plugin/dvm-bridge.mjs");
const PATCH: &str = "cordis.patch.yml";
const ROW: &str = "- insert: [{id: dvm-bridge, name: ./dvm-bridge.mjs, inject: [agents, jobs, sessions, sessionPersistence, profileContext]}]";
const CREATED: &str = "# Created by dvm\n";

fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查 {}: {e}", display_path(path))),
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "{} 不是普通文件，拒绝操作链接或目录",
                display_path(path)
            ));
        }
        Ok(_) => {}
    }
    fs::read_to_string(path)
        .map(Some)
        .map_err(|e| format!("无法读取 {}: {e}", display_path(path)))
}

fn check_root(root: &Path) -> Result<(), String> {
    if fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        Ok(())
    } else {
        Err(format!("{} 不是可访问的真实目录", display_path(root)))
    }
}

fn desktop_manifest(root: &Path) -> Result<bool, String> {
    check_root(root)?;
    let Some(text) = read(&root.join("package.json"))? else {
        return Ok(false);
    };
    let manifest: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("无法解析 profile 的 package.json: {e}"))?;
    let Some(bundles) = manifest
        .pointer("/dsh/profile/bundles")
        .and_then(|b| b.as_array())
    else {
        return Ok(false);
    };
    Ok(bundles.iter().all(|b| b.is_string())
        && bundles.iter().any(|b| b == "@deepseek-ai/dsh-base")
        && bundles.iter().any(|b| b == "@deepseek-ai/dsh-desktop-host"))
}

// Keep the original text (comments, !!js expressions, quoting and line endings).
// Use the parser to verify that the only semantic change is our own entry.
fn parse(text: &str) -> Result<Vec<Yaml>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let invalid = |e| format!("无法解析 {PATCH}: {e}");
    // The value loader expands aliases by cloning their target. Refuse aliases
    // before loading rather than risk exponential expansion of a nested alias.
    let mut parser = Parser::new_from_str(text);
    loop {
        match parser.next_token().map_err(invalid)?.0 {
            Event::Alias(_) => return Err(format!("{PATCH} 含 YAML 别名，请先展开后再操作")),
            Event::StreamEnd => break,
            _ => {}
        }
    }
    let mut docs = YamlLoader::load_from_str(text).map_err(invalid)?;
    if docs.len() == 1
        && let Some(Yaml::Array(items)) = docs.pop()
        && items.iter().all(|item| item.as_hash().is_some())
    {
        return Ok(items);
    }
    Err(format!("{PATCH} 须为单个由映射组成的 YAML 列表"))
}

fn mentions_bridge(value: &Yaml) -> bool {
    match value {
        Yaml::String(s) => s.to_ascii_lowercase().contains("dvm-bridge"),
        Yaml::Array(items) => items.iter().any(mentions_bridge),
        Yaml::Hash(items) => items.values().any(mentions_bridge),
        _ => false,
    }
}

struct Patch {
    original: Option<String>,
    items: Vec<Yaml>,
    entry: Option<usize>,
}

impl Patch {
    fn load(root: &Path) -> Result<Self, String> {
        check_root(root)?;
        let original = read(&root.join(PATCH))?;
        let items = parse(original.as_deref().unwrap_or("[]"))?;
        let expected = parse(ROW)?.remove(0);
        let mut entry = None;
        for (idx, item) in items.iter().enumerate() {
            if mentions_bridge(item) {
                if item != &expected || entry.is_some() {
                    return Err(format!(
                        "{PATCH} 中 dvm-bridge 条目已更改或重复，请先手动核对"
                    ));
                }
                entry = Some(idx);
            }
        }
        match (entry, read(&root.join(MODULE))?.as_deref()) {
            (None, None) | (Some(_), Some(SOURCE)) => Ok(Self {
                original,
                items,
                entry,
            }),
            _ => Err(format!(
                "{PATCH} 与 {MODULE} 不匹配，或文件已修改。请先备份并核对插件，dvm 不会覆盖或删除冲突文件"
            )),
        }
    }

    fn insert(&self) -> Result<String, String> {
        let text = match &self.original {
            None => format!("{CREATED}{ROW}\n"),
            Some(old) if self.items.is_empty() => {
                let pos = old
                    .match_indices("[]")
                    .find(|(idx, _)| {
                        let line = old[..*idx].rsplit('\n').next().unwrap_or("");
                        line.trim_start_matches('\u{feff}').trim().is_empty()
                    })
                    .ok_or_else(|| format!("请把 {PATCH} 的空列表写成单独一行 []"))?
                    .0;
                let mut text = old.clone();
                text.replace_range(pos..pos + 2, ROW);
                text
            }
            Some(old) => {
                let nl = if old.contains("\r\n") { "\r\n" } else { "\n" };
                if old.ends_with('\n') {
                    format!("{old}{ROW}{nl}")
                } else {
                    format!("{old}{nl}{ROW}")
                }
            }
        };
        let idx = self.items.len();
        let after = parse(&text)?;
        if after.len() != idx + 1
            || after[..idx] != self.items
            || after.last() != parse(ROW)?.last()
        {
            return Err(format!("无法无损追加到 {PATCH}，请使用顶层块列表"));
        }
        let candidate = Self {
            original: Some(text),
            items: after,
            entry: Some(idx),
        };
        if candidate.without(idx)? != self.original {
            return Err(format!("无法无损编辑 {PATCH}，请使用顶层块列表"));
        }
        Ok(candidate.original.unwrap())
    }

    fn without(&self, idx: usize) -> Result<Option<String>, String> {
        let text = self.original.as_deref().expect("an entry requires a patch");
        if text == format!("{CREATED}{ROW}\n") {
            return Ok(None);
        }
        // Desktop may reformat the row on plugin edits. Only remove a
        // standalone top-level block whose parsed mapping still matches.
        let mut lines = text.split_inclusive('\n').scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, line))
        });
        let invalid = || format!("无法无损移除 {PATCH} 中的插件条目，请手动检查 dvm-bridge");
        let (mut start, _) = lines
            .by_ref()
            .filter(|(_, s)| s.trim_start_matches('\u{feff}').starts_with("- "))
            .nth(idx)
            .ok_or_else(invalid)?;
        if start == 0 && text.starts_with('\u{feff}') {
            start += '\u{feff}'.len_utf8();
        }
        let end = lines
            .find(|(_, line)| !line.starts_with(' '))
            .map_or(text.len(), |(offset, _)| offset);
        let mut result = text.to_owned();
        if self.items.len() == 1 && text[start..].starts_with(ROW) {
            result.replace_range(start..start + ROW.len(), "[]");
        } else {
            if text[start..end].contains('#') {
                return Err(invalid());
            }
            if self.items.len() == 1 {
                result.replace_range(start..end, "[]\n");
            } else {
                if end == text.len() && !text.ends_with('\n') {
                    start = text[..start]
                        .strip_suffix("\r\n")
                        .or_else(|| text[..start].strip_suffix('\n'))
                        .map_or(start, str::len);
                }
                result.replace_range(start..end, "");
            }
        }
        if parse(&result)?
            .iter()
            .ne(self.items.iter().take(idx).chain(&self.items[idx + 1..]))
        {
            return Err(invalid());
        }
        Ok(Some(result))
    }
}

// Publish in the same directory. Never replace a path that appeared between
// preflight and publication or an edited patch detected during staging.
fn replace(path: &Path, old: Option<&str>, new: Option<&str>) -> Result<(), String> {
    let error = |e| format!("无法更新 {}: {e}", display_path(path));
    let mut staged = None;
    if let Some(contents) = new {
        let mut file = NamedTempFile::new_in(path.parent().unwrap()).map_err(error)?;
        file.write_all(contents.as_bytes())
            .and_then(|()| file.as_file().sync_all())
            .map_err(error)?;
        staged = Some(file);
    }
    if read(path)?.as_deref() != old {
        return Err(format!("{} 已被其他程序修改，已取消", display_path(path)));
    }
    match staged {
        Some(f) if old.is_none() => f
            .persist_noclobber(path)
            .map(drop)
            .map_err(|e| error(e.error)),
        Some(f) => f.persist(path).map(drop).map_err(|e| error(e.error)),
        None => fs::remove_file(path).map_err(error),
    }
}

fn rollback(error: String, undo: Result<(), String>) -> String {
    match undo {
        Ok(()) => format!("{error}；插件变更已回滚"),
        Err(e) => format!("{error}；回滚失败: {e}，请检查 {PATCH} 和 {MODULE}"),
    }
}

#[cfg(any(windows, test))]
pub fn installed(root: &Path) -> Result<bool, String> {
    Ok(Patch::load(root)?.entry.is_some())
}

// Preflight before stopping Desktop. The actual installation reloads the files
// after the profile has been moved or copied to its final location.
pub fn compatible(root: &Path) -> Result<bool, String> {
    if !desktop_manifest(root)? {
        return Ok(false);
    }
    let patch = Patch::load(root)?;
    if patch.entry.is_none() {
        patch.insert()?;
    }
    Ok(true)
}

pub fn install(root: &Path) -> Result<bool, String> {
    if !desktop_manifest(root)? {
        return Err(
            "无法从 package.json 确认 Desktop 的 base 和 desktop-host bundle，拒绝安装".into(),
        );
    }
    let patch = Patch::load(root)?;
    if patch.entry.is_some() {
        return Ok(false);
    }
    let new = patch.insert()?;
    let module = root.join(MODULE);
    replace(&module, None, Some(SOURCE))?;
    if let Err(e) = replace(&root.join(PATCH), patch.original.as_deref(), Some(&new)) {
        return Err(rollback(e, replace(&module, Some(SOURCE), None)));
    }
    Ok(true)
}

pub fn remove(root: &Path) -> Result<bool, String> {
    let patch = Patch::load(root)?;
    let Some(idx) = patch.entry else {
        return Ok(false);
    };
    let new = patch.without(idx)?;
    let path = root.join(PATCH);
    replace(&path, patch.original.as_deref(), new.as_deref())?;
    if let Err(e) = replace(&root.join(MODULE), Some(SOURCE), None) {
        return Err(rollback(
            e,
            replace(&path, new.as_deref(), patch.original.as_deref()),
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    fn profile() -> TempDir {
        let root = tempdir().unwrap();
        fs::write(root.path().join("package.json"),
            r#"{"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@deepseek-ai/dsh-web-app","@deepseek-ai/dsh-desktop-host"]}}}"#).unwrap();
        root
    }

    #[test]
    fn round_trip_preserves_the_user_patch_byte_for_byte() {
        for original in [
            None,
            Some("# []\r\n[]\r\n"),
            Some("[] # keep"),
            Some("\u{feff}[]"),
            Some("- id: unrelated\r\n  config: !!js 'true' # keep\r\n"),
            Some("- insert:\n    - id: custom\n      name: ./mine.js"),
        ] {
            let dir = profile();
            let root = dir.path();
            if let Some(text) = original {
                fs::write(root.join(PATCH), text).unwrap();
            }
            assert!(compatible(root).unwrap());
            assert!(install(root).unwrap());
            assert!(!install(root).unwrap());
            assert!(installed(root).unwrap());
            assert_eq!(read(&root.join(MODULE)).unwrap().as_deref(), Some(SOURCE));
            assert!(
                fs::read_to_string(root.join(PATCH))
                    .unwrap()
                    .contains("./dvm-bridge.mjs")
            );
            assert!(remove(root).unwrap());
            assert!(!remove(root).unwrap());
            assert_eq!(read(&root.join(PATCH)).unwrap().as_deref(), original);
            assert!(!root.join(MODULE).exists());
        }
    }

    #[test]
    fn preserves_later_edits_and_recognizes_reformatted_entry() {
        let dir = profile();
        let path = dir.path().join(PATCH);
        install(dir.path()).unwrap();
        let row = "- insert:\n    - id: dvm-bridge\n      name: ./dvm-bridge.mjs\n      inject: [agents, jobs, sessions, sessionPersistence, profileContext]\n";
        fs::write(&path, format!("- id: first\n{row}# keep\n- id: last\n")).unwrap();
        assert!(installed(dir.path()).unwrap());
        remove(dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "- id: first\n# keep\n- id: last\n"
        );
    }

    #[test]
    fn rejects_wrong_manifest_conflicts_and_malformed_patches() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("package.json"), r#"{"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@deepseek-ai/dsh-web-app"]}}}"#).unwrap();
        assert!(!compatible(root).unwrap());
        assert!(install(root).is_err());
        let dir = profile();
        let root = dir.path();
        for bad in [
            "- insert: [",
            "- 1",
            "{}",
            "[]\n---\n[]",
            "- id: dvm-bridge",
            "- id: &a test\n- id: *a",
        ] {
            fs::write(root.join(PATCH), bad).unwrap();
            assert!(compatible(root).is_err());
            assert!(install(root).is_err());
            assert_eq!(fs::read_to_string(root.join(PATCH)).unwrap(), bad);
            assert!(!root.join(MODULE).exists());
        }
        fs::write(root.join(PATCH), "[]").unwrap();
        fs::write(root.join(MODULE), "user file").unwrap();
        assert!(install(root).is_err());
        assert!(remove(root).is_err());
        assert_eq!(fs::read_to_string(root.join(MODULE)).unwrap(), "user file");
        assert_eq!(fs::read_to_string(root.join(PATCH)).unwrap(), "[]");
    }

    #[test]
    fn stale_patch_does_not_get_overwritten_or_leave_staging_files() {
        let dir = profile();
        let path = dir.path().join(PATCH);
        fs::write(&path, "- id: edited\n").unwrap();
        assert!(replace(&path, Some("[]"), Some(ROW)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "- id: edited\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn refuses_a_link_in_the_plugin_slot() {
        let dir = profile();
        let root = dir.path();
        let link = root.join(MODULE);
        let external = tempdir().unwrap();
        let target = external.path().join("user.txt");
        fs::write(&target, "unchanged").unwrap();
        junction::create(external.path(), &link).unwrap();
        assert!(install(root).is_err());
        assert!(remove(root).is_err());
        fs::remove_dir(&link).unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), "unchanged");
        assert!(!root.join(PATCH).exists());
    }

    #[cfg(windows)]
    #[test]
    fn locked_patch_or_module_rolls_back_without_leaving_files() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = profile();
        let root = dir.path();
        let forbid_delete = |name| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(root.join(name))
                .unwrap()
        };
        fs::write(root.join(PATCH), "[]").unwrap();
        let locked = forbid_delete(PATCH);
        assert!(install(root).unwrap_err().contains("已回滚"));
        drop(locked);
        assert_eq!(fs::read_to_string(root.join(PATCH)).unwrap(), "[]");
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
        install(root).unwrap();
        let _locked = forbid_delete(MODULE);
        assert!(remove(root).unwrap_err().contains("已回滚"));
        assert!(installed(root).unwrap());
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }
}
