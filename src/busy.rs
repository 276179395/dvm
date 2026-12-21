use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::ValueEnum;

use crate::log::{LogMonitor, ScanSnapshot, WorkTotals};
use crate::paths::Paths;
use crate::process::{DshFinder, DshSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BusyChoice {
    /// End the desktop process tree immediately.
    Kill,
    /// Wait until no foreground tool call or background job is in flight.
    Safe,
    /// Wait until all current turns, steps, jobs and pending inbox work are done.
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
}

#[derive(Debug, Clone)]
pub struct StopReport {
    pub was_running: bool,
    pub choice: Option<BusyChoice>,
    pub pids_stopped: usize,
    pub exited_on_own: bool,
    /// DSH was idle: stopped without needing the user to choose a policy.
    pub idle_auto_stop: bool,
}

pub fn describe_work(t: WorkTotals) -> String {
    let mut text = format!(
        "未结束回合 {}, 进行中步骤 {}, 在途工具调用 {}, 运行中后台任务 {}, 待处理队列 {}, 无法判定的会话 {}",
        t.open_turns, t.open_steps, t.in_flight_calls, t.jobs, t.pending, t.uncertain_sessions
    );
    if t.scan_warnings > 0 {
        text.push_str(&format!(", 扫描警告 {}", t.scan_warnings));
    }
    text
}

// SIGINT normally terminates the CLI. During the short interval in which the
// DSH tree is suspended it must NOT terminate us (that would leave Desktop
// frozen), so an armed handler only records the request and lets the loop
// resume/kill deliberately. Outside that interval it keeps the default exit
// behaviour, including during long profile copies.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static HANDLER_ARMED: AtomicBool = AtomicBool::new(false);
static HANDLER_INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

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

struct InterruptGuard;

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        HANDLER_ARMED.store(false, Ordering::SeqCst);
    }
}

fn interrupted_error() -> String {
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
    eprintln!("  2) safe — 等到没有在途工具调用、没有运行中后台任务的安全点，再结束并切换");
    eprintln!("  3) wait — 等当前所有任务和后台作业完成，再结束并切换");
    eprintln!();
    if !io::stdin().is_terminal() {
        return Err(
            "当前不是交互终端；请用 --on-busy <kill|safe|wait> 明确选择如何处理正在运行的任务"
                .into(),
        );
    }
    loop {
        eprint!("请输入 1/2/3（或 kill/safe/wait）: ");
        io::stderr().flush().ok();
        let mut line = String::new();
        let n = io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("无法读取选择: {e}"))?;
        if n == 0 {
            return Err("没有收到选择，已取消，profile 未改动".into());
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "1" | "kill" => return Ok(BusyChoice::Kill),
            "2" | "safe" => return Ok(BusyChoice::Safe),
            "3" | "wait" => return Ok(BusyChoice::Wait),
            "" => continue,
            _ => eprintln!("无效输入。请输入 1、2、3，或 kill、safe、wait。"),
        }
    }
}

/// Make sure no managed DSH Desktop process is using the profile. A running
/// desktop with no live work is stopped without prompting; a desktop with live
/// work follows `--on-busy` or the interactive choice.
pub fn ensure_desktop_stopped(paths: &Paths, opts: &StopOptions) -> Result<StopReport, String> {
    let mut finder = DshFinder::new().map_err(|e| format!("无法枚举进程: {e}"))?;
    let initial_proc = finder.scan();
    if !initial_proc.is_running() {
        return Ok(StopReport {
            was_running: false,
            choice: None,
            pids_stopped: 0,
            exited_on_own: false,
            idle_auto_stop: false,
        });
    }
    if finder.is_inside_dsh(&initial_proc) {
        return Err(
            "dvm 自己是当前 DSH Desktop 进程树的后代（例如在 DSH 的终端/工具里运行）。\
             结束 DSH 会杀死 dvm 自己，因此无法从这里安全切换；请在 Windows 终端、PowerShell 或 cmd 中运行 dvm。"
                .into(),
        );
    }

    let mut monitor = LogMonitor::new();
    let logs = monitor.scan(&paths.sessions, initial_proc.cutoff_ms());
    let clean_idle = !logs.has_live_work() && logs.is_safe_point();
    let choice = if clean_idle && logs.is_complete() {
        // No live work. Stop the idle desktop without bothering the user.
        None
    } else if let Some(c) = opts.on_busy {
        Some(c)
    } else {
        Some(prompt_choice(&initial_proc, &logs)?)
    };

    let choice = choice.unwrap_or(BusyChoice::Kill);
    install_interrupt_handler()?;
    INTERRUPTED.store(false, Ordering::SeqCst);
    HANDLER_ARMED.store(true, Ordering::SeqCst);
    let _interrupt_guard = InterruptGuard;
    let started = Instant::now();
    let deadline = opts
        .timeout_seconds
        .map(|s| started + Duration::from_secs(s));
    let poll = Duration::from_millis(opts.poll_ms.clamp(20, 5_000));
    let mut last_status = Instant::now() - Duration::from_secs(10);
    let mut announced_wait = false;

    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Err(interrupted_error());
        }
        let current = finder.scan();
        if !current.is_running() {
            return Ok(StopReport {
                was_running: true,
                choice: if clean_idle { None } else { Some(choice) },
                pids_stopped: 0,
                exited_on_own: true,
                idle_auto_stop: clean_idle,
            });
        }
        let state = monitor.scan(&paths.sessions, current.cutoff_ms());
        let quick_ready = match choice {
            BusyChoice::Kill => true,
            BusyChoice::Safe => state.is_safe_point(),
            BusyChoice::Wait => state.is_complete(),
        };

        if quick_ready {
            let mut frozen = finder.freeze_current()?;
            let Some(tree) = frozen.as_mut() else {
                // The tree exited between scan and freeze.
                continue;
            };
            // Give a writer that was stopped mid-frame no chance to matter:
            // while frozen, any incomplete frame stays incomplete and counts as
            // uncertain, so we will not act on it.
            thread::sleep(Duration::from_millis(60));
            if INTERRUPTED.load(Ordering::SeqCst) {
                tree.resume()?;
                return Err(interrupted_error());
            }
            let after = finder.scan();
            if !after.is_running() {
                // Never signal pids that have already disappeared: Windows can
                // reuse a pid immediately after the process exits.
                tree.disarm();
                return Ok(StopReport {
                    was_running: true,
                    choice: Some(choice),
                    pids_stopped: 0,
                    exited_on_own: true,
                    idle_auto_stop: clean_idle,
                });
            }
            let after_logs = monitor.scan(&paths.sessions, after.cutoff_ms());
            let ready_now = tree.covers(&after)
                && match choice {
                    BusyChoice::Kill => true,
                    BusyChoice::Safe => after_logs.is_safe_point(),
                    BusyChoice::Wait => after_logs.is_complete(),
                };
            if ready_now {
                if INTERRUPTED.load(Ordering::SeqCst) {
                    tree.resume()?;
                    return Err(interrupted_error());
                }
                let pid_count = tree.pids().len();
                let failures = tree.kill();
                if !failures.is_empty() {
                    let detail = failures
                        .iter()
                        .map(|(pid, e)| format!("{pid}: {e}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let _ = tree.resume();
                    return Err(format!(
                        "无法结束部分 DSH 进程（{detail}）；桌面端已恢复，profile 未改动"
                    ));
                }
                if !finder.wait_pids_gone(tree.pids(), Duration::from_secs(8)) {
                    return Err(
                        "已向 DSH 进程树发出结束请求，但仍有进程未退出；profile 未改动".into(),
                    );
                }
                let post = finder.scan();
                if post.is_running() {
                    return Err("刚结束旧的 DSH 进程树后，又检测到新的 DSH Desktop 在运行；为安全起见未继续操作，请重试".into());
                }
                if INTERRUPTED.load(Ordering::SeqCst) {
                    return Err("已取消（Ctrl+C）：DSH Desktop 进程树已结束，但 profile 未改动；重新打开桌面端即可恢复。".into());
                }
                return Ok(StopReport {
                    was_running: true,
                    choice: if clean_idle { None } else { Some(choice) },
                    pids_stopped: pid_count,
                    exited_on_own: false,
                    idle_auto_stop: clean_idle,
                });
            }
            // Not at the requested state after all. Let the agent continue.
            tree.resume()?;
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Err(interrupted_error());
            }
        }

        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            let t = state.totals();
            return Err(format!(
                "等待超时（{} 秒）：DSH Desktop 仍在运行，profile 未改动。当前状态：{}",
                opts.timeout_seconds.unwrap_or(0),
                describe_work(t)
            ));
        }
        if !announced_wait {
            match choice {
                BusyChoice::Kill => {}
                BusyChoice::Safe => eprintln!(
                    "等待安全点（无在途工具调用、无运行中后台任务）… 按 Ctrl+C 取消，profile 不会改变。"
                ),
                BusyChoice::Wait => {
                    eprintln!("等待当前任务全部完成… 按 Ctrl+C 取消，profile 不会改变。")
                }
            }
            announced_wait = true;
        }
        if last_status.elapsed() >= Duration::from_secs(5) {
            let t = state.totals();
            eprintln!("仍在等待（{}）：{}", choice.label(), describe_work(t));
            last_status = Instant::now();
        }
        thread::sleep(poll);
    }
}
