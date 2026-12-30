use super::*;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

const ELECTRON: &str = "deepseek-harness";

pub fn default_install_exe() -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME")?);
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    [
        data.join("deepseek-harness/launch"),
        home.join("AppImages/deepseek_harness.appimage"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn proc_path(pid: u32, file: &str) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}")).join(file)
}

struct Stat {
    ppid: u32,
    ticks: u64,
    state: u8,
}

fn stat(path: &Path) -> io::Result<Stat> {
    let raw = fs::read(path)?;
    // comm may contain spaces, right parentheses, or non-UTF-8 bytes.
    let end = raw.iter().rposition(|&b| b == b')').ok_or_else(bad_stat)?;
    let tail = std::str::from_utf8(&raw[end + 1..]).map_err(|_| bad_stat())?;
    let mut fields = tail.split_ascii_whitespace();
    let state = fields.next().ok_or_else(bad_stat)?.as_bytes()[0];
    let ppid = fields
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad_stat)?;
    let ticks = fields
        .nth(17)
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad_stat)?;
    Ok(Stat { ppid, ticks, state })
}

fn bad_stat() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "无法解析 /proc/stat 中的进程身份",
    )
}

fn gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

impl Stat {
    fn exited(&self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x')
    }
}

pub(super) fn procs() -> Result<Vec<ProcInfo>, String> {
    let enumerate = || -> io::Result<Vec<ProcInfo>> {
        let mut processes = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                continue;
            };
            let path = entry.path();
            let state = match stat(&path.join("stat")) {
                Ok(state) if !state.exited() => state,
                Ok(_) => continue,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e),
            };
            // Keep ancestry for all processes. Only same-user entries can
            // become roots. Privileged descendants still have to be verified.
            let owner = match entry.metadata() {
                Ok(meta) => meta.uid(),
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e),
            };
            let (exe, cmd, name) = if owner == unsafe { libc::geteuid() } {
                let exe = fs::read_link(path.join("exe")).ok();
                let raw = fs::read(path.join("cmdline")).unwrap_or_default();
                let cmd: Vec<String> = raw
                    .strip_suffix(b"\0")
                    .unwrap_or(&raw)
                    .split(|&b| b == 0)
                    .filter(|arg| !arg.is_empty())
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect();
                let name = fs::read_to_string(path.join("comm"))
                    .unwrap_or_default()
                    .trim_end()
                    .to_owned();
                (exe, cmd, name)
            } else {
                (None, Vec::new(), String::new())
            };
            processes.push(ProcInfo {
                pid,
                ppid: Some(state.ppid),
                name,
                exe,
                cmdline: cmd.join(" "),
                cmd,
                creation_time: state.ticks,
            });
        }
        Ok(processes)
    };
    let processes = enumerate().map_err(|e| format!("无法枚举 /proc：{e}"))?;
    if !processes.iter().any(|p| p.pid == std::process::id()) {
        return Err("进程列表不完整，无法确认 Desktop 状态。".into());
    }
    Ok(processes)
}

fn proc_env(pid: u32, keys: &[&str]) -> io::Result<Vec<Option<OsString>>> {
    let raw = fs::read(proc_path(pid, "environ"))?;
    Ok(keys
        .iter()
        .map(|key| {
            raw.split(|&b| b == 0)
                .find_map(|entry| entry.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
                .map(|value| OsStr::from_bytes(value).to_os_string())
        })
        .collect())
}

fn uses_fuse(pid: u32) -> io::Result<bool> {
    for entry in fs::read_dir(proc_path(pid, "fd"))? {
        match fs::read_link(entry?.path()) {
            Ok(target) if target == Path::new("/dev/fuse") => return Ok(true),
            Ok(_) => {}
            Err(e) if gone(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn is_appimage(exe: &Path) -> bool {
    exe.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
}

fn appimage_matches(p: &ProcInfo, path: &Path, install: &Path) -> io::Result<bool> {
    let vars = proc_env(p.pid, &["APPDIR", "APPIMAGE"])?;
    Ok(
        vars[0].as_deref().map(Path::new) == p.exe.as_deref().and_then(Path::parent)
            && vars[1].as_deref().map(Path::new).is_some_and(|image| {
                image == install
                    || image == path
                    || fs::canonicalize(image).is_ok_and(|p| p == install)
            }),
    )
}

pub(super) fn roots(
    all: &[ProcInfo],
    configured: Option<&Path>,
) -> Result<(HashSet<u32>, HashSet<u32>), String> {
    let path = configured.ok_or("找不到 DeepSeek Harness 启动文件。请检查 Gear Lever 安装，或将 DVM_DSH_EXE 设为 AppImage 的绝对路径。")?;
    if !path.is_absolute() {
        return Err("DVM_DSH_EXE 必须是 AppImage 或 Desktop 可执行文件的绝对路径。".into());
    }
    let install = fs::canonicalize(path).map_err(|e| {
        format!(
            "无法定位 Desktop 启动文件 {}：{e}，请检查 DVM_DSH_EXE",
            display_path(path)
        )
    })?;
    let by_pid: HashMap<_, _> = all.iter().map(|p| (p.pid, p)).collect();
    let parent = |p: &ProcInfo| {
        p.ppid
            .and_then(|id| by_pid.get(&id))
            .copied()
            .filter(|parent| parent.creation_time <= p.creation_time)
    };
    let mut roots = HashSet::new();
    let mut mount_helpers = HashSet::new();
    let mut candidates = Vec::new();
    for p in all {
        let Some(exe) = &p.exe else {
            if p.name == "deepseek-harnes" {
                candidates.push(p);
            }
            continue;
        };
        // After an AppImage update /proc/<pid>/exe may have the deleted suffix.
        let raw = exe.as_os_str().as_bytes();
        let running_exe = Path::new(OsStr::from_bytes(
            raw.strip_suffix(b" (deleted)").unwrap_or(raw),
        ));
        let renderer = p.cmd.iter().skip(1).any(|a| a.starts_with("--type="))
            || p.cmd.first().is_some_and(|arg0| {
                arg0.strip_prefix(exe.to_str().unwrap_or_default())
                    .is_some_and(|args| {
                        args.split_ascii_whitespace()
                            .any(|a| a.starts_with("--type="))
                    })
            });
        let host = is_desktop_host_cmd(&p.cmd);
        if running_exe == install {
            if is_appimage(&install) {
                match uses_fuse(p.pid) {
                    Ok(true) => {
                        mount_helpers.insert(p.pid);
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) if gone(&e) => continue,
                    Err(e) => {
                        return Err(format!("无法识别 AppImage 进程 {} 的挂载角色：{e}", p.pid));
                    }
                }
            }
            if !renderer && !host {
                roots.insert(p.pid);
            }
        } else if running_exe.file_name() == Some(OsStr::new(ELECTRON)) {
            candidates.push(p);
            if renderer {
                continue;
            }
            match appimage_matches(p, path, &install) {
                Ok(false) => continue,
                Err(e) if gone(&e) => continue,
                Err(e) => {
                    return Err(format!(
                        "无法核实 Desktop 候选进程 {} 的 AppImage 路径：{e}",
                        p.pid
                    ));
                }
                Ok(true) => {}
            }
            // Electron overwrites argv/environ to set its process title. The
            // bundled Host retains the AppImage markers as separate env entries.
            let mut top = p;
            let mut seen = HashSet::new();
            while let Some(up) = parent(top).filter(|up| up.exe == p.exe) {
                if !seen.insert(top.pid) {
                    return Err("Desktop 候选进程的父子关系无法核实，请重试。".into());
                }
                top = up;
            }
            if !host || top.pid != p.pid {
                roots.insert(top.pid);
            }
        }
    }

    // Helpers without the AppImage variables are only accepted as descendants
    // of an identified root. This includes the Electron main before Host starts.
    for p in candidates {
        let mut node = p;
        let mut seen = HashSet::new();
        while !roots.contains(&node.pid) && seen.insert(node.pid) {
            let Some(up) = parent(node) else { break };
            node = up;
        }
        if !roots.contains(&node.pid)
            && process_creation_time(p.pid).is_ok_and(|time| time.is_none())
        {
            continue;
        }
        if !roots.contains(&node.pid) {
            return Err(format!(
                "无法将 Desktop 候选进程 {}（{}）关联到已核实的启动文件。请等待 Desktop 启动完成，或退出该实例并检查 DVM_DSH_EXE。",
                p.pid,
                p.exe
                    .as_deref()
                    .map_or_else(|| p.name.clone(), display_path)
            ));
        }
    }
    Ok((roots, mount_helpers))
}

fn host_for_root<'a>(root: &ProcInfo, snapshot: &'a DshSnapshot) -> Option<&'a ProcInfo> {
    let mut hosts = snapshot
        .family
        .iter()
        .filter(|p| p.exe.is_some() && p.exe == root.exe && is_desktop_host_cmd(&p.cmd));
    let host = hosts.next()?;
    hosts.next().is_none().then_some(host)
}

pub(super) fn home_process<'a>(root: &'a ProcInfo, snapshot: &'a DshSnapshot) -> &'a ProcInfo {
    host_for_root(root, snapshot).unwrap_or(root)
}

pub(super) fn check_home(pid: u32, expected: &Path) -> Result<(), String> {
    let vars = proc_env(pid, &["DSH_HOME", "HOME"])
        .map_err(|e| format!("无法读取 Desktop 的 DSH_HOME（PID {pid}）：{e}"))?;
    let home = vars[0]
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            vars[1]
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| Path::new(v).join(".dsh"))
        })
        .ok_or("无法确定运行中的 Desktop 使用的 DSH_HOME。")?;
    let home = if home.is_relative() {
        fs::read_link(proc_path(pid, "cwd"))
            .map_err(|e| format!("无法确认 Desktop 的工作目录：{e}"))?
            .join(home)
    } else {
        home
    };
    if crate::paths::canonical_or_absolute(&home) != crate::paths::canonical_or_absolute(expected) {
        return Err(format!(
            "运行中的 Desktop 使用 {}，当前操作使用 {}。请使用相同的 DSH_HOME，或先退出该实例。",
            display_path(&home),
            display_path(expected)
        ));
    }
    Ok(())
}

pub(super) fn pin_restart(path: &Path, snapshot: &DshSnapshot) -> Option<Restart> {
    let [root] = snapshot.roots.as_slice() else {
        return None;
    };
    let exe = fs::canonicalize(path).ok()?;
    let image = fs::File::open(&exe).ok()?;
    let identity = image_identity(&image.metadata().ok()?);
    if root.exe.as_deref() == Some(&exe) {
        if image_identity(&fs::metadata(proc_path(root.pid, "exe")).ok()?) != identity {
            return None;
        }
    } else {
        let source = home_process(root, snapshot);
        if !appimage_matches(source, path, &exe).ok()? {
            return None;
        }
    }
    Some(Restart {
        exe,
        _image: image,
        identity,
        launcher: path.to_path_buf(),
    })
}

pub(super) fn image_identity(meta: &fs::Metadata) -> (u64, u64, u64, i64, i64) {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    )
}

fn boot_millis() -> u64 {
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_BOOTTIME includes time spent suspended, like /proc start ticks.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut clock) };
    assert_eq!(rc, 0, "CLOCK_BOOTTIME");
    clock.tv_sec as u64 * 1000 + clock.tv_nsec as u64 / 1_000_000
}

pub(super) fn cutoff_ms(ticks: u64) -> i64 {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    assert!(hz > 0, "_SC_CLK_TCK");
    crate::util::now_ms() - boot_millis() as i64
        + (u128::from(ticks) * 1000 / hz as u128).min(i64::MAX as u128) as i64
}

pub(super) fn process_creation_time(pid: u32) -> io::Result<Option<u64>> {
    match stat(&proc_path(pid, "stat")) {
        Ok(s) => Ok((!s.exited()).then_some(s.ticks)),
        Err(e) if gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn has_exited(proc: FrozenProc) -> io::Result<bool> {
    Ok(process_creation_time(proc.pid)? != Some(proc.creation_time))
}

fn signal(pid: u32, expected: Option<u64>, signal: libc::c_int) -> io::Result<Option<u64>> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if gone(&e) {
            return Ok(None);
        }
        return Err(e);
    }
    // The pidfd remains bound to the original process across PID reuse.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let s = match stat(&proc_path(pid, "stat")) {
        Ok(s) if !s.exited() && Some(s.ticks) == expected => s,
        Ok(_) => return Ok(None),
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    if signal == libc::SIGSTOP && matches!(s.state, b'T' | b't') {
        return Err(io::Error::other("进程已由其他操作挂起，请恢复后重试"));
    }
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if rc == 0 {
        Ok(Some(s.ticks))
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn suspend_process(pid: u32, expected: Option<u64>) -> io::Result<Option<u64>> {
    signal(pid, expected, libc::SIGSTOP)
}

pub(super) fn resume_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
    signal(pid, expected, libc::SIGCONT).map(|_| ())
}

pub(super) fn terminate_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
    signal(pid, expected, libc::SIGKILL).map(|_| ())
}

pub(super) fn is_frozen(p: FrozenProc) -> io::Result<bool> {
    for thread in fs::read_dir(proc_path(p.pid, "task"))? {
        match stat(&thread?.path().join("stat")) {
            Ok(s) if s.state == b'T' || s.exited() => {}
            Ok(_) => return Ok(false),
            Err(e) if gone(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(process_creation_time(p.pid)? == Some(p.creation_time))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    struct Fixture(Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn appimage_uses_a_stable_launcher_and_rejects_an_update_during_switch() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let image = dir.join("DeepSeek Harness.AppImage");
        let launch = dir.join("launch");
        let mount = dir.join(".mount_fake");
        fs::create_dir(&mount).unwrap();
        let electron = mount.join(ELECTRON);
        fs::copy("/bin/bash", &electron).unwrap();
        let script = "#!/bin/sh\nprintf '%s' \"$DESKTOPINTEGRATION\" > \"$DSH_HOME/restarted\"\n";
        fs::write(&image, script).unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&image, &launch).unwrap();
        let fake = Fixture(
            Command::new(&electron)
                .arg0("bash")
                .args(["-c", "read -r"])
                .stdin(Stdio::piped())
                .env("APPDIR", &mount)
                .env("APPIMAGE", &image)
                .env("DSH_HOME", dir)
                .spawn()
                .unwrap(),
        );
        let pid = fake.0.id();
        let expected = vec![
            Some(mount.clone().into_os_string()),
            Some(image.clone().into_os_string()),
        ];
        for _ in 0..100 {
            if proc_env(pid, &["APPDIR", "APPIMAGE"])
                .as_ref()
                .is_ok_and(|vars| vars == &expected)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(proc_env(pid, &["APPDIR", "APPIMAGE"]).unwrap(), expected);
        let mut root = ProcInfo {
            pid,
            ppid: None,
            name: ELECTRON.into(),
            exe: Some(electron),
            cmd: vec![ELECTRON.into()],
            cmdline: ELECTRON.into(),
            creation_time: process_creation_time(pid).unwrap().unwrap(),
        };
        assert_eq!(
            roots(&[root.clone()], Some(&launch)).unwrap().0,
            HashSet::from([pid])
        );
        root.cmd.push("--type=renderer".into());
        assert!(roots(&[root.clone()], Some(&launch)).is_err());
        root.cmd.pop();

        // Model the packaged Electron main after it has rewritten its
        // environment. Only the bundled Host can prove the AppImage origin.
        let mut host = root.clone();
        host.cmd.push("/app/dsh-desktop-host/lib/index.js".into());
        root.pid = std::process::id();
        root.creation_time = process_creation_time(root.pid).unwrap().unwrap();
        host.ppid = Some(root.pid);
        assert_eq!(
            roots(&[root.clone(), host.clone()], Some(&launch))
                .unwrap()
                .0,
            HashSet::from([root.pid]),
        );
        let snapshot = DshSnapshot {
            roots: vec![root.clone()],
            family: vec![root.clone(), host],
        };
        let home_pid = home_process(&root, &snapshot).pid;
        assert_eq!(home_pid, pid);
        assert!(check_home(home_pid, dir).is_ok());
        assert!(check_home(home_pid, &mount).is_err());
        let target = pin_restart(&launch, &snapshot).unwrap();
        target.launch(dir).unwrap();
        let result = dir.join("restarted");
        for _ in 0..100 {
            if fs::read_to_string(&result)
                .as_deref()
                .is_ok_and(|s| s == "1")
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(result).unwrap(), "1");
        fs::remove_file(&launch).unwrap();
        let update = dir.join("Updated.AppImage");
        fs::write(&update, script).unwrap();
        symlink(update, launch).unwrap();
        assert!(target.launch(dir).is_err());
    }
}
