use std::io::{BufRead, BufReader, Read};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use serde::Deserialize;
#[cfg(windows)]
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

#[derive(Deserialize)]
pub struct Inventory {
    pub profile: String,
    pub description: String,
    pub can_adopt: bool,
    pub versions: Vec<Version>,
}

#[derive(Deserialize)]
pub struct Version {
    pub name: String,
    pub active: bool,
}

pub struct Request {
    pub args: Vec<String>,
    pub cancellable: bool,
}

pub enum Update {
    CancelHandle(ChildStdin),
    Output(String),
    Finished(Result<(), String>),
    Inventory(Result<Inventory, String>),
    Status(String),
}

pub fn launch(request: Option<Request>) -> std::io::Result<Receiver<Update>> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("dvm-worker".into())
        .spawn(move || {
            if let Some(request) = request {
                let result = run(request, &sender);
                let _ = sender.send(Update::Finished(result));
            }
            let inventory = capture(&["list", "--json"]).and_then(|output| {
                serde_json::from_str(&output)
                    .map_err(|e| format!("无法读取版本列表，请使用同一版本的 dvm：{e}"))
            });
            let _ = sender.send(Update::Inventory(inventory));
            let status = capture(&["status"]).unwrap_or_else(|error| error);
            let _ = sender.send(Update::Status(status));
        })?;
    Ok(receiver)
}

fn command() -> Result<Command, String> {
    let path = std::env::current_exe()
        .map_err(|e| format!("无法定位 dvmUI：{e}"))?
        .with_file_name(format!("dvm{}", std::env::consts::EXE_SUFFIX));
    let command = Command::new(path);
    #[cfg(windows)]
    let command = {
        let mut command = command;
        command.creation_flags(CREATE_NO_WINDOW.0);
        command
    };
    Ok(command)
}

fn launch_error(e: std::io::Error) -> String {
    format!("无法启动 dvm。请将同一版本的 dvmUI 和 dvm 放在同一目录：{e}")
}

fn capture(args: &[&str]) -> Result<String, String> {
    let result = command()?
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(launch_error)?;
    let mut output = String::from_utf8_lossy(&result.stdout).into_owned();
    output.push_str(&String::from_utf8_lossy(&result.stderr));
    if result.status.success() {
        Ok(output)
    } else {
        Err(output)
    }
}

fn run(request: Request, sender: &Sender<Update>) -> Result<(), String> {
    let mut command = command()?;
    if request.cancellable {
        command.arg("--cancel-on-stdin-close").stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command
        .args(request.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(launch_error)?;
    if let Some(pipe) = child.stdin.take() {
        let _ = sender.send(Update::CancelHandle(pipe));
    }
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    thread::scope(|scope| {
        scope.spawn(|| forward(stdout, sender));
        scope.spawn(|| forward(stderr, sender));
        let status = child.wait().map_err(|e| format!("无法等待命令结束：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("操作未成功（{status}），请查看命令输出。"))
        }
    })
}

fn forward(pipe: impl Read, sender: &Sender<Update>) {
    for line in BufReader::new(pipe).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        let _ = sender.send(Update::Output(line.trim_end_matches('\r').to_owned()));
    }
}
