//! Recycle a single directory. Never fall back to a delete operation.
use std::path::Path;

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    BHID_Transfer, FOLDERID_RecycleBinFolder, IShellItem, ITransferSource, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHGetKnownFolderItem,
};
use windows::core::HSTRING;

use crate::busy::InterruptGuard;
use crate::link::{self, LinkState};
use crate::util::display_path;

struct Apartment;

impl Apartment {
    fn init() -> Result<Self, String> {
        // SAFETY: called on the CLI thread, balanced by Drop on the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|e| format!("无法初始化 Windows 回收站: {e}"))?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn move_to_bin(
    path: &Path,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<IShellItem, String> {
    let error = |e: windows::core::Error| {
        format!(
            "无法确认 {} 已移入 Windows 回收站，请检查原目录和回收站。未尝试永久删除: {e}",
            display_path(path)
        )
    };
    // SAFETY: COM is initialized for the lifetime of these Shell items.
    // RecycleItem specifically requests recycling and returns the new item.
    unsafe {
        let item: IShellItem =
            SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).map_err(error)?;
        let parent = item.GetParent().map_err(error)?;
        let source: ITransferSource = parent.BindToHandler(None, &BHID_Transfer).map_err(error)?;
        let bin: IShellItem =
            SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)
                .map_err(error)?;
        if !matches!(link::inspect(path), Ok(LinkState::RealDir)) {
            return Err(format!(
                "版本目录 {} 已改变或无法检查，已取消回收",
                display_path(path)
            ));
        }
        check()?;
        source.RecycleItem(&item, &bin, 0).map_err(error)
    }
}

pub fn recycle(path: &Path, interrupt: &InterruptGuard) -> Result<(), String> {
    let _apartment = Apartment::init()?;
    move_to_bin(path, || interrupt.check())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cancel_before_recycle_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), "original").unwrap();
        let _apartment = Apartment::init().unwrap();
        let err = move_to_bin(&path, || Err("已取消".into())).unwrap_err();
        assert_eq!(err, "已取消");
        assert_eq!(fs::read_to_string(path.join("file")).unwrap(), "original");
    }

    #[test]
    #[ignore = "使用 Windows 系统回收站，立即还原本次创建的临时目录"]
    fn recycle_and_restore_temp_directory() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("dvm-test-{}", std::process::id());
        let path = dir.path().join(&name);
        let outside = dir.path().join("shared");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("value"), "keep").unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), "original").unwrap();
        crate::link::create_dir_link(&outside, &path.join("link")).unwrap();
        let _apartment = Apartment::init().unwrap();
        let item = move_to_bin(&path, || Ok(())).unwrap();
        assert!(!path.exists());
        // Restore only the exact item returned by this operation.
        unsafe {
            let target: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(dir.path().as_os_str()), None).unwrap();
            let source: ITransferSource = item
                .GetParent()
                .unwrap()
                .BindToHandler(None, &BHID_Transfer)
                .unwrap();
            source
                .MoveItem(&item, &target, &HSTRING::from(&name), 0)
                .unwrap();
        }
        assert_eq!(fs::read_to_string(path.join("file")).unwrap(), "original");
        assert_eq!(
            fs::canonicalize(path.join("link")).unwrap(),
            fs::canonicalize(outside).unwrap()
        );
        assert_eq!(fs::read_to_string(path.join("link/value")).unwrap(), "keep");
    }
}
