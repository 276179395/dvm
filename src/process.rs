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

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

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
                    if !is_desktop_host_cmd(&p.cmd) {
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
        let mut suspended: Vec<u32> = Vec::new();
        let mut suspended_set: HashSet<u32> = HashSet::new();

        for _attempt in 0..64 {
            let snap = self.scan();
            if snap.family.is_empty() {
                // Any pids suspended earlier but now gone are harmless; if the
                // tree disappeared entirely there is nothing left to stop.
                return Ok(if suspended.is_empty() {
                    None
                } else {
                    Some(FrozenTree {
                        pids: suspended,
                        disarmed: false,
                    })
                });
            }
            let mut added = false;
            // Root first: once it is stopped it cannot spawn new children.
            let mut ordered: Vec<&ProcInfo> = snap.family.iter().collect();
            ordered.sort_by_key(|p| !snap.roots.iter().any(|r| r.pid == p.pid));
            for p in ordered {
                if suspended_set.contains(&p.pid) {
                    continue;
                }
                match suspend_pid(p.pid) {
                    Ok(()) => {
                        suspended_set.insert(p.pid);
                        suspended.push(p.pid);
                        added = true;
                    }
                    Err(e) if is_no_such_process(&e) => {}
                    Err(e) => {
                        let _ = resume_pids(&suspended);
                        return Err(format!(
                            "could not suspend DSH process {} ({}): {e}",
                            p.pid, p.name
                        ));
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
            let after = self.scan();
            let all_suspended = after.family.iter().all(|p| suspended_set.contains(&p.pid));
            if all_suspended && !added {
                suspended.sort_unstable();
                return Ok(Some(FrozenTree {
                    pids: suspended,
                    disarmed: false,
                }));
            }
            if added || !all_suspended {
                continue;
            }
        }
        let _ = resume_pids(&suspended);
        Err("the DSH process tree kept changing; could not freeze it as one unit".into())
    }

    /// Refresh the system table and return which of `pids` still exist.
    pub fn alive(&mut self, pids: &[u32]) -> Vec<u32> {
        self.refresh();
        pids.iter()
            .copied()
            .filter(|pid| self.system.process(Pid::from_u32(*pid)).is_some())
            .collect()
    }

    pub fn wait_pids_gone(&mut self, pids: &[u32], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.alive(pids).is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

pub struct FrozenTree {
    pids: Vec<u32>,
    /// Once the caller resumes or kills the tree, Drop must not signal those
    /// PIDs again: a dead PID can be reused by an unrelated process.
    disarmed: bool,
}

impl FrozenTree {
    pub fn pids(&self) -> &[u32] {
        &self.pids
    }

    pub fn covers(&self, snap: &DshSnapshot) -> bool {
        snap.family.iter().all(|p| self.pids.contains(&p.pid))
    }

    /// Forget the tree without resuming or killing it (it has already exited).
    pub fn disarm(&mut self) {
        self.disarmed = true;
    }

    pub fn resume(&mut self) -> Result<(), String> {
        self.disarmed = true;
        resume_pids(&self.pids)
            .map_err(|e| format!("could not resume DSH after the requested state went away: {e}"))
    }

    /// Terminate every suspended process. The returned count is the number of
    /// successful kill calls; callers still wait until the PIDs disappear.
    pub fn kill(&mut self) -> Vec<(u32, io::Error)> {
        self.disarmed = true;
        let mut failures = Vec::new();
        for &pid in &self.pids {
            if let Err(e) = terminate_pid(pid)
                && !is_no_such_process(&e)
            {
                failures.push((pid, e));
            }
        }
        failures
    }
}

impl Drop for FrozenTree {
    fn drop(&mut self) {
        // If we are dropped without kill (an error path), resume the tree. If it
        // was already killed this is a harmless no-op.
        if !self.disarmed {
            let _ = resume_pids(&self.pids);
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
    #[cfg(all(unix, not(target_os = "macos")))]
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

fn is_desktop_host_cmd(cmd: &[String]) -> bool {
    cmd.iter().any(|arg| {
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
    use std::ptr;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
        fn GetLastError() -> u32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(handle: *mut c_void) -> i32;
        fn NtResumeProcess(handle: *mut c_void) -> i32;
    }

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

    fn last_error() -> io::Error {
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    }

    fn with_process<T>(
        pid: u32,
        access: u32,
        f: impl FnOnce(*mut c_void) -> Result<T, io::Error>,
    ) -> Result<T, io::Error> {
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(last_error());
        }
        let result = f(handle);
        unsafe { CloseHandle(handle) };
        result
    }

    pub fn suspend(pid: u32) -> io::Result<()> {
        with_process(pid, PROCESS_SUSPEND_RESUME, |h| {
            let status = unsafe { NtSuspendProcess(h) };
            if status >= 0 {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "NtSuspendProcess failed with NTSTATUS 0x{:08X}",
                    status as u32
                )))
            }
        })
    }

    pub fn resume(pid: u32) -> io::Result<()> {
        with_process(pid, PROCESS_SUSPEND_RESUME, |h| {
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
    }

    pub fn terminate(pid: u32) -> io::Result<()> {
        with_process(pid, PROCESS_TERMINATE, |h| {
            let ok = unsafe { TerminateProcess(h, 1) };
            if ok != 0 { Ok(()) } else { Err(last_error()) }
        })
    }

    #[allow(dead_code)]
    fn _unused() {
        let _ = ptr::null_mut::<c_void>();
    }
}

#[cfg(unix)]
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
}

fn suspend_pid(pid: u32) -> io::Result<()> {
    os::suspend(pid)
}
fn resume_pids(pids: &[u32]) -> io::Result<()> {
    let mut first_error = None;
    for &pid in pids.iter().rev() {
        if let Err(e) = os::resume(pid)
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
fn terminate_pid(pid: u32) -> io::Result<()> {
    os::terminate(pid)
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
}
