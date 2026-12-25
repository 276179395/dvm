//! Exactly one WAIT per pipe. Each complete line belongs to that request.
//! Partial input after READY may be a revocation and blocks termination.
use serde_json::{Value, json};

pub(super) const LINE_LIMIT: usize = 16 * 1024;

#[derive(PartialEq)]
enum Phase {
    Handshake,
    Waiting,
    Ready,
}

pub(super) struct Protocol {
    pub(super) id: String,
    pub(super) pid: u32,
    pub(super) home: String,
    pub(super) profile: String,
    phase: Phase,
    pending: Vec<u8>,
}

impl Protocol {
    pub(super) fn new(id: String, pid: u32, home: String, profile: String) -> Self {
        Self {
            id,
            pid,
            home,
            profile,
            phase: Phase::Handshake,
            pending: Vec::new(),
        }
    }

    pub(super) fn request(&self, mode: &str) -> Result<Vec<u8>, String> {
        if !matches!(mode, "safe" | "wait") {
            return Err("连接桥仅接受 safe / wait 请求".into());
        }
        let mut line = json!({
            "v": 1, "type": "WAIT", "mode": mode, "id": self.id,
            "pid": self.pid, "home": self.home, "profile": self.profile
        })
        .to_string()
        .into_bytes();
        if line.len() > LINE_LIMIT {
            return Err("连接桥请求过长，请缩短 DSH_HOME 和版本库路径".into());
        }
        line.push(b'\n');
        Ok(line)
    }

    pub(super) fn handshaking(&self) -> bool {
        self.phase == Phase::Handshake
    }

    pub(super) fn ready(&self) -> bool {
        self.phase == Phase::Ready && self.pending.is_empty()
    }

    pub(super) fn receive(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.split_inclusive(|&b| b == b'\n') {
            let complete = chunk.strip_suffix(b"\n");
            let bytes = complete.unwrap_or(chunk);
            if self.pending.len() + bytes.len() > LINE_LIMIT {
                return Err("dvm-bridge 消息过长，已取消等待".into());
            }
            self.pending.extend_from_slice(bytes);
            if complete.is_some() {
                let msg: Value = serde_json::from_slice(&self.pending)
                    .map_err(|e| format!("无法解析 dvm-bridge 消息: {e}"))?;
                self.pending.clear();
                self.apply(msg)?;
            }
        }
        Ok(())
    }

    fn apply(&mut self, msg: Value) -> Result<(), String> {
        if msg["v"] != 1 || msg["id"] != self.id {
            return Err("dvm-bridge 协议版本或请求 ID 不匹配，请核对插件版本并重试".into());
        }
        self.phase = match msg["type"].as_str() {
            Some("HELLO") if self.handshaking() => {
                // Do not open paths supplied by the peer. Both sides resolve
                // their own home and profile to canonical names before comparing.
                let matches_path = |field: &str, expected: &str| {
                    msg[field]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
                };
                if msg["pid"] != self.pid
                    || !matches_path("home", &self.home)
                    || !matches_path("profile", &self.profile)
                {
                    return Err("dvm-bridge 对应的 Host、DSH_HOME 或活动 profile 不匹配".into());
                }
                Phase::Waiting
            }
            Some("READY") if self.phase == Phase::Waiting => Phase::Ready,
            Some("REVOKE") if self.phase == Phase::Ready => Phase::Waiting,
            Some("ERROR") => {
                let reason = msg["message"].as_str().unwrap_or("插件未提供原因");
                let detail: String = reason
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(512)
                    .collect();
                return Err(format!("dvm-bridge 无法确认安全状态: {detail}"));
            }
            _ => return Err("dvm-bridge 消息类型或顺序异常，已取消等待".into()),
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protocol() -> Protocol {
        Protocol::new("a".into(), 10, r"C:\DSH".into(), r"D:\工作".into())
    }

    fn hello() -> String {
        let mut msg: Value = serde_json::from_slice(&protocol().request("safe").unwrap()).unwrap();
        msg["type"] = json!("HELLO");
        msg["home"] = json!(r"c:\dsh");
        format!("{msg}\n")
    }

    const READY: &[u8] = b"{\"type\":\"READY\",\"v\":1,\"id\":\"a\"}\n";
    const REVOKE: &[u8] = b"{\"type\":\"REVOKE\",\"v\":1,\"id\":\"a\"}\n";

    #[test]
    fn fragmented_handshake_and_partial_revocation_block_ready() {
        let mut p = protocol();
        for b in hello().bytes() {
            p.receive(&[b]).unwrap();
            assert!(!p.ready());
        }
        assert!(!p.handshaking());
        p.receive(READY).unwrap();
        assert!(p.ready());
        p.receive(&REVOKE[..1]).unwrap();
        assert!(!p.ready());
        p.receive(&REVOKE[1..]).unwrap();
        assert!(!p.ready());
        p.receive(&[READY, REVOKE].concat()).unwrap();
        assert!(!p.ready());
        p.receive(READY).unwrap();
        assert!(p.ready());
        assert!(p.receive(READY).is_err());
    }

    #[test]
    fn rejects_wrong_instance_stale_request_and_wrong_order() {
        for field in ["home", "pid", "profile", "v", "id"] {
            let mut msg: Value = serde_json::from_str(&hello()).unwrap();
            msg[field] = json!("unexpected");
            assert!(protocol().receive(format!("{msg}\n").as_bytes()).is_err());
        }
        assert!(protocol().receive(READY).is_err());
        let mut p = protocol();
        p.receive(hello().as_bytes()).unwrap();
        let stale = b"{\"type\":\"READY\",\"v\":1,\"id\":\"b\"}\n";
        assert!(p.receive(stale).is_err());
    }

    #[test]
    fn refuses_malformed_or_oversized_input_and_propagates_errors() {
        assert!(protocol().receive(b"{}\n").is_err());
        assert!(protocol().receive(b"\xff\n").is_err());
        assert!(protocol().receive(&[b'x'; LINE_LIMIT + 1]).is_err());
        let error = b"{\"type\":\"ERROR\",\"v\":1,\"id\":\"a\",\"message\":\"flush failed\"}\n";
        assert!(
            protocol()
                .receive(error)
                .unwrap_err()
                .contains("flush failed")
        );
    }
}
