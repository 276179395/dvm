use std::io::{self, IsTerminal, Read, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::ValueEnum;

use crate::bridge::Bridge;
use crate::log::{LogMonitor, ScanSnapshot, WorkTotals};
use crate::paths::Paths;
use crate::process::{DshFinder, DshSnapshot, Restart};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BusyChoice {
    /// 立即结束 Desktop 进程树。
    Kill,
    /// 等到没有在途工具调用、后台作业、排队消息、审批、上下文压缩、PTC 子工具和命令，且日志状态确定。
    /// 作业重复注册或已知活动日志仅剩会话头或空白时不放行。
    Safe,
    /// 在 safe 的基础上，继续等所有回合和步骤结束。
    /// 等待时若原进程脱离进程树但仍存活，会中止并报告 PID。
    Wait,
}

impl BusyChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::Safe => "safe",
            Self::Wait => "wait",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StopOptions {
    pub on_busy: Option<BusyChoice>,
    pub timeout_seconds: Option<u64>,
    pub poll_ms: u64,
    /// Only use/switch requests cooperation and can restart Desktop.
    pub switching: bool,
}

#[derive(Debug, Default)]
pub struct StopReport {
    pub restart: Option<Restart>,
    pub was_running: bool,
    pub choice: Option<BusyChoice>,
    pub pids_stopped: usize,
    pub exited_on_own: bool,
    /// DSH was idle: stopped without needing the user to choose a policy.
    pub idle_auto_stop: bool,
}

pub fn describe_work(t: WorkTotals) -> String {
    let mut text = format!(
        "未结束回合 {}, 进行中步骤 {}, 在途工具调用 {}, 运行中后台任务 {}, 待处理队列 {}, 未结束协作操作 {}, 无法判定的会话 {}",
        t.open_turns,
        t.open_steps,
        t.in_flight_calls,
        t.jobs,
        t.pending,
        t.operations,
        t.uncertain_sessions
    );
    if t.scan_warnings > 0 {
        text.push_str(&format!(", 扫描警告 {}", t.scan_warnings));
    }
    text
}

// SIGINT normally terminates the CLI. While an operation guard is armed,
// including while the DSH tree is suspended or a profile operation may already
// have mutated disk, the handler only records the request so the operation can
// roll back or resume/kill deliberately. Outside guarded operations it keeps
// the default exit behaviour.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static CANCEL_PIPE: OnceLock<AtomicBool> = OnceLock::new();
static HANDLER_ARMED: AtomicBool = AtomicBool::new(false);
static HANDLER_INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

pub fn watch_cancellation_pipe() -> Result<(), String> {
    let closed = CANCEL_PIPE.get_or_init(|| AtomicBool::new(false));
    thread::Builder::new()
        .name("dvm-gui-cancel".into())
        .spawn(|| {
            let _ = io::copy(&mut io::stdin().lock().take(1), &mut io::sink());
            closed.store(true, Ordering::SeqCst);
        })
        .map_err(|e| format!("无法监听图形界面的取消请求: {e}"))?;
    Ok(())
}

fn cancellation_requested() -> bool {
    INTERRUPTED.load(Ordering::SeqCst) || pipe_closed()
}

fn pipe_closed() -> bool {
    CANCEL_PIPE
        .get()
        .is_some_and(|closed| closed.load(Ordering::SeqCst))
}

fn install_interrupt_handler() -> Result<(), String> {
    HANDLER_INSTALLED
        .get_or_init(|| {
            ctrlc::set_handler(|| {
                if HANDLER_ARMED.load(Ordering::SeqCst) {
                    INTERRUPTED.store(true, Ordering::SeqCst);
                } else {
                    std::process::exit(130);
                }
            })
            .map_err(|e| format!("无法安装 Ctrl+C 处理器: {e}"))
        })
        .clone()
}

pub struct InterruptGuard {
    armed: bool,
}

impl InterruptGuard {
    /// Arm Ctrl+C handling without discarding an already pending request.
    pub fn arm() -> Result<Self, String> {
        install_interrupt_handler()?;
        HANDLER_ARMED.store(true, Ordering::SeqCst);
        Ok(Self { armed: true })
    }

    pub fn arm_fresh() -> Result<Self, String> {
        INTERRUPTED.store(false, Ordering::SeqCst);
        Self::arm()
    }

    pub fn check(&self) -> Result<(), String> {
        if cancellation_requested() {
            Err(interrupted_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        if self.armed {
            HANDLER_ARMED.store(false, Ordering::SeqCst);
            self.armed = false;
        }
    }
}

fn interrupted_error() -> String {
    if pipe_closed() {
        return "收到取消请求，profile 未改动。".into();
    }
    "已取消（Ctrl+C），profile 未改动。".into()
}

fn prompt_choice(snap: &DshSnapshot, logs: &ScanSnapshot) -> Result<BusyChoice, String> {
    let totals = logs.totals();
    eprintln!();
    eprintln!("DSH Desktop 正在运行（主进程 {}）。", snap.describe_roots());
    eprintln!("检测到桌面端有活动任务或状态暂不确定：");
    eprintln!("  {}", describe_work(totals));
    eprintln!();
    eprintln!("切换 profile 必须先结束整个桌面端进程树。请选择：");
    eprintln!("  1) kill — 直接结束 DSH 及全部子进程，然后立即切换");
    eprintln!(
        "  2) safe — 等到没有在途工具调用、没有运行中后台任务和排队消息的安全点，再结束并切换"
    );
    eprintln!("  3) wait — 等当前所有任务和后台作业完成，再结束并切换");
    eprintln!();
    if !io::stdin().is_terminal() {
        return Err(
            "当前不是交互终端；请用 --on-busy <kill|safe|wait> 明确选择如何处理正在运行的任务"
                .into(),
        );
    }
    eprint!("请输入 1/2/3（或 kill/safe/wait）: ");
    io::stderr().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("无法读取选择: {e}"))?;
    parse_choice(&line)
}

fn parse_choice(line: &str) -> Result<BusyChoice, String> {
    match line.trim().to_ascii_lowercase().as_str() {
        "1" | "kill" => Ok(BusyChoice::Kill),
        "2" | "safe" => Ok(BusyChoice::Safe),
        "3" | "wait" => Ok(BusyChoice::Wait),
        _ => Err(
            "未收到有效选择，已取消，profile 未改动。请输入 1、2、3 或 kill、safe、wait。".into(),
        ),
    }
}

fn wait_deadline(choice: BusyChoice, timeout: Option<u64>) -> Result<Option<Instant>, String> {
    if choice == BusyChoice::Kill {
        return Ok(None);
    }
    timeout
        .map(|s| {
            Instant::now()
                .checked_add(Duration::from_secs(s))
                .ok_or_else(|| "--timeout 过大，请缩短等待时间".to_string())
        })
        .transpose()
}

fn check_wait(deadline: Option<Instant>) -> Result<(), String> {
    if cancellation_requested() {
        return Err(interrupted_error());
    }
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err("等待超时，未结束 Desktop，profile 未改动。".into());
    }
    Ok(())
}

/// Make sure no managed DSH Desktop process is using the profile. A running
/// desktop with no live work is stopped without prompting; a desktop with live
/// work follows `--on-busy` or the interactive choice.
pub fn ensure_desktop_stopped(paths: &Paths, opts: &StopOptions) -> Result<StopReport, String> {
    stop_with_finder(paths, opts, &DshFinder::new(), || {})
}

fn stop_with_finder(
    paths: &Paths,
    opts: &StopOptions,
    finder: &DshFinder,
    mut after_freeze: impl FnMut(),
) -> Result<StopReport, String> {
    let initial_proc = finder.scan()?;
    if !initial_proc.is_running() {
        return Ok(StopReport::default());
    }
    #[cfg(target_os = "linux")]
    finder.check_home(&initial_proc, &paths.dsh_home)?;
    if finder.is_inside_dsh(&initial_proc) {
        return Err(
            "dvm 自己是当前 DSH Desktop 进程树的后代（例如在 DSH 的终端/工具里运行）。\
             结束 DSH 会杀死 dvm 自己，因此无法从这里安全切换；请从资源管理器打开 dvmUI.exe，或在独立终端运行 dvm。"
                .into(),
        );
    }

    initial_proc.validate_for_stop(&initial_proc)?;
    let mut monitor = LogMonitor::new();
    let logs = monitor.scan(&paths.sessions, initial_proc.cutoff_ms());
    fn idle_confirmed(state: &ScanSnapshot) -> bool {
        !state.has_live_work() && state.is_safe_point() && state.is_complete()
    }

    let mut auto_idle = idle_confirmed(&logs);
    let choice = if auto_idle {
        // No live work. Stop the idle desktop without bothering the user.
        opts.on_busy.unwrap_or(BusyChoice::Kill)
    } else if let Some(c) = opts.on_busy {
        c
    } else {
        prompt_choice(&initial_proc, &logs)?
    };
    let _interrupt_guard = InterruptGuard::arm_fresh()?;
    let deadline = wait_deadline(choice, opts.timeout_seconds)?;
    let poll = Duration::from_millis(opts.poll_ms.clamp(20, 5_000));
    let mut last_status = Instant::now() - Duration::from_secs(10);
    let cancel_hint = if CANCEL_PIPE.get().is_some() {
        "点击「请求取消」"
    } else {
        "按 Ctrl+C 取消"
    };
    let cooperative = cfg!(windows) && opts.switching && choice != BusyChoice::Kill;
    if cooperative {
        let message = match choice {
            BusyChoice::Safe => "等待 Agent 到达安全点",
            _ => "等待当前任务完成",
        };
        eprintln!("{message}（dvm-bridge）… {cancel_hint}。");
    }
    let original_host = cooperative
        .then(|| finder.host(&initial_proc))
        .transpose()?;
    let mut announced_wait = cooperative;
    let mut bridge = None;
    let mut retry_at = Instant::now();
    let bridge_ready = |bridge: &mut Option<Bridge>, snapshot: &DshSnapshot| {
        let Some(request) = bridge else {
            return Ok(!cooperative);
        };
        let host = finder.host(snapshot)?;
        if !original_host
            .is_some_and(|p| p.pid == host.pid && p.creation_time == host.creation_time)
        {
            return Err("等待期间 Desktop Host 已更换，已取消切换".into());
        }
        request.poll(snapshot)
    };

    let mut retries = 0;
    let mut current = initial_proc.clone();
    loop {
        check_wait(deadline)?;
        let next = finder.scan()?;
        check_wait(deadline)?;
        next.validate_for_stop(&initial_proc)?;
        current.check_departures(&next)?;
        current = next;
        check_wait(deadline)?;
        if !current.is_running() {
            if cooperative {
                return Err(
                    "协作等待期间 Desktop 已退出，无法复核插件状态，profile 未改动。请重试。"
                        .into(),
                );
            }
            return Ok(StopReport {
                restart: None,
                was_running: true,
                choice: if auto_idle { None } else { Some(choice) },
                pids_stopped: 0,
                exited_on_own: true,
                idle_auto_stop: auto_idle,
            });
        }
        if let Some(host) = original_host
            && bridge.is_none()
            && Instant::now() >= retry_at
        {
            bridge = Some(Bridge::new(paths, host, choice.label())?);
        }
        let plugin_ready = bridge_ready(&mut bridge, &current)?;
        let state = monitor.scan(&paths.sessions, current.cutoff_ms());
        if auto_idle && !idle_confirmed(&state) {
            // Only an explicit --on-busy permits stopping a non-idle Desktop
            // after the initial idle check turned out to be stale.
            if opts.on_busy.is_none() {
                return Err(
                    "检测到 DSH Desktop 出现新的活动或状态不确定；为避免在未确认空闲时结束桌面端，profile 未改动。请重试，或用 --on-busy 明确指定处理方式"
                        .into(),
                );
            }
            auto_idle = false;
        }
        let quick_ready = match choice {
            _ if auto_idle => idle_confirmed(&state),
            BusyChoice::Kill => true,
            BusyChoice::Safe => state.is_safe_point(),
            BusyChoice::Wait => state.is_complete(),
        };

        if plugin_ready && !quick_ready && cooperative {
            // Never leave an Agent held waiting for a log that may require
            // the Agent itself to advance. A retry gets a new request ID.
            bridge = None;
            retry_at = Instant::now() + Duration::from_secs(1);
        }
        if quick_ready && plugin_ready && bridge_ready(&mut bridge, &current)? {
            check_wait(deadline)?;
            retries += 1;
            if retries > 64 {
                return Err("Desktop 进程树持续变化，未继续操作，请重试。".into());
            }
            let Some(mut tree) = finder.freeze_current(&current)? else {
                continue;
            };
            after_freeze();
            let remaining = deadline
                .map(|d| d.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::MAX);
            thread::sleep(Duration::from_millis(60).min(remaining));
            check_wait(deadline).map_err(|e| tree.abort(&e))?;
            let after = finder.scan().map_err(|e| tree.abort(&e))?;
            after
                .validate_for_stop(&initial_proc)
                .map_err(|e| tree.abort(&e))?;
            if !tree.covers(&after) {
                current
                    .check_departures(&after)
                    .map_err(|e| tree.abort(&e))?;
                // A missing frozen member could still be alive outside the
                // detected tree. Do not silently retry with a smaller family.
                if current.family.iter().any(|p| {
                    !after
                        .family
                        .iter()
                        .any(|other| other.pid == p.pid && other.creation_time == p.creation_time)
                }) || (auto_idle && opts.on_busy.is_none())
                {
                    return Err(tree.abort("挂起后 Desktop 进程树发生变化，已取消操作，profile 未改动。请检查进程后重试。"));
                }
                tree.resume()?;
                current = after;
                continue;
            }
            #[cfg(target_os = "linux")]
            {
                tree.verify_frozen().map_err(|e| tree.abort(&e))?;
                finder
                    .check_home(&after, &paths.dsh_home)
                    .map_err(|e| tree.abort(&e))?;
            }
            let after_logs = monitor.rescan_frozen(&paths.sessions, after.cutoff_ms());
            let ready_now = if auto_idle {
                idle_confirmed(&after_logs)
            } else {
                match choice {
                    BusyChoice::Kill => true,
                    BusyChoice::Safe => after_logs.is_safe_point(),
                    BusyChoice::Wait => after_logs.is_complete(),
                }
            };
            // Drain any REVOKE sent before the Host was frozen.
            // Once frozen, the plugin cannot answer a fresh request.
            let still_ready = bridge_ready(&mut bridge, &after).map_err(|e| tree.abort(&e))?;
            if ready_now && still_ready {
                let restart = if opts.switching {
                    finder.restart_target(&after)
                } else {
                    None
                };
                let pid_count = tree.pids().len();
                check_wait(deadline).map_err(|e| tree.abort(&e))?;
                #[cfg(target_os = "linux")]
                {
                    tree.verify_frozen().map_err(|e| tree.abort(&e))?;
                    check_wait(deadline).map_err(|e| tree.abort(&e))?;
                }
                let failures = tree.kill();
                if !failures.is_empty() {
                    let detail = failures
                        .iter()
                        .map(|(pid, e)| format!("{pid}: {e}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let resume = tree.resume();
                    return Err(match resume {
                        Ok(()) => format!(
                            "无法结束部分 DSH 进程（{detail}）；仅恢复了未终止的进程，其他进程可能已经退出，请检查并重启 Desktop。profile 未改动"
                        ),
                        Err(e) => format!(
                            "无法结束部分 DSH 进程（{detail}）；部分进程可能已经退出，剩余进程恢复失败: {e}；profile 未改动"
                        ),
                    });
                }
                if !finder.wait_tree_gone(&tree, Duration::from_secs(8)) {
                    return Err(
                        "已向 DSH 进程树发出结束请求，但仍有进程未退出；profile 未改动".into(),
                    );
                }
                let post = finder.scan()?;
                if post.is_running() {
                    return Err("刚结束旧的 DSH 进程树后，又检测到新的 DSH Desktop 在运行；为安全起见未继续操作，请重试".into());
                }
                if cancellation_requested() {
                    return Err(format!(
                        "{} DSH Desktop 进程树已结束，请重新打开桌面端。",
                        interrupted_error()
                    ));
                }
                return Ok(StopReport {
                    restart,
                    was_running: true,
                    choice: if auto_idle { None } else { Some(choice) },
                    pids_stopped: pid_count,
                    exited_on_own: false,
                    idle_auto_stop: auto_idle,
                });
            }
            if cooperative && !ready_now {
                bridge = None;
                retry_at = Instant::now() + Duration::from_secs(1);
            }
            if auto_idle {
                tree.resume()?;
                if cancellation_requested() {
                    return Err(interrupted_error());
                }
                if opts.on_busy.is_none() {
                    return Err(
                        "挂起后检测到 DSH Desktop 出现新的活动或状态不确定；为避免在未确认空闲时结束桌面端，已恢复桌面端，profile 未改动"
                            .into(),
                    );
                }
                auto_idle = false;
                continue;
            }
            retries = 0;
            // Not at the requested state after all. Let the agent continue.
            tree.resume()?;
            if cancellation_requested() {
                return Err(interrupted_error());
            }
        }

        check_wait(deadline)?;
        if !announced_wait {
            match choice {
                BusyChoice::Kill => {}
                BusyChoice::Safe => eprintln!(
                    "等待安全点（无在途工具调用、无运行中后台任务和排队消息）… {cancel_hint}，profile 不会改变。"
                ),
                BusyChoice::Wait => {
                    eprintln!("等待当前任务全部完成… {cancel_hint}，profile 不会改变。")
                }
            }
            announced_wait = true;
        }
        if last_status.elapsed() >= Duration::from_secs(5) {
            let t = state.totals();
            eprintln!("仍在等待（{}）：{}", choice.label(), describe_work(t));
            last_status = Instant::now();
        }
        // Keep the pipe responsive even with a long log polling interval.
        let wake = Instant::now() + poll;
        loop {
            let end = deadline.map_or(wake, |d| d.min(wake));
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(50)));
            check_wait(deadline)?;
            if let Some(request) = &mut bridge {
                if request.poll(&current)? {
                    break;
                }
            } else if cooperative && Instant::now() >= retry_at {
                break;
            }
        }
    }
}

/// Re-check immediately before a mutating profile operation that no new
/// Desktop process started after the earlier stop.
pub fn ensure_desktop_not_restarted() -> Result<(), String> {
    let finder = DshFinder::new();
    let snap = finder.scan()?;
    if snap.is_running() {
        return Err(
            "刚结束旧的 DSH 进程树后，又检测到新的 DSH Desktop 在运行；为安全起见未继续操作，请重试"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_choice_cancels_and_kill_has_no_deadline() {
        assert!(parse_choice("").is_err());
        assert!(parse_choice("4").is_err());
        assert_eq!(parse_choice(" SAFE ").unwrap(), BusyChoice::Safe);
        assert_eq!(
            wait_deadline(BusyChoice::Kill, Some(u64::MAX)).unwrap(),
            None
        );
        assert!(check_wait(Some(Instant::now())).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn activity_after_freeze_resumes_fake_desktop() {
        use std::fs;
        use std::process::{Child, Command, Stdio};
        struct Fake(Child);
        impl Drop for Fake {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let paths = Paths {
            dsh_home: home.to_owned(),
            profile: home.join("profiles/desktop"),
            versions: home.join("dvm/versions"),
            lock_file: home.join("dvm/lock"),
            sessions: home.join("sessions"),
        };
        fs::create_dir(&paths.sessions).unwrap();
        let log = paths.sessions.join("session.v4.jsonl");
        fs::write(
            &log,
            format!(
                "{}\n",
                serde_json::json!({"type":"session","id":"test","version":4})
            ),
        )
        .unwrap();
        let marker = format!("DVM_FROZEN_TEST_{}", std::process::id());
        let finder = DshFinder::for_test(marker.clone());
        let script = format!(
            "[IO.File]::WriteAllText('ready','ok'); while (-not [IO.File]::Exists('request')) {{ Start-Sleep -Milliseconds 50 }}; [IO.File]::WriteAllText('resumed','ok'); Start-Sleep -Seconds 60 # {marker}"
        );
        let mut fake = Fake(
            Command::new("powershell.exe")
                .current_dir(home)
                .env("DSH_HOME", home)
                .env_remove("DVM_HOME")
                .env_remove("DVM_DSH_EXE")
                .env("DVM_DSH_CMDLINE_MARKER", &marker)
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let wait_for_file = |name: &str| {
            let heartbeat = home.join(name);
            let until = Instant::now() + Duration::from_secs(10);
            while !heartbeat.exists() {
                assert!(Instant::now() < until, "fake Desktop did not run");
                thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for_file("ready");
        let opts = StopOptions {
            on_busy: None,
            timeout_seconds: None,
            poll_ms: 50,
            switching: true,
        };
        let err = stop_with_finder(&paths, &opts, &finder, || {
            fs::write(home.join("request"), "ok").unwrap();
            let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
            let event = serde_json::json!({
                "type": "turn/start",
                "time": crate::util::now_ms(),
                "data": {"turn": 1}
            });
            writeln!(f, "{event}").unwrap();
        })
        .unwrap_err();
        assert!(err.contains("挂起后"), "{err}");
        assert!(fake.0.try_wait().unwrap().is_none());
        wait_for_file("resumed");
    }
}
