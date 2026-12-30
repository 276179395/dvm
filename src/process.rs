//! Find the running DSH Desktop process tree, and stop it only as a whole tree.
//! Suspending first makes "check the work state, then stop at that exact state"
//! meaningful: the agent cannot advance between the check and the kill.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
#[cfg(windows)]
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(target_os = "linux"))]
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};

use crate::util::display_path;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
pub(crate) use os::process_creation_time;

/// Keep the verified executable open without write/delete sharing through the
/// link swap. Never replay a command line or launch a detected script host.
#[derive(Debug)]
pub struct Restart {
    exe: PathBuf,
    _image: std::fs::File,
    #[cfg(target_os = "linux")]
    identity: (u64, u64, u64, i64, i64),
    #[cfg(target_os = "linux")]
    launcher: PathBuf,
}

impl Restart {
    pub fn launch(&self, home: &Path) -> io::Result<()> {
        use std::process::{Command, Stdio};
        if std::fs::canonicalize(&self.exe)? != self.exe {
            return Err(io::Error::other("Desktop 启动路径已改变"));
        }
        let mut command = Command::new(&self.exe);
        #[cfg(target_os = "linux")]
        {
            if std::fs::canonicalize(&self.launcher)? != self.exe
                || linux::image_identity(&std::fs::metadata(&self.exe)?) != self.identity
            {
                return Err(io::Error::other("Desktop AppImage 已被替换"));
            }
            command.env_remove("APPDIR").env_remove("APPIMAGE");
            if self
                .exe
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
            {
                command.env("DESKTOPINTEGRATION", "1");
            }
        }
        command
            .current_dir(self.exe.parent().expect("absolute executable"))
            .env("DSH_HOME", home)
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }
}

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub name: String,
    pub exe: Option<PathBuf>,
    pub cmd: Vec<String>,
    pub cmdline: String,
    pub creation_time: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DshSnapshot {
    pub roots: Vec<ProcInfo>,
    pub family: Vec<ProcInfo>,
}

impl DshSnapshot {
    pub fn is_running(&self) -> bool {
        !self.roots.is_empty()
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.family.iter().any(|p| p.pid == pid)
    }

    pub fn validate_for_stop(&self, initial: &Self) -> Result<(), String> {
        if self.contains(std::process::id()) {
            return Err("dvm 自己位于 Desktop 进程树内，请在独立终端运行。".into());
        }
        if self.roots.len() > 1 {
            return Err("检测到多个独立的 Desktop 进程树，无法确认各自使用的 DSH_HOME。请先手动退出多余实例。".into());
        }
        if self.is_running()
            && !self
                .roots
                .iter()
                .map(ProcInfo::identity)
                .eq(initial.roots.iter().map(ProcInfo::identity))
        {
            return Err("等待期间 Desktop 主进程已更换，未继续操作，请重试。".into());
        }
        Ok(())
    }

    /// A process can lose its ancestry when a parent exits. Never treat a
    /// missing tree member as exited solely because it is no longer detected.
    pub fn check_departures(&self, next: &Self) -> Result<(), String> {
        let remaining: HashSet<_> = next.family.iter().map(ProcInfo::identity).collect();
        let mut live = Vec::new();
        for member in &self.family {
            let id = member.identity();
            if !remaining.contains(&id)
                && !os::has_exited(id).map_err(|e| {
                    format!(
                        "无法确认原 Desktop 进程 {} 已退出: {e}，profile 未改动",
                        id.pid
                    )
                })?
            {
                live.push(id.pid.to_string());
            }
        }
        if !live.is_empty() {
            return Err(format!(
                "原 Desktop 进程树仍有残留 PID {}，已中止，profile 未改动。请确认这些进程退出后重试。",
                live.join(", ")
            ));
        }
        Ok(())
    }

    pub fn cutoff_ms(&self) -> i64 {
        self.roots
            .iter()
            .map(|p| {
                #[cfg(target_os = "linux")]
                return linux::cutoff_ms(p.creation_time);
                #[cfg(not(target_os = "linux"))]
                return (p.creation_time.saturating_sub(116_444_736_000_000_000) / 10_000) as i64;
            })
            .min()
            .unwrap_or(0)
    }

    pub fn describe_roots(&self) -> String {
        self.roots
            .iter()
            .map(|p| format!("{} ({})", p.pid, p.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl ProcInfo {
    fn identity(&self) -> FrozenProc {
        FrozenProc {
            pid: self.pid,
            creation_time: self.creation_time,
        }
    }
}

enum Mode {
    Marker(String),
    Install(Option<PathBuf>),
}

pub struct DshFinder {
    mode: Mode,
}

impl DshFinder {
    #[cfg(all(test, windows))]
    pub fn for_test(marker: String) -> Self {
        assert!(!marker.is_empty());
        Self {
            mode: Mode::Marker(marker),
        }
    }

    pub fn new() -> Self {
        let mode = match env::var("DVM_DSH_CMDLINE_MARKER")
            .ok()
            .filter(|s| !s.is_empty())
        {
            Some(marker) => Mode::Marker(marker),
            None => {
                let exe = env::var_os("DVM_DSH_EXE")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(default_install_exe);
                Mode::Install(exe)
            }
        };
        Self { mode }
    }

    pub fn host<'a>(&self, snapshot: &'a DshSnapshot) -> Result<&'a ProcInfo, String> {
        // Marker mode is confined to disposable test hosts.
        if matches!(self.mode, Mode::Marker(_))
            && let [root] = snapshot.roots.as_slice()
        {
            return Ok(root);
        }
        let install = match &self.mode {
            Mode::Install(Some(path)) => Some(normalize_path(&path.to_string_lossy())),
            _ => None,
        };
        let mut hosts = snapshot
            .family
            .iter()
            .filter(|p| is_desktop_host_cmd(&p.cmd) && is_allowed_host_executable(p, &install));
        let host = hosts
            .next()
            .ok_or("找不到 Desktop Host，无法连接 dvm-bridge，请检查 Desktop 版本及 DVM_DSH_EXE")?;
        if hosts.next().is_some() {
            return Err("检测到多个 Desktop Host，无法确认协作插件身份".into());
        }
        Ok(host)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn restart_target(&self, _snapshot: &DshSnapshot) -> Option<Restart> {
        None
    }

    #[cfg(target_os = "linux")]
    pub fn restart_target(&self, snapshot: &DshSnapshot) -> Option<Restart> {
        let Mode::Install(Some(path)) = &self.mode else {
            return None;
        };
        linux::pin_restart(path, snapshot)
    }

    #[cfg(target_os = "linux")]
    pub fn check_home(&self, snapshot: &DshSnapshot, expected: &Path) -> Result<(), String> {
        if matches!(self.mode, Mode::Install(_))
            && let [root] = snapshot.roots.as_slice()
        {
            linux::check_home(linux::home_process(root, snapshot).pid, expected)?;
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn restart_target(&self, snapshot: &DshSnapshot) -> Option<Restart> {
        use std::os::windows::fs::OpenOptionsExt;
        let Mode::Install(Some(expected)) = &self.mode else {
            return None;
        };
        let [root] = snapshot.roots.as_slice() else {
            return None;
        };
        let actual = root.exe.as_ref()?;
        if !expected.is_absolute()
            || !expected.extension()?.eq_ignore_ascii_case("exe")
            || is_desktop_host_cmd(&root.cmd)
            || normalize_path(actual.to_str()?) != normalize_path(expected.to_str()?)
        {
            return None;
        }
        let exe = std::fs::canonicalize(actual).ok()?;
        let image = std::fs::File::options()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(&exe)
            .ok()?;
        Some(Restart { exe, _image: image })
    }

    pub fn mode_description(&self) -> String {
        match &self.mode {
            Mode::Marker(_) => "DVM_DSH_CMDLINE_MARKER (test/dev mode)".into(),
            Mode::Install(Some(p)) => display_path(p),
            #[cfg(target_os = "linux")]
            Mode::Install(None) => {
                "未找到 AppImage 启动路径，请检查 Gear Lever 或 DVM_DSH_EXE".into()
            }
            #[cfg(not(target_os = "linux"))]
            Mode::Install(None) => {
                "host-process command-line detection (set DVM_DSH_EXE to be explicit)".into()
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn procs() -> Result<Vec<ProcInfo>, String> {
        // A fresh enumeration avoids carrying cached metadata across PID reuse.
        let kind = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always);
        let system = System::new_with_specifics(RefreshKind::nothing().with_processes(kind))
            .map_err(|e| format!("无法枚举进程: {e}"))?;
        if system
            .process(sysinfo::Pid::from_u32(std::process::id()))
            .is_none()
        {
            return Err("进程列表不完整，无法确认 Desktop 状态。".into());
        }
        Ok(system
            .processes()
            .iter()
            .map(|(pid, p)| {
                let cmd: Vec<String> = p
                    .cmd()
                    .iter()
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                ProcInfo {
                    pid: pid.as_u32(),
                    ppid: p.parent().map(|p| p.as_u32()),
                    name: p.name().to_string_lossy().into_owned(),
                    exe: p.exe().map(Path::to_path_buf),
                    cmdline: cmd.join(" "),
                    cmd,
                    creation_time: 0,
                }
            })
            .collect())
    }

    pub fn scan(&self) -> Result<DshSnapshot, String> {
        #[cfg(not(target_os = "linux"))]
        let before = os::now_filetime();
        #[cfg(target_os = "linux")]
        let mut all = linux::procs()?;
        #[cfg(not(target_os = "linux"))]
        let all = Self::procs()?;
        #[cfg(not(target_os = "linux"))]
        let by_pid: HashMap<u32, &ProcInfo> = all.iter().map(|p| (p.pid, p)).collect();
        let mut root_ids: HashSet<u32> = HashSet::new();

        match &self.mode {
            Mode::Marker(marker) => {
                for p in &all {
                    if p.cmdline.contains(marker.as_str()) {
                        root_ids.insert(p.pid);
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Mode::Install(install_exe) => {
                let (identified, mount_helpers) = linux::roots(&all, install_exe.as_deref())?;
                root_ids = identified;
                all.retain(|p| !mount_helpers.contains(&p.pid));
            }
            #[cfg(not(target_os = "linux"))]
            Mode::Install(install_exe) => {
                let install = install_exe
                    .as_ref()
                    .map(|p| normalize_path(&p.to_string_lossy()));
                // Packaged Electron main: the executable path is the install
                // path and there is no Chromium child switch / asar child script.
                if let Some(install) = &install {
                    for p in &all {
                        let Some(exe) = &p.exe else { continue };
                        if normalize_path(&exe.to_string_lossy()) != *install {
                            continue;
                        }
                        let child_switch = p
                            .cmd
                            .iter()
                            .skip(1)
                            .any(|a| a.to_ascii_lowercase().starts_with("--type="));
                        let asar_child = p.cmdline.to_ascii_lowercase().contains("app.asar");
                        if !child_switch && !asar_child {
                            root_ids.insert(p.pid);
                        }
                    }
                }
                // Official host (and dev Electron): find the dsh-desktop-host
                // entry script as a separate argv token, then climb same-exe
                // ancestors to the app's main process.
                for p in &all {
                    if (cfg!(windows) && !is_allowed_host_executable(p, &install))
                        || !is_desktop_host_cmd(&p.cmd)
                    {
                        continue;
                    }
                    let mut top = p;
                    let mut guard = 0;
                    while let Some(ppid) = top.ppid {
                        guard += 1;
                        if guard > 64 {
                            break;
                        }
                        let Some(parent) = by_pid.get(&ppid) else {
                            break;
                        };
                        let same_exe = match (&top.exe, &parent.exe) {
                            (Some(a), Some(b)) => {
                                normalize_path(&a.to_string_lossy())
                                    == normalize_path(&b.to_string_lossy())
                            }
                            (None, None) => true,
                            _ => false,
                        };
                        if !same_exe {
                            break;
                        }
                        top = parent;
                    }
                    root_ids.insert(top.pid);
                }
            }
        }

        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in &all {
            if let Some(ppid) = p.ppid {
                children.entry(ppid).or_default().push(p.pid);
            }
        }
        let mut family_ids: HashSet<u32> = root_ids.clone();
        let mut queue: VecDeque<u32> = root_ids.iter().copied().collect();
        while let Some(pid) = queue.pop_front() {
            if let Some(kids) = children.get(&pid) {
                for &kid in kids {
                    if family_ids.insert(kid) {
                        queue.push_back(kid);
                    }
                }
            }
        }
        let mut family: Vec<ProcInfo> = all
            .into_iter()
            .filter(|p| family_ids.contains(&p.pid))
            .collect();
        // Reject a PID reused between enumeration and opening its handle.
        for proc in &mut family {
            let time = os::process_creation_time(proc.pid)
                .map_err(|e| format!("无法确认进程 {} 的身份: {e}", proc.pid))?
                .filter(|&time| {
                    #[cfg(target_os = "linux")]
                    return time == proc.creation_time;
                    #[cfg(not(target_os = "linux"))]
                    return time != 0 && time <= before;
                })
                .ok_or_else(|| format!("枚举期间进程 {} 已退出或更换，请重试", proc.pid))?;
            proc.creation_time = time;
        }
        snapshot_from_family(family, &root_ids)
    }

    pub fn current_pid(&self) -> u32 {
        std::process::id()
    }

    /// True when this CLI is itself a descendant of the running desktop. That
    /// is the normal case inside a DSH terminal; stopping it would kill us too.
    pub fn is_inside_dsh(&self, snap: &DshSnapshot) -> bool {
        snap.contains(self.current_pid())
    }

    /// Freeze exactly the identities just inspected. Retry a changing tree
    /// only after all processes suspended in this attempt have been resumed.
    pub fn freeze_current(&self, snap: &DshSnapshot) -> Result<Option<FrozenTree>, String> {
        snap.validate_for_stop(snap)?;
        let mut tree = FrozenTree {
            procs: Vec::new(),
            disarmed: false,
        };
        let mut ordered: Vec<_> = snap.family.iter().collect();
        ordered.sort_by_key(|p| !snap.roots.iter().any(|r| r.pid == p.pid));
        for p in ordered {
            match os::suspend_process(p.pid, Some(p.creation_time)) {
                Ok(Some(_)) => tree.procs.push(p.identity()),
                Ok(None) => {
                    tree.resume()?;
                    return Ok(None);
                }
                Err(e) => {
                    let detail = format!("无法挂起 DSH 进程 {}（{}）: {e}", p.pid, p.name);
                    return Err(tree.abort(&detail));
                }
            }
        }
        tree.procs.sort_by_key(|p| p.pid);
        Ok(Some(tree))
    }

    pub fn wait_tree_gone(&self, tree: &FrozenTree, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if tree.all_gone() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn snapshot_from_family(
    mut family: Vec<ProcInfo>,
    root_ids: &HashSet<u32>,
) -> Result<DshSnapshot, String> {
    family.sort_by_key(|p| p.pid);
    let times: HashMap<_, _> = family.iter().map(|p| (p.pid, p.creation_time)).collect();
    let mut roots = Vec::new();
    for p in &family {
        if let Some(parent) = p.ppid.and_then(|pid| times.get(&pid)) {
            if *parent > p.creation_time {
                return Err(format!(
                    "进程 {} 的父进程身份不可信，可能发生 PID 复用，请重试",
                    p.pid
                ));
            }
        } else if root_ids.contains(&p.pid) {
            roots.push(p.clone());
        }
    }
    if !family.is_empty() && roots.is_empty() {
        return Err("无法确定 Desktop 进程树的根进程，请重试".into());
    }
    Ok(DshSnapshot { roots, family })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrozenProc {
    pid: u32,
    creation_time: u64,
}

pub struct FrozenTree {
    procs: Vec<FrozenProc>,
    /// Once the caller resumes or kills the tree, Drop must not signal those
    /// PIDs again: a dead PID can be reused by an unrelated process.
    disarmed: bool,
}

impl FrozenTree {
    pub fn pids(&self) -> Vec<u32> {
        let mut pids: Vec<u32> = self.procs.iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    pub fn covers(&self, snap: &DshSnapshot) -> bool {
        self.procs
            .iter()
            .copied()
            .eq(snap.family.iter().map(ProcInfo::identity))
    }

    #[cfg(target_os = "linux")]
    pub fn verify_frozen(&self) -> Result<(), String> {
        for &proc in &self.procs {
            match linux::is_frozen(proc) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(format!(
                        "Desktop 进程 {} 未完全挂起，profile 未改动，请重试。",
                        proc.pid
                    ));
                }
                Err(e) => return Err(format!("无法核实 Desktop 进程 {} 已挂起：{e}", proc.pid)),
            }
        }
        Ok(())
    }

    pub fn abort(&mut self, reason: &str) -> String {
        match self.resume() {
            Ok(()) => reason.to_owned(),
            Err(e) => format!("{reason}；{e}"),
        }
    }

    pub fn resume(&mut self) -> Result<(), String> {
        resume_frozen(&mut self.procs).map_err(|e| format!("恢复 DSH 进程失败: {e}"))?;
        self.disarmed = true;
        Ok(())
    }

    /// Keep only failed terminations armed for resume on partial failure.
    pub fn kill(&mut self) -> Vec<(u32, io::Error)> {
        let mut failures = Vec::new();
        for proc in &self.procs {
            if let Err(e) = os::terminate_process(proc.pid, Some(proc.creation_time))
                && !is_no_such_process(&e)
            {
                failures.push((proc.pid, e));
            }
        }
        // On a partial failure the caller still tries to resume the tree; keep
        // Drop armed until that resume succeeds so frozen processes are retried.
        self.disarmed = failures.is_empty();
        if !self.disarmed {
            self.procs
                .retain(|p| failures.iter().any(|(pid, _)| *pid == p.pid));
        }
        failures
    }

    fn all_gone(&self) -> bool {
        self.procs
            .iter()
            .all(|p| os::has_exited(*p).unwrap_or(false))
    }
}

impl Drop for FrozenTree {
    fn drop(&mut self) {
        // If we are dropped without kill (an error path), resume the tree. If it
        // was already killed this is a harmless no-op.
        if !self.disarmed
            && let Err(e) = resume_frozen(&mut self.procs)
        {
            eprintln!("警告：未能恢复被挂起的 DSH 进程: {e}");
        }
    }
}

fn default_install_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let local = env::var_os("LOCALAPPDATA")?;
        let p = PathBuf::from(local)
            .join("Programs")
            .join("DeepSeek Harness")
            .join("DeepSeek Harness.exe");
        Some(p)
    }
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from(
            "/Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        linux::default_install_exe()
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    {
        None
    }
}

fn normalize_path(s: &str) -> String {
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(s).to_string());
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
            .trim_end_matches(['\\', '/'])
            .to_string()
    }
    #[cfg(not(windows))]
    {
        s.trim_end_matches('/').to_string()
    }
}

fn is_allowed_host_executable(p: &ProcInfo, install: &Option<String>) -> bool {
    if let Some(install) = install {
        // When the install path is known, only the main Desktop executable
        // (plus same-exe host children) may be treated as part of the tree.
        return p
            .exe
            .as_ref()
            .is_some_and(|exe| normalize_path(&exe.to_string_lossy()) == *install);
    }
    // No known install path (for example a dev host): only accept the
    // Desktop-related executable names, together with the script token check.
    let name = p
        .exe
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| p.name.to_ascii_lowercase());
    matches!(
        name.as_str(),
        "node.exe" | "electron.exe" | "deepseek harness.exe"
    )
}

fn is_desktop_host_cmd(cmd: &[String]) -> bool {
    cmd.iter().skip(1).any(|arg| {
        let norm = arg.replace('\\', "/").to_ascii_lowercase();
        norm.ends_with("@deepseek-ai/dsh-desktop-host/lib/index.js")
            || norm.ends_with("dsh-desktop-host/lib/index.js")
            || norm.ends_with("@deepseek-ai/dsh-desktop-host/lib/bin.js")
    })
}

fn is_no_such_process(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        // ERROR_INVALID_PARAMETER when the pid vanished; ERROR_NOT_FOUND in some wrappers.
        matches!(e.raw_os_error(), Some(87) | Some(1168) | Some(3))
    }
    #[cfg(not(windows))]
    {
        e.raw_os_error() == Some(3) // ESRCH
    }
}

#[cfg(windows)]
mod os {
    use super::*;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, timeout_ms: u32) -> u32;
        fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
        fn GetSystemTimePreciseAsFileTime(time: *mut FileTime);
        fn GetProcessTimes(
            handle: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetLastError() -> u32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(handle: *mut c_void) -> i32;
        fn NtResumeProcess(handle: *mut c_void) -> i32;
    }

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    fn last_error() -> io::Error {
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    }

    pub fn now_filetime() -> u64 {
        let mut time = FileTime { low: 0, high: 0 };
        unsafe { GetSystemTimePreciseAsFileTime(&mut time) };
        ((time.high as u64) << 32) | time.low as u64
    }

    fn creation_time(handle: *mut c_void) -> io::Result<u64> {
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        let ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        if ok == 0 {
            Err(last_error())
        } else {
            Ok(((creation.high as u64) << 32) | creation.low as u64)
        }
    }

    fn with_matching_process<T>(
        pid: u32,
        access: u32,
        expected_creation: Option<u64>,
        f: impl FnOnce(*mut c_void, u64) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let handle = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            let e = last_error();
            return if is_no_such_process(&e) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        let result = match creation_time(handle) {
            Ok(creation) if expected_creation.is_none_or(|expected| expected == creation) => {
                f(handle, creation).map(Some)
            }
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        };
        unsafe { CloseHandle(handle) };
        result
    }

    pub fn has_exited(proc: FrozenProc) -> io::Result<bool> {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        // A terminated process may still have open handles (e.g. its parent).
        with_matching_process(
            proc.pid,
            SYNCHRONIZE,
            Some(proc.creation_time),
            |handle, _| match unsafe { WaitForSingleObject(handle, 0) } {
                0 => Ok(true),
                258 => Ok(false),
                _ => Err(last_error()),
            },
        )
        .map(|state| state.unwrap_or(true))
    }

    pub fn process_creation_time(pid: u32) -> io::Result<Option<u64>> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            let e = last_error();
            return if is_no_such_process(&e) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        let result = creation_time(handle).map(Some);
        unsafe { CloseHandle(handle) };
        result
    }

    pub fn suspend_process(pid: u32, expected: Option<u64>) -> io::Result<Option<u64>> {
        with_matching_process(pid, PROCESS_SUSPEND_RESUME, expected, |h, creation| {
            let status = unsafe { NtSuspendProcess(h) };
            if status >= 0 {
                Ok(creation)
            } else {
                Err(io::Error::other(format!(
                    "NtSuspendProcess failed with NTSTATUS 0x{:08X}",
                    status as u32
                )))
            }
        })
    }

    pub fn resume_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
        with_matching_process(pid, PROCESS_SUSPEND_RESUME, expected, |h, _| {
            let status = unsafe { NtResumeProcess(h) };
            if status >= 0 {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "NtResumeProcess failed with NTSTATUS 0x{:08X}",
                    status as u32
                )))
            }
        })
        .map(|_| ())
    }

    pub fn terminate_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
        with_matching_process(pid, PROCESS_TERMINATE, expected, |h, _| {
            let ok = unsafe { TerminateProcess(h, 1) };
            if ok != 0 { Ok(()) } else { Err(last_error()) }
        })
        .map(|_| ())
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod os {
    use super::*;
    pub fn suspend(pid: u32) -> io::Result<()> {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    pub fn resume(pid: u32) -> io::Result<()> {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    pub fn terminate(pid: u32) -> io::Result<()> {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn has_exited(proc: FrozenProc) -> io::Result<bool> {
        Ok(process_creation_time(proc.pid)? != Some(proc.creation_time))
    }
    pub fn now_filetime() -> u64 {
        116_444_736_000_000_000 + crate::util::now_ms() as u64 * 10_000
    }
    pub fn process_creation_time(pid: u32) -> io::Result<Option<u64>> {
        let mut system = System::new().map_err(|e| io::Error::other(e.to_string()))?;
        let pid = sysinfo::Pid::from_u32(pid);
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        Ok(system
            .process(pid)
            .map(|p| 116_444_736_000_000_000 + p.start_time() * 10_000_000))
    }
    fn signal(
        pid: u32,
        expected: Option<u64>,
        send: fn(u32) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let actual = process_creation_time(pid)?;
        if actual.is_none() || actual != expected {
            return Ok(None);
        }
        send(pid)?;
        Ok(actual)
    }
    pub fn suspend_process(pid: u32, expected: Option<u64>) -> io::Result<Option<u64>> {
        signal(pid, expected, suspend)
    }
    pub fn resume_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
        signal(pid, expected, resume).map(|_| ())
    }
    pub fn terminate_process(pid: u32, expected: Option<u64>) -> io::Result<()> {
        signal(pid, expected, terminate).map(|_| ())
    }
}

fn resume_frozen(procs: &mut Vec<FrozenProc>) -> io::Result<()> {
    let mut first_error = None;
    // Drop may retry, but never resume the same process twice.
    procs.reverse();
    procs.retain(|proc| {
        if let Err(e) = os::resume_process(proc.pid, Some(proc.creation_time))
            && !is_no_such_process(&e)
        {
            first_error.get_or_insert(e);
            return true;
        }
        false
    });
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_detection_uses_argv_path_not_substring() {
        assert!(is_desktop_host_cmd(&[
            "DeepSeek Harness.exe".into(),
            r"C:\x\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh-desktop-host\lib\index.js"
                .into()
        ]));
        assert!(!is_desktop_host_cmd(&[
            "pwsh.exe".into(),
            "Get-Process -match 'dsh-desktop-host'".into()
        ]));
    }

    #[cfg(windows)]
    #[test]
    fn normalizes_windows_prefix_and_case() {
        assert_eq!(
            normalize_path(r"\\?\C:\Program Files\X.EXE"),
            normalize_path(r"c:\program files\x.exe")
        );
    }

    fn proc_with_exe(exe: &str, name: &str) -> ProcInfo {
        ProcInfo {
            pid: 1,
            ppid: None,
            name: name.into(),
            exe: Some(PathBuf::from(exe)),
            cmd: vec![exe.into(), r"C:\app\dsh-desktop-host\lib\index.js".into()],
            cmdline: String::new(),
            creation_time: 0,
        }
    }

    #[test]
    fn host_candidates_require_a_desktop_related_executable() {
        let install = Some(normalize_path(
            r"C:\Apps\DeepSeek Harness\DeepSeek Harness.exe",
        ));
        assert!(!is_allowed_host_executable(
            &proc_with_exe(r"C:\Windows\System32\pwsh.exe", "pwsh.exe"),
            &install
        ));
        assert!(!is_allowed_host_executable(
            &proc_with_exe("node.exe", "node.exe"),
            &install
        ));
        assert!(is_allowed_host_executable(
            &proc_with_exe(
                r"C:\Apps\DeepSeek Harness\DeepSeek Harness.exe",
                "DeepSeek Harness.exe",
            ),
            &install
        ));
        assert!(is_allowed_host_executable(
            &proc_with_exe("node.exe", "node.exe"),
            &None
        ));
    }

    #[test]
    fn bridge_requires_one_host_with_the_expected_executable() {
        let path = r"C:\Apps\Desktop.exe";
        let finder = DshFinder {
            mode: Mode::Install(Some(path.into())),
        };
        let mut tree = DshSnapshot::default();
        tree.family.push(proc_with_exe("node.exe", "node"));
        assert!(finder.host(&tree).is_err());
        tree.family.push(proc_with_exe(path, "Desktop"));
        assert_eq!(finder.host(&tree).unwrap().name, "Desktop");
        let mut second = proc_with_exe(path, "Desktop");
        second.pid = 42;
        tree.family.push(second);
        assert!(finder.host(&tree).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn restart_rejects_markers_and_host_scripts_and_reports_launch_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.exe");
        std::fs::write(&path, "invalid test executable").unwrap();
        let finder = DshFinder {
            mode: Mode::Install(Some(path.clone())),
        };
        let mut tree = DshSnapshot::default();
        tree.roots
            .push(proc_with_exe(path.to_str().unwrap(), "Desktop"));
        assert!(finder.restart_target(&tree).is_none());
        tree.roots[0].cmd.truncate(1);
        assert!(
            DshFinder::for_test("fake".into())
                .restart_target(&tree)
                .is_none()
        );
        let target = finder.restart_target(&tree).unwrap();
        assert!(target.launch(dir.path()).is_err());
        assert!(std::fs::write(&path, "changed").is_err());
        drop(target);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "invalid test executable"
        );
    }

    #[test]
    fn process_identity_detects_pid_reuse() {
        let pid = std::process::id();
        let actual = os::process_creation_time(pid).unwrap().unwrap();
        let stale = FrozenProc {
            pid,
            creation_time: actual.wrapping_add(1),
        };
        assert_ne!(
            os::process_creation_time(pid).unwrap(),
            Some(stale.creation_time)
        );
        let tree = FrozenTree {
            procs: vec![stale],
            disarmed: true,
        };
        assert!(tree.all_gone(), "stale identity must not be signalled");
    }

    #[test]
    fn missing_tree_members_require_confirmed_exit() {
        let mut child = proc_with_exe("app", "app");
        child.pid = std::process::id();
        child.creation_time = os::process_creation_time(child.pid).unwrap().unwrap();
        let mut old = DshSnapshot {
            roots: vec![],
            family: vec![child.clone()],
        };
        let empty = DshSnapshot::default();
        let error = old.check_departures(&empty).unwrap_err();
        assert!(error.contains(&child.pid.to_string()));
        old.check_departures(&old).unwrap();
        old.family[0].creation_time += 1;
        old.check_departures(&empty).unwrap();
    }

    #[test]
    fn rejects_reused_parent_and_multiple_independent_roots() {
        let mut root = proc_with_exe("app", "app");
        root.creation_time = 20;
        let mut child = root.clone();
        child.pid = 2;
        child.ppid = Some(root.pid);
        child.creation_time = 19;
        let ids = HashSet::from([1, 2]);
        assert!(snapshot_from_family(vec![root.clone(), child.clone()], &ids).is_err());
        child.creation_time = 21;
        let snap = snapshot_from_family(vec![root.clone(), child.clone()], &ids).unwrap();
        assert_eq!(snap.roots.len(), 1);
        child.ppid = None;
        let other = snapshot_from_family(vec![root, child], &ids).unwrap();
        assert!(other.validate_for_stop(&other).is_err());
    }

    #[test]
    fn frozen_tree_requires_exact_identities_in_both_directions() {
        let mut p = proc_with_exe("app", "app");
        p.creation_time = 116_444_736_000_000_000 + 1234 * 10_000;
        let mut snap = DshSnapshot {
            roots: vec![p.clone()],
            family: vec![p.clone()],
        };
        #[cfg(not(target_os = "linux"))]
        assert_eq!(snap.cutoff_ms(), 1234);
        let tree = FrozenTree {
            procs: vec![p.identity()],
            disarmed: true,
        };
        assert!(tree.covers(&snap));
        snap.family[0].creation_time += 1;
        assert!(!tree.covers(&snap));
        snap.family.clear();
        assert!(!tree.covers(&snap));
        snap.family = vec![p.clone(), p];
        assert!(!tree.covers(&snap));
    }
}
