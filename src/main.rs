mod busy;
mod link;
mod log;
mod paths;
mod process;
mod recycle;
mod store;
mod util;

#[cfg(not(windows))]
compile_error!("dvm supports Windows only. Cross-platform development lives on the dev branch.");

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::busy::{
    BusyChoice, InterruptGuard, StopOptions, StopReport, describe_work,
    ensure_desktop_not_restarted, ensure_desktop_stopped,
};
use crate::link::{LinkState, inspect};
use crate::log::LogMonitor;
use crate::paths::{Paths, StoreLock, is_path_within, print_paths};
use crate::process::DshFinder;
use crate::store::{
    CurrentProfile, adopt_current, create_version, current_profile, list_versions, remove_version,
    rename_version, switch_to, version_exists, version_occupied,
};
use crate::util::{display_path, validate_name};

#[derive(Parser, Debug)]
#[command(
    name = "dvm",
    bin_name = "dvm",
    version,
    about = "DeepSeek Harness Desktop profile 版本切换器",
    long_about = "dvm 用 NTFS 目录连接（junction）把 $DSH_HOME/profiles/desktop\n指向版本库中的某个 profile 变体。切换前它会先定位并结束正在使用 profile 的 Desktop 进程树；\n如果 agent 还有活动任务，会让你选择 kill、等到安全点 safe，或等任务完成 wait。\n另外提供图形界面 dvmUI.exe，与同目录的 dvm.exe 配合使用。"
)]
struct Cli {
    #[arg(long, hide = true)]
    cancel_on_stdin_close: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Debug, Clone)]
struct StopArgs {
    /// Desktop 有活动任务时怎么办：kill（立即结束）、safe（等安全点）、wait（等任务完成）
    #[arg(long, value_enum, value_name = "MODE")]
    on_busy: Option<BusyChoice>,

    /// safe/wait 的最长等待秒数；超时则取消且不切换
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    timeout: Option<u64>,

    /// safe/wait 时的状态轮询间隔（毫秒）
    #[arg(long, value_name = "MS", default_value_t = 50, value_parser = clap::value_parser!(u64).range(20..=5000))]
    poll_ms: u64,
}

impl StopArgs {
    fn options(&self) -> StopOptions {
        StopOptions {
            on_busy: self.on_busy,
            timeout_seconds: self.timeout,
            poll_ms: self.poll_ms,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 接管真实 desktop 目录（默认名 default），先准备临时链接。DVM_HOME 不能在 profile 内
    Init {
        /// 保存当前 profile 的版本名
        #[arg(default_value = "default")]
        name: String,
        #[command(flatten)]
        stop: StopArgs,
    },

    /// 同 init：接管当前未被管理的真实 desktop profile，命名为 <NAME>
    Adopt {
        name: String,
        #[command(flatten)]
        stop: StopArgs,
    },

    /// 将 desktop profile 切换到指定版本（只建立链接，不启动 Desktop）
    #[command(visible_alias = "switch")]
    Use {
        name: String,
        #[command(flatten)]
        stop: StopArgs,
    },

    /// 复制新版本，保留 node_modules 内的目录链接。拒绝补齐悬空的 desktop 入口
    #[command(visible_alias = "clone")]
    Create {
        name: String,
        /// 来源版本名或路径；省略时使用当前 desktop profile
        #[arg(long, value_name = "NAME_OR_PATH")]
        from: Option<String>,
        #[command(flatten)]
        stop: StopArgs,
    },

    /// 列出所有版本和当前的 desktop profile
    #[command(visible_alias = "ls")]
    List {
        /// 输出活动版本、入口状态和版本列表的 JSON
        #[arg(long)]
        json: bool,
    },

    /// 只输出当前版本名（未接管或链接异常时输出说明）
    #[command(visible_alias = "cur")]
    Current,

    /// 只读显示路径和进程。仅检测到单个 Desktop 进程树时判定工作状态
    #[command(visible_alias = "st")]
    Status,

    /// 重命名非活动版本，拒绝影响 desktop 入口或补齐悬空链接
    Rename { old: String, new: String },

    /// 将非活动版本移入 Windows 回收站。无法回收时不改用永久删除
    ///
    /// 需要终端确认或 --yes。开始回收前可按 Ctrl+C 取消，开始后等待系统返回。
    /// 还原前请确认原位置没有同名版本。
    #[command(visible_alias = "rm")]
    Remove {
        name: String,
        /// 跳过确认，仍只移入回收站
        #[arg(long, short)]
        yes: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("错误：{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if cli.cancel_on_stdin_close {
        match &cli.command {
            Commands::Init { stop, .. }
            | Commands::Adopt { stop, .. }
            | Commands::Use { stop, .. }
            | Commands::Create { stop, .. }
                if stop.on_busy.is_some() => {}
            Commands::Remove { yes: true, .. } => {}
            _ => return Err("图形界面取消通道需要明确的 --on-busy 或 --yes。".into()),
        }
        busy::watch_cancellation_pipe()?;
    }
    let paths = Paths::discover().map_err(|e| format!("无法确定 DSH 路径: {e}"))?;
    match cli.command {
        Commands::Init { name, stop } => cmd_adopt(&paths, &name, &stop),
        Commands::Adopt { name, stop } => cmd_adopt(&paths, &name, &stop),
        Commands::Use { name, stop } => cmd_use(&paths, &name, &stop),
        Commands::Create { name, from, stop } => cmd_create(&paths, &name, from.as_deref(), &stop),
        Commands::List { json } => cmd_list(&paths, json),
        Commands::Current => cmd_current(&paths),
        Commands::Status => cmd_status(&paths),
        Commands::Rename { old, new } => cmd_rename(&paths, &old, &new),
        Commands::Remove { name, yes } => cmd_remove(&paths, &name, yes),
    }
}

fn cmd_adopt(paths: &Paths, name: &str, stop: &StopArgs) -> Result<(), String> {
    validate_name(name)?;
    let _lock = StoreLock::acquire(paths).map_err(|e| format!("无法锁定版本库: {e}"))?;
    if version_exists(paths, name)? {
        return Err(format!(
            "版本 '{name}' 已存在；如需使用它请运行 dvm use {name}"
        ));
    }
    if version_occupied(paths, name)? {
        return Err(format!(
            "版本 '{name}' 的目标路径已被占用（存在非受管条目）；请先清理该路径或换一个名字"
        ));
    }
    match inspect(&paths.profile).map_err(|e| e.to_string())? {
        LinkState::Missing => {
            return Err(format!(
                "{} 不存在；请先启动一次 DSH Desktop 让它创建 profile，或检查 DSH_HOME",
                display_path(&paths.profile)
            ));
        }
        LinkState::RealDir => {}
        LinkState::DirLink(_) => {
            return Err("desktop profile 已经是目录链接（可能已经初始化过）；请用 dvm list 和 dvm current 查看".into());
        }
        _ => return Err(format!("{} 不是目录", display_path(&paths.profile))),
    }
    let report = ensure_desktop_stopped(paths, &stop.options())?;
    announce_stop(&report);
    let interrupt = InterruptGuard::arm()?;
    interrupt.check()?;
    let outcome = adopt_current(paths, name, || {
        interrupt.check()?;
        ensure_desktop_not_restarted()?;
        interrupt.check()
    })?;
    if outcome.moved {
        println!(
            "已接管 desktop profile，并保存为版本 '{name}'（原目录移动到版本库，原位置现在是目录链接）。"
        );
    } else {
        let s = outcome.stats.unwrap_or_default();
        println!(
            "已接管 desktop profile，并复制保存为版本 '{name}'（跨卷复制：{} 文件, {} 目录, {} 目录链接）。",
            s.files, s.dirs, s.dir_links
        );
    }
    if let Some(warning) = outcome.cleanup_warning {
        eprintln!("注意：{warning}");
    }
    println!("现在可以运行 dvm create <新版本> 创建变体，或运行 dvm use <版本>。");
    if report.was_running && report.pids_stopped > 0 {
        println!("请重新启动 DeepSeek Harness Desktop。");
    }
    Ok(())
}

fn preflight_use(paths: &Paths, name: &str) -> Result<bool, String> {
    validate_name(name)?;
    if !version_exists(paths, name)? {
        let available = list_versions(paths).map_err(|e| format!("无法读取版本库: {e}"))?;
        return Err(if available.is_empty() {
            "版本库为空；请先运行 dvm init [名字] 接管当前 desktop profile".into()
        } else {
            format!("版本 '{name}' 不存在。可用版本：{}", available.join(", "))
        });
    }
    match current_profile(paths).map_err(|e| format!("无法检查 desktop profile: {e}"))? {
        current if current.is_active(name) => return Ok(true),
        CurrentProfile::UnmanagedDir => {
            return Err("desktop profile 仍是未被管理的真实目录；请先运行 dvm init [名字]".into());
        }
        CurrentProfile::Other => {
            return Err(format!("{} 不是目录链接", display_path(&paths.profile)));
        }
        _ => {}
    }
    Ok(false)
}

fn cmd_use(paths: &Paths, name: &str, stop: &StopArgs) -> Result<(), String> {
    // Validate the target before stopping anything. Re-check under the lock.
    let _early = preflight_use(paths, name)?;
    let _lock = StoreLock::acquire(paths).map_err(|e| format!("无法锁定版本库: {e}"))?;
    let already = preflight_use(paths, name)?;
    if already {
        println!("desktop profile 已经是 '{name}'，无需切换。");
        return Ok(());
    }
    let report = ensure_desktop_stopped(paths, &stop.options())?;
    announce_stop(&report);
    let interrupt = InterruptGuard::arm()?;
    interrupt.check()?;
    let outcome = switch_to(paths, name, || {
        interrupt.check()?;
        ensure_desktop_not_restarted()?;
        interrupt.check()
    })?;
    println!(
        "已将 desktop profile 从“{}”切换到“{name}”。",
        outcome.previous.describe()
    );
    println!(
        "目录链接：{} -> {}",
        display_path(&paths.profile),
        display_path(&paths.version(name))
    );
    if report.was_running && report.pids_stopped > 0 {
        println!("请重新启动 DeepSeek Harness Desktop，新进程会加载 '{name}'。");
    } else {
        println!("现在启动 DeepSeek Harness Desktop 即可加载 '{name}'。");
    }
    Ok(())
}

fn cmd_create(
    paths: &Paths,
    name: &str,
    from: Option<&str>,
    stop: &StopArgs,
) -> Result<(), String> {
    validate_name(name)?;
    let _lock = StoreLock::acquire(paths).map_err(|e| format!("无法锁定版本库: {e}"))?;
    if version_exists(paths, name)? {
        return Err(format!("版本 '{name}' 已存在"));
    }
    if version_occupied(paths, name)? {
        return Err(format!(
            "版本 '{name}' 的目标路径已被占用（存在非受管条目）；请先清理该路径或换一个名字"
        ));
    }
    store::ensure_inactive(paths, name)?;
    let source: PathBuf = match from {
        Some(raw) => {
            if validate_name(raw).is_ok() && version_exists(paths, raw)? {
                paths.version(raw)
            } else {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    p
                } else {
                    std::env::current_dir().map_err(|e| e.to_string())?.join(p)
                }
            }
        }
        None => paths.profile.clone(),
    };
    if !source.is_dir() {
        return Err(format!("来源 {} 不存在或不是目录", display_path(&source)));
    }
    // Reading a profile being used by a live Desktop is not a consistent
    // snapshot (plugin files can change), so stop it first when the source is
    // the active desktop tree. An inactive version can be cloned while DSH runs.
    let source_is_active = is_path_within(&source, &paths.profile);
    let report = if source_is_active {
        let report = ensure_desktop_stopped(paths, &stop.options())?;
        announce_stop(&report);
        report
    } else {
        StopReport {
            was_running: false,
            choice: None,
            pids_stopped: 0,
            exited_on_own: false,
            idle_auto_stop: false,
        }
    };

    println!("正在复制 {} -> 版本 '{name}'…", display_path(&source));
    let interrupt = InterruptGuard::arm()?;
    interrupt.check()?;
    let stats = create_version(paths, name, &source, || {
        interrupt.check()?;
        if source_is_active {
            ensure_desktop_not_restarted()?;
        }
        interrupt.check()
    })?;
    println!(
        "已创建版本 '{name}'：{} 个文件, {} 个目录, {} 个目录链接。",
        stats.files, stats.dirs, stats.dir_links
    );
    println!("它目前不是当前版本。运行 dvm use {name} 切换过去。");
    if report.was_running && report.pids_stopped > 0 {
        println!("请重新启动 DeepSeek Harness Desktop。");
    }
    Ok(())
}

fn cmd_list(paths: &Paths, json: bool) -> Result<(), String> {
    let versions = list_versions(paths).map_err(|e| format!("无法读取版本库: {e}"))?;
    let active = current_profile(paths).map_err(|e| format!("无法检查 desktop profile: {e}"))?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "profile": display_path(&paths.profile),
                "description": active.describe(),
                "can_adopt": matches!(active, CurrentProfile::UnmanagedDir),
                "versions": versions.iter().map(|name| serde_json::json!({
                    "name": name,
                    "active": active.is_active(name),
                })).collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }
    if versions.is_empty() {
        println!("还没有任何版本。运行 dvm init [名字] 接管当前 desktop profile。");
    } else {
        for name in &versions {
            let current = active.is_active(name);
            println!("{} {name}", if current { "*" } else { " " });
        }
    }
    if !matches!(active, CurrentProfile::Managed(_)) {
        println!("当前 desktop profile：{}", active.describe());
    }
    Ok(())
}

fn cmd_current(paths: &Paths) -> Result<(), String> {
    match current_profile(paths).map_err(|e| format!("无法检查 desktop profile: {e}"))? {
        CurrentProfile::Managed(name) => println!("{name}"),
        other => println!("{}", other.describe()),
    }
    Ok(())
}

fn cmd_status(paths: &Paths) -> Result<(), String> {
    print_paths(paths);
    let current = current_profile(paths).map_err(|e| format!("无法检查 desktop profile: {e}"))?;
    let versions = list_versions(paths).map_err(|e| format!("无法读取版本库: {e}"))?;
    println!("当前版本：{}", current.describe());
    println!("版本库版本数：{}", versions.len());
    if matches!(current, CurrentProfile::Managed(_))
        && let LinkState::DirLink(target) = inspect(&paths.profile).map_err(|e| e.to_string())?
    {
        println!(
            "链接目标：{}",
            display_path(&path_from_link(&paths.profile, &target))
        );
    }

    let finder = DshFinder::new();
    println!();
    println!("进程识别方式：{}", finder.mode_description());
    let snap = finder.scan()?;
    if !snap.is_running() {
        println!("DSH Desktop：未检测到运行中的进程。");
        return Ok(());
    }
    println!(
        "DSH Desktop：运行中（主进程 {}，进程树共 {} 个进程）。",
        snap.describe_roots(),
        snap.family.len()
    );
    if snap.roots.len() > 1 {
        println!(
            "注意：检测到多个独立的 Desktop 进程树，停止操作将被拒绝。无法确定各实例对应的日志，跳过工作状态判定。"
        );
        return Ok(());
    }
    if finder.is_inside_dsh(&snap) {
        println!(
            "注意：当前 dvm 自身就在这个 DSH 进程树内；dvm use/create 会拒绝在这里结束 Desktop。"
        );
    }
    let mut monitor = LogMonitor::new();
    let logs = monitor.scan(&paths.sessions, snap.cutoff_ms());
    for warning in &logs.warnings {
        eprintln!("日志读取警告：{warning}");
    }
    let totals = logs.totals();
    println!(
        "工作状态（仅当前 Desktop 进程启动后的记录）：{}",
        describe_work(totals)
    );
    let state = if logs.is_complete() {
        "全部完成（没有活动工作）"
    } else if logs.is_safe_point() {
        "当前处于安全点（没有在途工具调用或运行中后台任务）"
    } else {
        "有活动工作或状态不确定"
    };
    println!("判定：{state}");
    let active = logs.active_sessions();
    for w in active.iter().take(12) {
        let mut parts: Vec<String> = Vec::new();
        if w.open_turn.is_some() {
            parts.push("未结束回合".into());
        }
        if w.open_step.is_some() {
            parts.push("进行中步骤".into());
        }
        if w.in_flight > 0 {
            parts.push(format!("{} 个在途工具调用", w.in_flight));
        }
        if w.jobs > 0 {
            parts.push(format!("{} 个运行中后台任务", w.jobs));
        }
        if w.pending > 0 {
            parts.push(format!("{} 条待处理队列", w.pending));
        }
        if let Some(problem) = &w.problem {
            parts.push(format!("日志问题：{problem}"));
        } else if w.uncertain {
            parts.push("日志尾部不完整（正在写入或无法解码）".into());
        }
        if parts.is_empty() {
            parts.push("活动".into());
        }
        let id = w.session_id.as_deref().unwrap_or("未知会话");
        let short: String = id.chars().take(20).collect();
        let last = w.last_type.as_deref().unwrap_or("?");
        println!("  - {short}（最近事件 {last}）：{}", parts.join("，"));
    }
    if active.len() > 12 {
        println!("  … 另有 {} 个活动会话", active.len() - 12);
    }
    let stale = logs
        .work
        .iter()
        .filter(|w| w.historical_without_current_process)
        .count();
    if stale > 0 {
        println!(
            "另有 {stale} 个会话留有旧进程的未闭合记录；它们不属于当前进程，若被自动恢复会产生新事件。"
        );
    }
    Ok(())
}

fn path_from_link(link: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        link.parent().unwrap_or(Path::new(".")).join(target)
    }
}

fn cmd_rename(paths: &Paths, old: &str, new: &str) -> Result<(), String> {
    validate_name(old)?;
    validate_name(new)?;
    let _lock = StoreLock::acquire(paths).map_err(|e| format!("无法锁定版本库: {e}"))?;
    let _interrupt = InterruptGuard::arm()?;
    rename_version(paths, old, new)?;
    println!("已将版本 '{old}' 重命名为 '{new}'。");
    Ok(())
}

fn cmd_remove(paths: &Paths, name: &str, yes: bool) -> Result<(), String> {
    validate_name(name)?;
    if !version_exists(paths, name)? {
        return Err(format!("版本 '{name}' 不存在"));
    }
    store::ensure_inactive(paths, name)?;
    if !yes {
        if !io::stdin().is_terminal() {
            return Err("删除版本需要确认；非交互模式请添加 --yes".into());
        }
        eprint!("确定要将版本 '{name}' 移入 Windows 回收站吗？[y/N]: ");
        io::stderr().flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("已取消，未删除任何内容。");
            return Ok(());
        }
    }
    let _lock = StoreLock::acquire(paths).map_err(|e| format!("无法锁定版本库: {e}"))?;
    let interrupt = InterruptGuard::arm()?;
    remove_version(paths, name, |path| recycle::recycle(path, &interrupt))?;
    println!("已将版本 '{name}' 移入 Windows 回收站。可在回收站中还原到原位置。");
    Ok(())
}

fn announce_stop(report: &StopReport) {
    if !report.was_running {
        return;
    }
    if report.exited_on_own {
        println!("DSH Desktop 在等待期间已自行退出。");
    } else if report.idle_auto_stop {
        println!(
            "DSH Desktop 空闲，已结束其进程树（{} 个进程）。",
            report.pids_stopped
        );
    } else {
        match report.choice {
            Some(BusyChoice::Kill) => {
                println!(
                    "已按 kill 结束 DSH Desktop 进程树（{} 个进程）。",
                    report.pids_stopped
                );
            }
            Some(BusyChoice::Safe) => {
                println!(
                    "已在安全点结束 DSH Desktop 进程树（{} 个进程）。",
                    report.pids_stopped
                );
            }
            Some(BusyChoice::Wait) => {
                println!(
                    "当前任务已完成，已结束 DSH Desktop 进程树（{} 个进程）。",
                    report.pids_stopped
                );
            }
            None => println!(
                "已结束 DSH Desktop 进程树（{} 个进程）。",
                report.pids_stopped
            ),
        }
    }
}
