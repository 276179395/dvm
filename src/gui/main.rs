#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux"))]
mod cli;
#[cfg(any(windows, target_os = "linux"))]
mod view;

#[cfg(any(windows, target_os = "linux"))]
use std::collections::VecDeque;
#[cfg(any(windows, target_os = "linux"))]
use std::process::ChildStdin;
#[cfg(any(windows, target_os = "linux"))]
use std::sync::mpsc::TryRecvError;
#[cfg(any(windows, target_os = "linux"))]
use std::time::Duration;

#[cfg(any(windows, target_os = "linux"))]
use gpui_kit::component::input::InputState;
#[cfg(any(windows, target_os = "linux"))]
use gpui_kit::component::{Theme, ThemeMode};
#[cfg(any(windows, target_os = "linux"))]
use gpui_kit::prelude::*;
#[cfg(any(windows, target_os = "linux"))]
use gpui_kit::*;

#[cfg(any(windows, target_os = "linux"))]
use cli::{Inventory, Request, Update};

#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq)]
enum Page {
    Versions,
    Diagnostics,
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone)]
enum Operation {
    Adopt,
    Create(Option<String>),
    New,
    Switch(String),
    Rename(String),
    Remove(String),
}

#[cfg(any(windows, target_os = "linux"))]
impl Operation {
    fn label(&self) -> &'static str {
        match self {
            Self::Adopt => "接管 profile",
            Self::Create(_) => "创建副本",
            Self::New => "创建空白版本",
            Self::Switch(_) => "切换版本",
            Self::Rename(_) => "重命名",
            Self::Remove(_) => "移入回收站",
        }
    }

    fn uses_name(&self) -> bool {
        matches!(
            self,
            Self::Adopt | Self::Create(_) | Self::New | Self::Rename(_)
        )
    }

    fn may_stop_desktop(&self) -> bool {
        matches!(self, Self::Adopt | Self::Create(_) | Self::Switch(_))
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq)]
enum Policy {
    Wait,
    Safe,
    Kill,
}

#[cfg(any(windows, target_os = "linux"))]
impl Policy {
    fn cli(self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::Safe => "safe",
            Self::Kill => "kill",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Wait => "等待任务完成",
            Self::Safe => "等待安全点",
            Self::Kill => "立即结束",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Wait => "等待现有工作和排队消息处理完毕，然后结束 Desktop。",
            Self::Safe => "等待工具、后台作业和队列清空。未结束回合的内存进度可能丢失。",
            Self::Kill => "强制结束 Desktop 及其子进程，正在进行的工作可能丢失。",
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
struct Form {
    operation: Operation,
    name: Entity<InputState>,
    source: Entity<InputState>,
    timeout: Entity<InputState>,
    policy: Policy,
    error: Option<String>,
}

#[cfg(any(windows, target_os = "linux"))]
struct Dashboard {
    page: Page,
    inventory: Option<Inventory>,
    inventory_error: Option<String>,
    status: String,
    output: VecDeque<String>,
    form: Option<Form>,
    busy: bool,
    running_command: bool,
    cancel: Option<ChildStdin>,
    message: Option<(String, bool)>,
}

#[cfg(any(windows, target_os = "linux"))]
impl Dashboard {
    fn new(cx: &mut Context<Self>) -> Self {
        let mut dashboard = Self {
            page: Page::Versions,
            inventory: None,
            inventory_error: None,
            status: "正在读取 Desktop 状态…".into(),
            output: VecDeque::new(),
            form: None,
            busy: false,
            running_command: false,
            cancel: None,
            message: None,
        };
        dashboard.start(None, cx);
        dashboard
    }

    fn open(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = if matches!(operation, Operation::Adopt) {
            "default"
        } else {
            ""
        };
        let source = match &operation {
            Operation::Create(Some(name)) => name.as_str(),
            _ => "",
        };
        self.form = Some(Form {
            name: cx.new(|cx| InputState::new(window, cx).default_value(name)),
            source: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("留空使用当前 Desktop profile")
                    .default_value(source.to_owned())
            }),
            timeout: cx.new(|cx| InputState::new(window, cx).default_value("600")),
            policy: Policy::Wait,
            operation,
            error: None,
        });
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.form.as_mut() else {
            return;
        };
        let name = form.name.read(cx).value();
        let name = name.trim();
        if form.operation.uses_name() && name.is_empty() {
            form.error = Some("请输入版本名。".into());
            cx.notify();
            return;
        }
        let (command, names) = match &form.operation {
            Operation::Adopt => ("init", vec![name]),
            Operation::Create(_) => ("create", vec![name]),
            Operation::New => ("new", vec![name]),
            Operation::Switch(name) => ("use", vec![name.as_str()]),
            Operation::Rename(old) => ("rename", vec![old.as_str(), name]),
            Operation::Remove(name) => ("remove", vec![name.as_str()]),
        };
        let mut args = vec![command];
        if matches!(form.operation, Operation::Remove(_)) {
            args.push("--yes");
        }
        let source = form.source.read(cx).value();
        let source_arg = format!("--from={source}");
        if matches!(form.operation, Operation::Create(_)) && !source.trim().is_empty() {
            args.push(&source_arg);
        }
        let timeout_arg;
        if form.operation.may_stop_desktop() {
            args.extend(["--on-busy", form.policy.cli()]);
            if form.policy != Policy::Kill {
                let parsed = form.timeout.read(cx).value().trim().parse::<u64>();
                let Ok(seconds @ 1..) = parsed else {
                    form.error = Some("最长等待时间须为正整数秒。".into());
                    cx.notify();
                    return;
                };
                timeout_arg = format!("--timeout={seconds}");
                args.push(&timeout_arg);
            }
        }
        args.push("--");
        args.extend(names);
        let request = Request {
            args: args.into_iter().map(str::to_owned).collect(),
            cancellable: !matches!(form.operation, Operation::Rename(_) | Operation::New),
        };
        self.form = None;
        self.output.clear();
        self.message = Some(("正在执行命令…".into(), false));
        self.start(Some(request), cx);
    }

    fn start(&mut self, request: Option<Request>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let running_command = request.is_some();
        let receiver = match cli::launch(request) {
            Ok(receiver) => receiver,
            Err(error) => {
                self.message = Some((format!("无法启动后台任务：{error}"), true));
                cx.notify();
                return;
            }
        };
        self.running_command = running_command;
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(70))
                    .await;
                let mut updates = Vec::new();
                let disconnected = loop {
                    match receiver.try_recv() {
                        Ok(update) => updates.push(update),
                        Err(TryRecvError::Empty) => break false,
                        Err(TryRecvError::Disconnected) => break true,
                    }
                };
                if updates.is_empty() && !disconnected {
                    continue;
                }
                let result = this.update(cx, |this, cx| {
                    for update in updates {
                        this.apply(update);
                    }
                    if disconnected {
                        if this.running_command {
                            this.message =
                                Some(("命令异常结束，请刷新并核对当前状态。".into(), true));
                        }
                        this.running_command = false;
                        this.busy = false;
                        this.cancel = None;
                    }
                    cx.notify();
                });
                if disconnected || result.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::CancelHandle(pipe) => self.cancel = Some(pipe),
            Update::Output(line) => {
                if self.output.len() == 200 {
                    self.output.pop_front();
                }
                self.output.push_back(line);
            }
            Update::Finished(result) => {
                self.running_command = false;
                self.cancel = None;
                self.message = Some(match result {
                    Ok(()) => ("操作完成".into(), false),
                    Err(error) => (error, true),
                });
            }
            Update::Inventory(result) => match result {
                Ok(inventory) => {
                    self.inventory = Some(inventory);
                    self.inventory_error = None;
                }
                Err(error) => {
                    self.inventory = None;
                    self.inventory_error = Some(error);
                }
            },
            Update::Status(status) => self.status = status,
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let bounds = Bounds::centered(None, size(px(1060.), px(740.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(
                            concat!(env!("CARGO_BIN_NAME"), " · Desktop Profile 管理器").into(),
                        ),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(840.), px(540.))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let dashboard = cx.new(Dashboard::new);
                    let weak = dashboard.downgrade();
                    window.on_window_should_close(cx, move |_, cx| {
                        weak.update(cx, |dashboard, cx| {
                            if !dashboard.running_command {
                                return true;
                            }
                            dashboard.message = Some((
                                "命令还在运行。请等待返回，或点击「请求取消」。".into(),
                                false,
                            ));
                            cx.notify();
                            false
                        })
                        .unwrap_or(true)
                    });
                    dashboard
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() -> std::process::ExitCode {
    eprintln!("dvmUI 支持 Windows 和 Linux。");
    std::process::ExitCode::FAILURE
}
