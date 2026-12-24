//! Find the running DSH Desktop process tree, and stop it only as a whole tree.
//! Suspending first makes "check the work state, then stop at that exact state"
//! meaningful: the agent cannot advance between the check and the kill.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

use crate::util::{display_path, now_ms};

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub name: String,
    pub exe: Option<PathBuf>,
    pub cmd: Vec<String>,
    pub cmdline: String,
    pub started_epoch_ms: u64,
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

    /// Timestamp just before the oldest host process started.
    pub fn cutoff_ms(&self) -> i64 {
        self.roots
            .iter()
            .map(|p| p.started_epoch_ms)
            .min()
            .unwrap_or(0) as i64
    }

    pub fn describe_roots(&self) -> String {
        self.roots
            .iter()
            .map(|p| format!("{} ({})", p.pid, p.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

enum Mode {
    Marker(String),
    Install(Option<PathBuf>),
}

pub struct DshFinder {
    system: System,
    mode: Mode,
}

impl DshFinder {
    pub fn new() -> io::Result<Self> {
        let kind = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always);
        let system = System::new_with_specifics(RefreshKind::nothing().with_processes(kind))
            .map_err(|e| io::Error::other(e.to_string()))?;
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
        Ok(Self { system, mode })
    }

    pub fn mode_description(&self) -> String {
        match &self.mode {
            Mode::Marker(_) => "DVM_DSH_CMDLINE_MARKER (test/dev mode)".into(),
            Mode::Install(Some(p)) => display_path(p),
            Mode::Install(None) => {
                "host-process command-line detection (set DVM_DSH_EXE to be explicit)".into()
            }
        }
    }

    fn refresh(&mut self) {
        let kind = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always);
        self.system
            .refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    }

    fn procs(&self) -> Vec<ProcInfo> {
        let now = now_ms().max(0) as u64;
        self.system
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
                    started_epoch_ms: now.saturating_sub(p.run_time().saturating_mul(1000)),
                }
            })
            .collect()
    }

    pub fn scan(&mut self) -> DshSnapshot {
        self.refresh();
        let all = self.procs();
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
                    if !is_allowed_host_executable(p, &install) || !is_desktop_host_cmd(&p.cmd) {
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
        // Keep only the first occurrence of every root; root_ids is a set.
        let mut roots: Vec<ProcInfo> = all
            .iter()
            .filter(|p| root_ids.contains(&p.pid))
            .cloned()
            .collect();
        roots.sort_by_key(|p| p.pid);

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
        family.sort_by_key(|p| p.pid);
        DshSnapshot { roots, family }
    }

    pub fn current_pid(&self) -> u32 {
        std::process::id()
    }

    /// True when this CLI is itself a descendant of the running desktop. That
    /// is the normal case inside a DSH terminal; stopping it would kill us too.
    pub fn is_inside_dsh(&self, snap: &DshSnapshot) -> bool {
        snap.contains(self.current_pid())
    }

    /// Suspend the whole current tree. Returns `None` if there is no tree.
    pub fn freeze_current(&mut self) -> Result<Option<FrozenTree>, String> {
        let mut suspended: Vec<FrozenProc> = Vec::new();

        for _attempt in 0..64 {
            let snap = self.scan();
            if snap.family.is_empty() {
                if suspended.is_empty() {
                    return Ok(None);
                }
                // The tree disappeared while we were freezing it. Some
                // suspended helper processes may still be alive outside the
                // detected tree, so resume them before reporting no tree.
                if let Err(e) = resume_frozen(&suspended) {
                    return Err(format!(
                        "DSH 进程树在冻结过程中消失，且恢复已挂起进程失败: {e}"
                    ));
                }
                return Ok(None);
            }
            let mut added = false;
            // Root first: once it is stopped it cannot spawn new children.
            let mut ordered: Vec<&ProcInfo> = snap.family.iter().collect();
            ordered.sort_by_key(|p| !snap.roots.iter().any(|r| r.pid == p.pid));
            for p in ordered {
                if is_frozen_identity(&suspended, p.pid) {
                    continue;
                }
                match os::suspend_process(p.pid, None) {
                    Ok(Some(creation_time)) => {
                        suspended.push(FrozenProc {
                            pid: p.pid,
                            creation_time,
                        });
                        added = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let resume = resume_frozen(&suspended);
                        let base = format!("无法挂起 DSH 进程 {}（{}）: {e}", p.pid, p.name);
                        return Err(match resume {
                            Ok(()) => format!("{base}；此前已挂起的进程已恢复"),
                            Err(re) => format!("{base}；此前已挂起进程恢复失败: {re}"),
                        });
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
            let after = self.scan();
            if after.family.is_empty() {
                if suspended.is_empty() {
                    return Ok(None);
                }
                if let Err(e) = resume_frozen(&suspended) {
                    return Err(format!(
                        "DSH 进程树在冻结过程中消失，且恢复已挂起进程失败: {e}"
                    ));
                }
                return Ok(None);
            }
            let all_suspended = after
                .family
                .iter()
                .all(|p| is_frozen_identity(&suspended, p.pid));
            if all_suspended && !added {
                suspended.sort_by_key(|p| p.pid);
                return Ok(Some(FrozenTree {
                    procs: suspended,
                    disarmed: false,
                }));
            }
        }
        match resume_frozen(&suspended) {
            Ok(()) => Err("DSH 进程树持续变化，无法将其作为整体冻结".into()),
            Err(e) => Err(format!(
                "DSH 进程树持续变化，无法将其作为整体冻结；恢复已挂起进程失败: {e}"
            )),
        }
    }

    pub fn wait_tree_gone(&mut self, tree: &FrozenTree, timeout: Duration) -> bool {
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

#[derive(Debug, Clone, Copy)]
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
        snap.family.iter().all(|p| {
            let Ok(Some(actual)) = os::process_creation_time(p.pid) else {
                return false;
            };
            self.procs
                .iter()
                .any(|frozen| frozen.pid == p.pid && frozen.creation_time == actual)
        })
    }

    pub fn resume(&mut self) -> Result<(), String> {
        resume_frozen(&self.procs).map_err(|e| format!("恢复 DSH 进程失败: {e}"))?;
        self.disarmed = true;
        Ok(())
    }

    /// Terminate every suspended process. The returned count is the number of
    /// successful kill calls; callers still wait until the PIDs disappear.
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
        failures
    }

    fn all_gone(&self) -> bool {
        self.procs
            .iter()
            .all(|proc| match os::process_creation_time(proc.pid) {
                Ok(None) => true,
                Ok(Some(actual)) => actual != proc.creation_time,
                Err(_) => false,
            })
    }
}

impl Drop for FrozenTree {
    fn drop(&mut self) {
        // If we are dropped without kill (an error path), resume the tree. If it
        // was already killed this is a harmless no-op.
        if !self.disarmed
            && let Err(e) = resume_frozen(&self.procs)
        {
            eprintln!("警告：未能恢复被挂起的 DSH 进程: {e}");
        }
    }
}

fn default_install_exe() -> Option<PathBuf> {
    let local = env::var_os("LOCALAPPDATA")?;
    let p = PathBuf::from(local)
        .join("Programs")
        .join("DeepSeek Harness")
        .join("DeepSeek Harness.exe");
    Some(p)
}

fn normalize_path(s: &str) -> String {
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(s).to_string());
    s.to_ascii_lowercase()
        .trim_end_matches(['\\', '/'])
        .to_string()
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
    // ERROR_INVALID_PARAMETER when the pid vanished; ERROR_NOT_FOUND in some wrappers.
    matches!(e.raw_os_error(), Some(87) | Some(1168) | Some(3))
}

fn is_frozen_identity(frozen: &[FrozenProc], pid: u32) -> bool {
    for proc in frozen.iter().filter(|p| p.pid == pid) {
        match os::process_creation_time(pid) {
            Ok(Some(actual)) if actual == proc.creation_time => {
                return true;
            }
            Ok(Some(_)) | Ok(None) => {}
            // If identity cannot be queried, do not suspend a process twice.
            Err(_) => return true,
        }
    }
    false
}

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
        fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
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

fn resume_frozen(procs: &[FrozenProc]) -> io::Result<()> {
    let mut first_error = None;
    for proc in procs.iter().rev() {
        if let Err(e) = os::resume_process(proc.pid, Some(proc.creation_time))
            && !is_no_such_process(&e)
            && first_error.is_none()
        {
            first_error = Some(e);
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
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
            started_epoch_ms: 0,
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
            &proc_with_exe(r"C:\Program Files\nodejs\node.exe", "node.exe"),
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
            &proc_with_exe(r"C:\Program Files\nodejs\node.exe", "node.exe"),
            &None
        ));
    }

    #[test]
    fn process_identity_detects_pid_reuse() {
        let pid = std::process::id();
        let actual = os::process_creation_time(pid).unwrap().unwrap();
        assert!(is_frozen_identity(
            &[FrozenProc {
                pid,
                creation_time: actual,
            }],
            pid
        ));
        let stale = FrozenProc {
            pid,
            creation_time: actual.wrapping_add(1),
        };
        assert!(!is_frozen_identity(std::slice::from_ref(&stale), pid));
        let tree = FrozenTree {
            procs: vec![stale],
            disarmed: true,
        };
        assert!(tree.all_gone(), "stale identity must not be signalled");
    }
}
