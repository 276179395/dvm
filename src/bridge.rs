//! CLI side of the profile plugin's cancellable WAIT request.
mod pipe;
mod protocol;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::paths::Paths;
use crate::process::{DshSnapshot, ProcInfo, process_creation_time};
use crate::util::display_path;

use protocol::Protocol;

pub struct Bridge {
    // Drop the ticket before closing the pipe so a new server cannot inherit it.
    _ticket: File,
    server: File,
    protocol: Protocol,
    request: Option<Vec<u8>>,
    creation_time: u64,
    started: Instant,
    home: PathBuf,
    profile: PathBuf,
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    let real = fs::canonicalize(path)
        .map_err(|e| format!("无法确认连接桥路径 {}: {e}", display_path(path)))?;
    if real.to_str().is_none() {
        return Err("连接桥路径包含无效 Unicode 字符".into());
    }
    Ok(real)
}

impl Bridge {
    pub fn new(paths: &Paths, host: &ProcInfo, mode: &str) -> Result<Self, String> {
        let home = canonical(&paths.dsh_home)?;
        let profile = canonical(&paths.profile)?;
        let protocol = Protocol::new(
            pipe::request_id()?,
            host.pid,
            display_path(&home),
            display_path(&profile),
        );
        let request = protocol.request(mode)?;
        let server = pipe::create(host.pid)
            .map_err(|e| format!("无法独占创建 dvm-bridge 管道，请检查是否已在等待切换: {e}"))?;
        let ticket = pipe::ticket(&home, host.pid, &protocol.id).map_err(|e| {
            format!(
                "无法独占创建连接桥票据 .dvm-bridge-{}.ticket，请检查 DSH_HOME 权限和已有文件: {e}",
                host.pid
            )
        })?;
        Ok(Self {
            _ticket: ticket,
            server,
            protocol,
            request: Some(request),
            creation_time: host.creation_time,
            started: Instant::now(),
            home: paths.dsh_home.clone(),
            profile: paths.profile.clone(),
        })
    }

    /// One nonblocking poll. Errors are terminal: the caller must drop this
    /// bridge so that the plugin releases any holds on the agent.
    pub fn poll(&mut self, snapshot: &DshSnapshot) -> Result<bool, String> {
        let pid = self.protocol.pid;
        if !snapshot
            .family
            .iter()
            .any(|p| p.pid == pid && p.creation_time == self.creation_time)
        {
            return Err("dvm-bridge Host 已退出、更换或不在原 Desktop 进程树内".into());
        }
        if self.protocol.handshaking() && self.started.elapsed() >= Duration::from_secs(5) {
            return Err("dvm-bridge 握手超时，请检查当前 profile 的插件是否已安装和加载、版本是否兼容以及 DSH_HOME 是否一致".into());
        }
        let disconnected = |e| format!("dvm-bridge 管道断开或读取失败，请检查插件并重试: {e}");
        if let Some(request) = &self.request {
            let Some(client) = pipe::accept(&self.server).map_err(disconnected)? else {
                return Ok(false);
            };
            if client != pid
                || process_creation_time(client)
                    .map_err(|e| format!("无法确认管道客户端身份: {e}"))?
                    != Some(self.creation_time)
            {
                return Err("管道客户端与预期的 Desktop Host 身份不符".into());
            }
            self.server
                .write_all(request)
                .map_err(|e| format!("无法发送连接桥请求: {e}"))?;
            self.request = None;
        }

        // Bound the work per poll so a busy peer cannot prevent Ctrl+C or
        // timeout checks. Never authorize termination with unread pipe data.
        let mut buf = [0; 4096];
        for _ in 0..8 {
            let available = pipe::available(&self.server).map_err(disconnected)?;
            if available == 0 {
                if !self.protocol.ready() {
                    return Ok(false);
                }
                if display_path(&canonical(&self.home)?) != self.protocol.home
                    || display_path(&canonical(&self.profile)?) != self.protocol.profile
                {
                    return Err("连接桥等待期间 DSH_HOME 或活动 profile 已改变，请重试".into());
                }
                return Ok(pipe::available(&self.server).map_err(disconnected)? == 0);
            }
            let size = buf.len().min(available);
            self.server
                .read_exact(&mut buf[..size])
                .map_err(disconnected)?;
            self.protocol.receive(&buf[..size])?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn private_ticket_refuses_existing_file_and_cleans_up_on_close() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".dvm-bridge-42.ticket");
        fs::write(&path, "existing").unwrap();
        assert!(pipe::ticket(home.path(), 42, "secret").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "existing");
        fs::remove_file(&path).unwrap();

        let ticket = pipe::ticket(home.path(), 42, "secret").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        assert!(fs::write(&path, "forged").is_err());
        drop(ticket);
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    fn local_pipe_checks_identity_rejects_replacement_and_detects_disconnect() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths {
            dsh_home: home.path().to_owned(),
            profile: home.path().join("profiles/desktop"),
            versions: home.path().join("versions"),
            lock_file: home.path().join("lock"),
            sessions: home.path().join("sessions"),
        };
        fs::create_dir_all(&paths.profile).unwrap();

        // Use the test process as the pipe client. No finder, suspension or
        // termination is involved.
        let pid = std::process::id();
        let host = ProcInfo {
            pid,
            creation_time: process_creation_time(pid).unwrap().unwrap(),
            ppid: None,
            name: "fake".into(),
            exe: None,
            cmd: vec![],
            cmdline: String::new(),
        };
        let mut tree = DshSnapshot {
            roots: vec![host.clone()],
            family: vec![host.clone()],
        };
        let open_client = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(pipe::name(pid))
                .unwrap()
        };
        {
            let mut timed_out = Bridge::new(&paths, &host, "wait").unwrap();
            timed_out.started -= Duration::from_secs(6);
            assert!(timed_out.poll(&tree).unwrap_err().contains("超时"));
        }
        {
            tree.family[0].creation_time += 1;
            let mut stale = Bridge::new(&paths, &tree.family[0], "wait").unwrap();
            let _client = open_client();
            assert!(stale.poll(&tree).unwrap_err().contains("客户端"));
            tree.family[0] = host.clone();
        }

        let mut bridge = Bridge::new(&paths, &host, "wait").unwrap();
        assert!(Bridge::new(&paths, &host, "wait").is_err());
        assert!(!bridge.poll(&tree).unwrap());
        let mut client = open_client();
        let mut line = vec![0; bridge.request.as_ref().unwrap().len()];
        assert!(!bridge.poll(&tree).unwrap());
        assert!(bridge.request.is_none());
        client.read_exact(&mut line).unwrap();
        let mut msg: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(msg["type"], "WAIT");
        assert_eq!(msg["mode"], "wait");
        let ticket = paths.dsh_home.join(format!(".dvm-bridge-{pid}.ticket"));
        assert_eq!(msg["id"], fs::read_to_string(&ticket).unwrap());

        for (kind, ready) in [
            ("HELLO", false),
            ("READY", true),
            ("REVOKE", false),
            ("READY", true),
        ] {
            msg["type"] = json!(kind);
            writeln!(client, "{msg}").unwrap();
            assert_eq!(bridge.poll(&tree).unwrap(), ready);
        }
        drop(client);
        assert!(bridge.poll(&tree).is_err());
        drop(bridge);
        assert!(!ticket.try_exists().unwrap());
    }
}
