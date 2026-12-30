use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::{busy::InterruptGuard, util::display_path};

pub fn recycle(path: &Path, guard: &InterruptGuard) -> Result<(), String> {
    guard.check()?;
    // Keep terminal Ctrl+C on dvm. Once GIO starts, wait for its result.
    let output = Command::new("gio")
        .args(["trash", "--"])
        .arg(path)
        .process_group(0)
        .output()
        .map_err(|e| format!("无法运行 gio trash，请检查是否安装 GLib/GIO：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "无法确认 {} 已移入回收站，请检查原位置和回收站：{}",
            display_path(path),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}
