//! Read DSH Desktop's session log to tell whether an agent is between steps,
//! waiting on a job, or still inside a turn.
//!
//! The log is an append-only set of zstd frames. Each frame contains whole
//! JSONL events. Only complete frames are interpreted; an incomplete trailing
//! frame is reported as uncertain so callers can avoid acting on half a state.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::util::now_ms;

#[derive(Debug, Clone)]
pub struct TurnMark {
    pub turn: Value,
    pub started_at: i64,
}

#[derive(Debug, Clone)]
pub struct StepMark {
    pub turn: Value,
    pub step: Value,
    pub started_at: i64,
}

#[derive(Debug, Clone)]
pub struct JobMark {
    pub registered_at: i64,
}

#[derive(Debug, Clone)]
pub struct CallMark {
    pub turn: Value,
    pub step: Value,
    pub started_at: i64,
}

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SessionState {
    pub session_id: Option<String>,
    pub turn: Option<TurnMark>,
    pub step: Option<StepMark>,
    pub jobs: BTreeMap<String, JobMark>,
    /// Foreground tool calls whose `tool/result` has not been recorded yet.
    pub calls: BTreeMap<String, CallMark>,
    // Nested operations have their own IDs, independent of a tool call or turn.
    operations: BTreeMap<(&'static str, String), i64>,
    /// Inbox queues by target ("next-turn", "next-step", ...).
    pub queues: BTreeMap<String, VecDeque<QueueItem>>,
    pub last_seq: Option<u64>,
    pub last_type: Option<String>,
    /// Set when an event could not be parsed. It sticks until the file is
    /// truncated or replaced.
    pub problem: Option<String>,
    // A new marker displaced unfinished work. Ignore only pre-launch markers.
    displaced_at: Option<i64>,
}

impl SessionState {
    fn note_displaced(&mut self, at: i64) {
        self.displaced_at = Some(self.displaced_at.map_or(at, |last| last.max(at)));
    }

    fn apply(&mut self, event: &Value) {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            self.problem
                .get_or_insert_with(|| "会话事件缺少字符串 type".into());
            return;
        };
        if kind == "session" {
            if let Some(id) = event.get("id").and_then(Value::as_str) {
                self.session_id = Some(id.to_string());
            }
            return;
        }
        self.last_type = Some(kind.to_string());
        let Some(at) = event.get("time").and_then(Value::as_i64) else {
            self.problem
                .get_or_insert_with(|| format!("会话事件 '{kind}' 缺少整数 time"));
            return;
        };
        let data = event.get("data").unwrap_or(&Value::Null);
        let seq = event.get("seq").and_then(Value::as_u64);
        if seq.is_some() {
            self.last_seq = seq;
        }
        match kind {
            "turn/start" => {
                let Some(turn) = data.get("turn").cloned() else {
                    self.problem
                        .get_or_insert_with(|| "turn/start 缺少 turn 字段".into());
                    return;
                };
                if let Some(open) = &self.turn {
                    self.note_displaced(open.started_at);
                }
                self.turn = Some(TurnMark {
                    turn,
                    started_at: at,
                });
            }
            "turn/end" => {
                let Some(ended) = data.get("turn") else {
                    self.problem
                        .get_or_insert_with(|| "turn/end 缺少 turn 字段".into());
                    return;
                };
                if self.turn.as_ref().is_some_and(|open| &open.turn == ended) {
                    self.turn = None;
                    if let Some(step) = &self.step {
                        self.note_displaced(step.started_at);
                    }
                }
            }
            "step/start" => {
                let (Some(turn), Some(step)) =
                    (data.get("turn").cloned(), data.get("step").cloned())
                else {
                    self.problem
                        .get_or_insert_with(|| "step/start 缺少 turn 或 step 字段".into());
                    return;
                };
                if let Some(open) = &self.step {
                    self.note_displaced(open.started_at);
                }
                self.step = Some(StepMark {
                    turn,
                    step,
                    started_at: at,
                });
            }
            "step/end" => {
                let (Some(turn), Some(step)) = (data.get("turn"), data.get("step")) else {
                    self.problem
                        .get_or_insert_with(|| "step/end 缺少 turn 或 step 字段".into());
                    return;
                };
                let ends = self
                    .step
                    .as_ref()
                    .is_some_and(|open| &open.turn == turn && &open.step == step);
                if ends {
                    self.step = None;
                }
            }
            "job/registered" => {
                let Some(id) = data.get("jobId").and_then(Value::as_str) else {
                    self.problem
                        .get_or_insert_with(|| "job/registered 缺少 jobId 字段".into());
                    return;
                };
                if let Some(previous) = self
                    .jobs
                    .insert(id.to_string(), JobMark { registered_at: at })
                {
                    self.note_displaced(previous.registered_at);
                }
            }
            "job/settled" => {
                let Some(id) = data.get("jobId").and_then(Value::as_str) else {
                    self.problem
                        .get_or_insert_with(|| "job/settled 缺少 jobId 字段".into());
                    return;
                };
                self.jobs.remove(id);
            }
            "tool/call" => {
                let id = match data.get("callId").and_then(Value::as_str) {
                    Some(id) => id.to_string(),
                    None => match seq.or(self.last_seq) {
                        Some(seq) => format!("#seq-{seq}"),
                        None => {
                            self.problem.get_or_insert_with(|| {
                                "tool/call 缺少 callId，且事件没有可用 seq".into()
                            });
                            return;
                        }
                    },
                };
                if let Some(previous) = self.calls.get(&id) {
                    self.note_displaced(previous.started_at);
                }
                self.calls.insert(
                    id,
                    CallMark {
                        turn: data.get("turn").cloned().unwrap_or(Value::Null),
                        step: data.get("step").cloned().unwrap_or(Value::Null),
                        started_at: at,
                    },
                );
            }
            "tool/result" => {
                let Some(id) = data
                    .get("message")
                    .and_then(|m| m.get("toolCallId"))
                    .and_then(Value::as_str)
                    .or_else(|| data.get("toolCallId").and_then(Value::as_str))
                else {
                    self.problem
                        .get_or_insert_with(|| "tool/result 缺少 toolCallId 字段".into());
                    return;
                };
                self.calls.remove(id);
            }
            "agent/inbox/spliced" => {
                let Some(target) = data.get("target").and_then(Value::as_str) else {
                    self.problem
                        .get_or_insert_with(|| "agent/inbox/spliced 缺少 target 字段".into());
                    return;
                };
                let start = match data.get("start") {
                    None => 0usize,
                    Some(v) => match v.as_u64() {
                        Some(n) => n as usize,
                        None => {
                            self.problem.get_or_insert_with(|| {
                                "agent/inbox/spliced 的 start 不是非负整数".into()
                            });
                            return;
                        }
                    },
                };
                let removed = match data.get("removedCount") {
                    None => 0usize,
                    Some(v) => match v.as_u64() {
                        Some(n) => n as usize,
                        None => {
                            self.problem.get_or_insert_with(|| {
                                "agent/inbox/spliced 的 removedCount 不是非负整数".into()
                            });
                            return;
                        }
                    },
                };
                let inserted = match data.get("inserted") {
                    None => 0usize,
                    Some(v) => match v.as_array() {
                        Some(items) => items.len(),
                        None => {
                            self.problem.get_or_insert_with(|| {
                                "agent/inbox/spliced 的 inserted 不是数组".into()
                            });
                            return;
                        }
                    },
                };
                let queue = self.queues.entry(target.to_string()).or_default();
                let start = start.min(queue.len());
                let end = start.saturating_add(removed).min(queue.len());
                queue.drain(start..end);
                for i in 0..inserted {
                    queue.insert(start + i, QueueItem { at });
                }
            }
            "approval/asked"
            | "approval/decided"
            | "compaction/start"
            | "compaction/end"
            | "tool/ptc-dispatch-start"
            | "tool/ptc-dispatch"
            | "command/run"
            | "command/done" => {
                let (start, field) = match kind {
                    "approval/asked" | "approval/decided" => ("approval/asked", "id"),
                    "compaction/start" | "compaction/end" => ("compaction/start", "compactionId"),
                    "command/run" | "command/done" => ("command/run", "commandId"),
                    _ => ("tool/ptc-dispatch-start", "subCallId"),
                };
                let Some(id) = data[field].as_str().filter(|id| !id.is_empty()) else {
                    self.problem
                        .get_or_insert_with(|| format!("{kind} 缺少 {field}"));
                    return;
                };
                let key = (start, id.to_owned());
                if kind == start {
                    if let Some(previous) = self.operations.insert(key, at) {
                        self.note_displaced(previous);
                    }
                } else {
                    self.operations.remove(&key);
                }
            }
            // Desktop 0.3.0-rc.5 v4 transcript and metadata records. These
            // never settle a call, inbox, job, approval, turn or step. Do not
            // wildcard namespaces or trust an unfamiliar "ignorable" event.
            "request/header"
            | "request/context"
            | "system/message"
            | "developer/message"
            | "user/message"
            | "assistant/message"
            | "assistant/attempt"
            | "session/end-seed"
            | "agent-preset/selected"
            | "model/selection"
            | "approval/policy"
            | "permission/preset"
            | "sandbox/mode"
            | "plan/mode"
            | "team/mode"
            | "subagent/catalog"
            | "subagent/descriptor"
            | "session/title"
            | "session/title-llm-request"
            | "session-log-deepseek/delivery-accepted"
            | "workspace-root/change"
            | "workspace/changes"
            | "compaction/prune"
            | "compaction/summary"
            | "llm/retry"
            | "llm/retry-started"
            | "feedback/record"
            | "image/offload"
            | "todo/write"
            | "action-cards/decision"
            | "deliverables/presented"
            | "web/deepseek-search-llm-request"
                if data.is_object() && seq.is_some() => {}
            other => {
                self.problem
                    .get_or_insert_with(|| format!("无法识别的会话事件类型 '{other}'"));
            }
        }
    }

    fn live_work(&self, path: &Path, cutoff_ms: i64, pending_bytes: usize) -> SessionWork {
        let mut problem = self.problem.clone();
        if self.displaced_at.is_some_and(|at| at >= cutoff_ms) {
            problem.get_or_insert_with(|| {
                "未闭合的回合、步骤、工具调用、后台作业或协作操作被新事件覆盖".into()
            });
        }
        if self.calls.values().any(|call| {
            call.started_at >= cutoff_ms
                && !self
                    .step
                    .as_ref()
                    .is_some_and(|step| step.turn == call.turn && step.step == call.step)
        }) {
            problem.get_or_insert_with(|| "工具调用缺少结果，无法确认对应步骤状态".into());
        }
        let open_turn = self
            .turn
            .as_ref()
            .filter(|t| t.started_at >= cutoff_ms)
            .map(|t| t.turn.clone());
        let open_step = self
            .step
            .as_ref()
            .filter(|s| s.started_at >= cutoff_ms)
            .map(|s| (s.turn.clone(), s.step.clone()));
        let jobs = self
            .jobs
            .values()
            .filter(|j| j.registered_at >= cutoff_ms)
            .count();
        let in_flight = self
            .calls
            .values()
            .filter(|c| c.started_at >= cutoff_ms)
            .count();
        let pending = self
            .queues
            .values()
            .flat_map(|q| q.iter())
            .filter(|item| item.at >= cutoff_ms)
            .count();
        let operations = self
            .operations
            .values()
            .filter(|&&at| at >= cutoff_ms)
            .count();
        let historical = !self.operations.is_empty()
            || self.turn.is_some()
            || self.step.is_some()
            || !self.jobs.is_empty()
            || !self.calls.is_empty()
            || self.queues.values().any(|q| !q.is_empty());
        let historical_without_current_process = historical
            && open_turn.is_none()
            && open_step.is_none()
            && jobs == 0
            && in_flight == 0
            && pending == 0
            && operations == 0;
        SessionWork {
            path: path.to_path_buf(),
            session_id: self.session_id.clone(),
            open_turn,
            open_step,
            jobs,
            in_flight,
            operations,
            pending,
            uncertain: problem.is_some() || pending_bytes > 0,
            problem,
            last_type: self.last_type.clone(),
            historical_without_current_process,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionWork {
    pub path: PathBuf,
    pub session_id: Option<String>,
    pub open_turn: Option<Value>,
    pub open_step: Option<(Value, Value)>,
    pub jobs: usize,
    pub in_flight: usize,
    pub pending: usize,
    pub operations: usize,
    pub uncertain: bool,
    pub problem: Option<String>,
    pub last_type: Option<String>,
    /// State exists in the log but predates the running DSH process. DSH's
    /// auto-resume plugin may later pick it up; then new events make it live.
    pub historical_without_current_process: bool,
}

impl SessionWork {
    pub fn has_live_work(&self) -> bool {
        self.open_turn.is_some()
            || self.open_step.is_some()
            || self.jobs > 0
            || self.in_flight > 0
            || self.pending > 0
            || self.operations > 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanSnapshot {
    pub work: Vec<SessionWork>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorkTotals {
    pub open_turns: usize,
    pub open_steps: usize,
    pub jobs: usize,
    pub in_flight_calls: usize,
    pub pending: usize,
    pub operations: usize,
    pub uncertain_sessions: usize,
    pub scan_warnings: usize,
}

impl ScanSnapshot {
    pub fn totals(&self) -> WorkTotals {
        let mut t = WorkTotals::default();
        for w in &self.work {
            if w.open_turn.is_some() {
                t.open_turns += 1;
            }
            if w.open_step.is_some() {
                t.open_steps += 1;
            }
            t.jobs += w.jobs;
            t.in_flight_calls += w.in_flight;
            t.pending += w.pending;
            t.operations += w.operations;
            if w.uncertain {
                t.uncertain_sessions += 1;
            }
        }
        t.scan_warnings = self.warnings.len();
        t
    }

    pub fn has_live_work(&self) -> bool {
        self.work.iter().any(SessionWork::has_live_work)
    }

    pub fn active_sessions(&self) -> Vec<&SessionWork> {
        self.work
            .iter()
            .filter(|w| w.has_live_work() || w.uncertain)
            .collect()
    }

    pub fn is_safe_point(&self) -> bool {
        let t = self.totals();
        // An open step may be streaming model output, which has no external
        // side effects. A foreground tool call without its result, or a running
        // background job, is what makes stopping unsafe. Queued messages also
        // count: killing at this point would discard them.
        t.in_flight_calls == 0
            && t.jobs == 0
            && t.pending == 0
            && t.operations == 0
            && t.uncertain_sessions == 0
            && t.scan_warnings == 0
    }

    pub fn is_complete(&self) -> bool {
        let t = self.totals();
        t.open_turns == 0
            && t.open_steps == 0
            && t.jobs == 0
            && t.in_flight_calls == 0
            && t.pending == 0
            && t.operations == 0
            && t.uncertain_sessions == 0
            && t.scan_warnings == 0
    }
}

struct Cache {
    offset: u64,
    pending: Vec<u8>,
    line_buf: Vec<u8>,
    state: SessionState,
    compressed: bool,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    file_id: Option<(u32, u64)>,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Cache {
    fn new(compressed: bool) -> Self {
        Self {
            offset: 0,
            pending: Vec::new(),
            line_buf: Vec::new(),
            state: SessionState::default(),
            compressed,
            created: None,
            modified: None,
            file_id: None,
            head: Vec::new(),
            tail: Vec::new(),
        }
    }

    fn read_new(&mut self, path: &Path, len: u64) -> io::Result<()> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf =
            Vec::with_capacity(len.saturating_sub(self.offset).min(16 * 1024 * 1024) as usize);
        file.read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Ok(());
        }
        self.offset += buf.len() as u64;
        if self.head.len() < FINGERPRINT_BYTES {
            let take = (FINGERPRINT_BYTES - self.head.len()).min(buf.len());
            self.head.extend_from_slice(&buf[..take]);
        }
        if buf.len() >= FINGERPRINT_BYTES {
            self.tail.clear();
            self.tail
                .extend_from_slice(&buf[buf.len() - FINGERPRINT_BYTES..]);
        } else {
            self.tail.extend_from_slice(&buf);
            if self.tail.len() > FINGERPRINT_BYTES {
                let drop = self.tail.len() - FINGERPRINT_BYTES;
                self.tail.drain(..drop);
            }
        }
        if self.compressed {
            if self.pending.is_empty() {
                self.pending = buf;
            } else {
                self.pending.extend_from_slice(&buf);
            }
            self.drain_frames();
        } else {
            self.read_lines(&buf);
        }
        Ok(())
    }

    fn consumed_prefix_and_tail_match(&self, path: &Path) -> io::Result<bool> {
        if self.offset == 0 {
            return Ok(true);
        }
        let mut file = File::open(path)?;
        if !self.head.is_empty() {
            let mut got = vec![0u8; self.head.len()];
            match file.read_exact(&mut got) {
                Ok(()) if got == self.head => {}
                Ok(()) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        if !self.tail.is_empty() {
            file.seek(SeekFrom::Start(
                self.offset.saturating_sub(self.tail.len() as u64),
            ))?;
            let mut got = vec![0u8; self.tail.len()];
            match file.read_exact(&mut got) {
                Ok(()) if got == self.tail => {}
                Ok(()) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn drain_frames(&mut self) {
        let mut consumed = 0usize;
        let mut failure = None;
        loop {
            let rest = &self.pending[consumed..];
            if rest.is_empty() {
                break;
            }
            let size = match zstd_safe::find_frame_compressed_size(rest) {
                Ok(size) if size > 0 && size <= rest.len() => size,
                // Not enough bytes for a whole frame. If it is actually corrupt,
                // it stays as an uncertain tail and is reported by status.
                _ => break,
            };
            match decompress(&rest[..size]) {
                Ok(out) => {
                    consumed += size;
                    self.read_lines(&out);
                }
                Err(e) => {
                    failure = Some(format!(
                        "zstd frame at byte {} could not be decoded: {e}",
                        self.offset - self.pending.len() as u64 + consumed as u64
                    ));
                    break;
                }
            }
        }
        if consumed > 0 {
            // Don't retain the entire file allocation for every cached session.
            self.pending = self.pending[consumed..].to_vec();
        }
        if let Some(failure) = failure
            && self.state.problem.is_none()
        {
            self.state.problem = Some(failure);
        }
    }

    fn read_lines(&mut self, bytes: &[u8]) {
        // Borrow complete lines in place. Only a line spanning reads or
        // frames needs copying. Draining the front per line was quadratic.
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let Some(line) = part.strip_suffix(b"\n") else {
                self.line_buf.extend_from_slice(part);
                break;
            };
            let mut prefix = std::mem::take(&mut self.line_buf);
            let trimmed = if prefix.is_empty() {
                trim_ascii(line)
            } else {
                prefix.extend_from_slice(line);
                trim_ascii(&prefix)
            };
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Value>(trimmed) {
                Ok(event) => self.state.apply(&event),
                Err(e) => {
                    if self.state.problem.is_none() {
                        self.state.problem = Some(format!("invalid JSON line in session log: {e}"));
                    }
                }
            }
        }
    }
}

const FINGERPRINT_BYTES: usize = 64;

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct ByHandleFileInformation {
        attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let file = fs::File::open(path).ok()?;
    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    let index = ((info.file_index_high as u64) << 32) | info.file_index_low as u64;
    Some((info.volume_serial_number, index))
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev() as u32, metadata.ino()))
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let Some((first, rest)) = b.split_first() {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = b.split_last() {
        if last.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}

fn decompress(frame: &[u8]) -> io::Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(frame)?;
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

/// Incremental view of all v4 session logs under `$DSH_HOME/sessions`.
#[derive(Default)]
pub struct LogMonitor {
    caches: HashMap<PathBuf, Cache>,
}

impl LogMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check the consumed edges even when timestamps coincide. Decode appends
    /// incrementally during ordinary polling.
    pub fn scan(&mut self, sessions_root: &Path, cutoff_ms: i64) -> ScanSnapshot {
        self.scan_logs(sessions_root, cutoff_ms, false)
    }

    /// Once the tree is frozen, replay even the middle of unchanged-looking
    /// files. Keep prior state for detecting missing or emptied active logs.
    pub fn rescan_frozen(&mut self, sessions_root: &Path, cutoff_ms: i64) -> ScanSnapshot {
        self.scan_logs(sessions_root, cutoff_ms, true)
    }

    fn scan_logs(&mut self, sessions_root: &Path, cutoff_ms: i64, replay: bool) -> ScanSnapshot {
        let mut files = Vec::new();
        let mut warnings = Vec::new();
        collect_logs(sessions_root, &mut files, &mut warnings);
        let seen: HashSet<&PathBuf> = files.iter().collect();
        self.caches.retain(|p, cache| {
            if seen.contains(p) {
                return true;
            }
            let prior =
                cache
                    .state
                    .live_work(p, cutoff_ms, cache.pending.len() + cache.line_buf.len());
            if prior.has_live_work() || prior.uncertain {
                warnings.push(format!(
                    "活动或未判明的会话日志消失，等待恢复: {}",
                    p.display()
                ));
                return true;
            }
            false
        });

        let mut work = Vec::with_capacity(files.len());
        for path in &files {
            let compressed = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".zstd"));
            let cache = self
                .caches
                .entry(path.clone())
                .or_insert_with(|| Cache::new(compressed));
            let metadata = match fs::metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    warnings.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            let len = metadata.len();
            let created = metadata.created().ok();
            let modified = metadata.modified().ok();
            let file_id = file_identity(path);
            let mut reset = replay
                || cache.file_id != file_id
                || cache.created != created
                || len < cache.offset
                || (len == cache.offset && cache.modified != modified);
            if reset && len == 0 {
                let prior = cache.state.live_work(
                    path,
                    cutoff_ms,
                    cache.pending.len() + cache.line_buf.len(),
                );
                if prior.has_live_work() || prior.uncertain {
                    warnings.push(format!(
                        "活动或未判明的日志已清空，等待恢复: {}",
                        path.display()
                    ));
                    continue;
                }
            }
            if !reset
                && cache.offset > 0
                && (match cache.consumed_prefix_and_tail_match(path) {
                    Ok(matches) => !matches,
                    Err(e) => {
                        warnings.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                })
            {
                reset = true;
            }
            if reset {
                let mut fresh = Cache::new(compressed);
                if let Err(e) = fresh.read_new(path, len) {
                    warnings.push(format!("{}: {e}", path.display()));
                    continue;
                }
                if fresh.offset != len {
                    warnings.push(format!("读取期间日志长度发生变化: {}", path.display()));
                    continue;
                }
                // A truncated log may still contain its header or empty
                // frames. Do not discard outstanding work on that basis.
                if fresh.state.last_type.is_none() {
                    let prior = cache.state.live_work(
                        path,
                        cutoff_ms,
                        cache.pending.len() + cache.line_buf.len(),
                    );
                    if prior.has_live_work() || prior.uncertain {
                        warnings.push(format!(
                            "活动或未判明的日志缺少事件，等待恢复: {}",
                            path.display()
                        ));
                        continue;
                    }
                }
                *cache = fresh;
            } else if len != cache.offset
                && let Err(e) = cache.read_new(path, len)
            {
                warnings.push(format!("{}: {e}", path.display()));
                continue;
            }
            cache.created = created;
            cache.modified = modified;
            cache.file_id = file_id;
            // Either an incomplete frame or a complete frame ending in a partial
            // JSON line means the parsed state is not yet trustworthy.
            let pending_bytes = cache.pending.len().saturating_add(cache.line_buf.len());
            work.push(cache.state.live_work(path, cutoff_ms, pending_bytes));
        }
        work.sort_by(|a, b| a.path.cmp(&b.path));
        ScanSnapshot { work, warnings }
    }
}

fn collect_logs(dir: &Path, files: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            // A missing sessions tree while Desktop is running means we cannot
            // observe agent state. Fail closed: let the user pick kill/abort.
            warnings.push(format!(
                "cannot read session logs at {}: {e}",
                dir.display()
            ));
            return;
        }
    };
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                warnings.push(format!("cannot read an entry under {}: {e}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                warnings.push(format!("cannot inspect {}: {e}", path.display()));
                continue;
            }
        };
        if ft.is_dir() {
            collect_logs(&path, files, warnings);
        } else if ft.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "session.v4.jsonl.zstd" || name == "session.v4.jsonl" {
                files.push(path);
            } else if name.contains("jsonl") && (name.contains("session") || name.starts_with('.'))
            {
                // A future session log format must not look like an idle machine.
                warnings.push(format!(
                    "unrecognized session log file {}; this DSH version may use a newer format",
                    path.display()
                ));
            }
        }
    }
}

#[allow(dead_code)]
pub fn file_age_ms(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    Some(age.as_millis() as i64)
}

pub fn _now_ms_for_tests() -> i64 {
    now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(kind: &str, at: i64, data: Value) -> Value {
        json!({"seq": 1, "time": at, "type": kind, "data": data})
    }

    #[test]
    fn turn_step_jobs_and_queues() {
        let now = 1_000_000;
        let mut s = SessionState::default();
        s.apply(&ev("turn/start", now, json!({"turn": 1})));
        assert!(s.live_work(Path::new("x"), 900_000, 0).has_live_work());
        s.apply(&ev("step/start", now + 1, json!({"turn": 1, "step": 1})));
        s.apply(&ev("job/registered", now + 2, json!({"jobId": "j1"})));
        s.apply(&ev(
            "agent/inbox/spliced",
            now + 3,
            json!({"target": "next-turn", "start": 0, "inserted": [{}, {}]}),
        ));
        let w = s.live_work(Path::new("x"), 900_000, 0);
        assert_eq!(
            (
                w.open_turn.is_some(),
                w.open_step.is_some(),
                w.jobs,
                w.pending
            ),
            (true, true, 1, 2)
        );
        s.apply(&ev(
            "agent/inbox/spliced",
            now + 4,
            json!({"target": "next-turn", "start": 0, "removedCount": 1, "inserted": [{}]}),
        ));
        assert_eq!(s.live_work(Path::new("x"), 900_000, 0).pending, 2);
        s.apply(&ev("job/settled", now + 5, json!({"jobId": "j1"})));
        s.apply(&ev("step/end", now + 6, json!({"turn": 1, "step": 1})));
        let w = s.live_work(Path::new("x"), 900_000, 0);
        assert_eq!(
            (w.open_turn.is_some(), w.open_step.is_some(), w.jobs),
            (true, false, 0)
        );
        s.apply(&ev(
            "agent/inbox/spliced",
            now + 7,
            json!({"target": "next-turn", "start": 0, "removedCount": 2}),
        ));
        s.apply(&ev("turn/end", now + 8, json!({"turn": 1})));
        let w = s.live_work(Path::new("x"), 900_000, 0);
        assert!(!w.has_live_work());
        assert!(!w.uncertain);
    }

    #[test]
    fn old_markers_are_not_current_work() {
        let mut s = SessionState::default();
        s.apply(&ev("turn/start", 100, json!({"turn": 1})));
        s.apply(&ev("step/start", 101, json!({"turn": 1, "step": 1})));
        s.apply(&ev("job/registered", 102, json!({"jobId": "j"})));
        s.apply(&ev(
            "agent/inbox/spliced",
            103,
            json!({"target": "next-turn", "start": 0, "inserted": [{}]}),
        ));
        let w = s.live_work(Path::new("x"), 1_000_000, 0);
        assert!(!w.has_live_work());
        assert!(w.historical_without_current_process);
        assert!(!w.uncertain);
    }

    #[test]
    fn uncertain_tail_blocks_safe_and_complete() {
        let mut snap = ScanSnapshot::default();
        snap.work.push(SessionWork {
            path: "x".into(),
            session_id: None,
            open_turn: None,
            open_step: None,
            jobs: 0,
            in_flight: 0,
            pending: 0,
            operations: 0,
            uncertain: true,
            problem: None,
            last_type: None,
            historical_without_current_process: false,
        });
        assert!(!snap.is_safe_point());
        assert!(!snap.is_complete());
        assert!(snap.active_sessions()[0].uncertain);
    }

    #[test]
    fn safe_point_waits_for_tool_result_but_not_for_model_streaming() {
        let now = now_ms();
        let mut s = SessionState::default();
        s.apply(&ev("turn/start", now, json!({"turn": 1})));
        s.apply(&ev("step/start", now + 1, json!({"turn": 1, "step": 1})));
        fn snap(s: &SessionState, now: i64) -> ScanSnapshot {
            ScanSnapshot {
                work: vec![s.live_work(Path::new("x"), now - 1000, 0)],
                warnings: vec![],
            }
        }
        // Streaming model output is not an external side effect.
        assert!(snap(&s, now).is_safe_point());
        assert!(!snap(&s, now).is_complete());
        s.apply(&ev(
            "tool/call",
            now + 2,
            json!({"turn": 1, "step": 1, "callId": "c1", "name": "pwsh"}),
        ));
        assert!(!snap(&s, now).is_safe_point());
        s.apply(&ev("job/registered", now + 3, json!({"jobId": "j1"})));
        s.apply(&ev(
            "tool/result",
            now + 4,
            json!({"message": {"toolCallId": "c1"}}),
        ));
        assert!(
            !snap(&s, now).is_safe_point(),
            "background job is still running"
        );
        s.apply(&ev("job/settled", now + 5, json!({"jobId": "j1"})));
        assert!(snap(&s, now).is_safe_point());
        assert!(!snap(&s, now).is_complete());
        s.apply(&ev("step/end", now + 6, json!({"turn": 1, "step": 1})));
        s.apply(&ev("turn/end", now + 7, json!({"turn": 1})));
        assert!(snap(&s, now).is_complete());
        assert!(snap(&s, now).is_safe_point());
    }

    #[test]
    fn replay_only_buffers_incomplete_lines_across_appends_and_frames() {
        use std::io::Write;
        for compressed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(if compressed {
                "session.v4.jsonl.zstd"
            } else {
                "session.v4.jsonl"
            });
            let mut file = File::create(&path).unwrap();
            let mut append = |bytes: &[u8]| {
                if compressed {
                    file.write_all(&zstd::bulk::compress(bytes, 1).unwrap())
                        .unwrap();
                } else {
                    file.write_all(bytes).unwrap();
                }
            };
            let start = ev("job/registered", 100, json!({"jobId":"任务"}));
            let end = ev("job/settled", 101, json!({"jobId":"任务"}));
            let history = format!("{start}\r\n{end}\n").repeat(4096);
            let line = start.to_string();
            let split = line.find('任').unwrap() + 1;
            let (head, tail) = line.as_bytes().split_at(split);
            append(&[history.as_bytes(), head].concat());
            let mut m = LogMonitor::new();
            let first = m.scan(dir.path(), 0);
            assert!(!first.is_safe_point() && first.totals().jobs == 0);
            assert_eq!(m.caches[&path].line_buf, head);
            append(tail);
            assert!(!m.scan(dir.path(), 0).is_safe_point());
            append(b"\r\n\n");
            let busy = m.scan(dir.path(), 0);
            assert_eq!(busy.totals().jobs, 1);
            assert_eq!(busy.totals().uncertain_sessions, 0);
            append(format!("{end}\n").as_bytes());
            assert!(m.scan(dir.path(), 0).is_complete());
            assert!(m.rescan_frozen(dir.path(), 0).is_complete());
            assert_eq!(m.caches[&path].pending.capacity(), 0);
            assert_eq!(m.caches[&path].line_buf.capacity(), 0);
        }
    }

    #[test]
    fn incomplete_zstd_tail_is_uncertain_then_completes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let sdir = root.join("s1");
        fs::create_dir_all(&sdir).unwrap();
        let path = sdir.join("session.v4.jsonl.zstd");
        let now = now_ms();
        let mut lines = Vec::new();
        lines.push(json!({"type":"session","version":4,"id":"s1"}));
        lines.push(ev("turn/start", now, json!({"turn": 1})));
        let mut text = String::new();
        for l in &lines {
            text.push_str(&l.to_string());
            text.push('\n');
        }
        let frame = zstd::bulk::compress(text.as_bytes(), 1).unwrap();
        fs::write(&path, &frame).unwrap();
        let mut monitor = LogMonitor::new();
        let snap = monitor.scan(&root, 0);
        assert!(snap.work[0].open_turn.is_some());
        assert!(!snap.work[0].uncertain);
        // Append one byte of the next frame: incomplete, so uncertain.
        let next = zstd::bulk::compress(
            b"{\"type\":\"turn/end\",\"data\":{\"turn\":1},\"time\":1}\n",
            1,
        )
        .unwrap();
        let mut all = frame.clone();
        all.extend_from_slice(&next[..next.len() / 2]);
        // Truncation is shorter only if shorter than prior; write full first.
        fs::write(&path, &all).unwrap();
        let snap = monitor.scan(&root, 0);
        assert!(snap.work[0].uncertain);
        all.extend_from_slice(&next[next.len() / 2..]);
        fs::write(&path, &all).unwrap();
        let snap = monitor.scan(&root, 0);
        assert!(!snap.work[0].uncertain);
        assert!(snap.work[0].open_turn.is_none());
    }

    #[test]
    fn missing_log_tree_and_new_log_format_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let mut monitor = LogMonitor::new();
        let snap = monitor.scan(&root, 0);
        assert_eq!(snap.warnings.len(), 1);
        assert!(!snap.is_safe_point());
        assert!(!snap.is_complete());

        fs::create_dir_all(root.join("s1")).unwrap();
        fs::write(
            root.join("s1").join("session.v5.jsonl.zstd"),
            b"future format",
        )
        .unwrap();
        let snap = monitor.scan(&root, 0);
        assert_eq!(snap.warnings.len(), 1);
        assert!(snap.warnings[0].contains("unrecognized session log"));
        assert!(!snap.is_safe_point());
        assert!(!snap.is_complete());
    }

    #[test]
    fn complete_event_without_trailing_newline_is_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let sdir = root.join("s1");
        fs::create_dir_all(&sdir).unwrap();
        let path = sdir.join("session.v4.jsonl");
        let now = now_ms();
        let body = format!(
            "{}\n{}\n",
            json!({"type": "session", "version": 4, "id": "s1"}),
            ev("turn/start", now, json!({"turn": 1}))
        );
        // Even though the JSON itself is complete, the missing line terminator
        // means a writer may still be appending to it.
        fs::write(&path, body.trim_end_matches('\n')).unwrap();
        let mut monitor = LogMonitor::new();
        let snap = monitor.scan(&root, 0);
        assert!(snap.work[0].uncertain);
        assert!(!snap.is_safe_point());
        assert!(!snap.is_complete());

        fs::write(&path, &body).unwrap();
        let snap = monitor.scan(&root, 0);
        assert!(!snap.work[0].uncertain);
        assert!(!snap.is_complete(), "the turn is still open");
    }

    #[test]
    fn transcript_records_never_settle_nested_operations() {
        for (start, end, field) in [
            ("approval/asked", "approval/decided", "id"),
            ("compaction/start", "compaction/end", "compactionId"),
            ("command/run", "command/done", "commandId"),
            ("tool/ptc-dispatch-start", "tool/ptc-dispatch", "subCallId"),
        ] {
            let mut state = SessionState::default();
            state.apply(&ev(start, 100, json!({(field):"a"})));
            for kind in [
                "request/header",
                "user/message",
                "assistant/message",
                "session/title",
            ] {
                state.apply(&ev(kind, 101, json!({"message": "sample"})));
            }
            state.apply(&ev(end, 102, json!({(field):"b"})));
            let snapshot = |state: &SessionState| ScanSnapshot {
                work: vec![state.live_work(Path::new("x"), 100, 0)],
                warnings: vec![],
            };
            let blocked = snapshot(&state);
            assert!(blocked.has_live_work() && !blocked.is_safe_point() && !blocked.is_complete());
            assert!(
                state
                    .live_work(Path::new("x"), 103, 0)
                    .historical_without_current_process
            );
            state.apply(&ev(end, 104, json!({(field):"a"})));
            assert!(snapshot(&state).is_complete());
            state.apply(&ev(start, 105, json!({})));
            assert!(snapshot(&state).work[0].uncertain);
        }
    }

    #[test]
    fn unknown_events_and_missing_fields_are_uncertain() {
        let mut s = SessionState::default();
        s.apply(&ev("future/event", 100, json!({})));
        assert!(s.problem.is_some());
        assert!(s.live_work(Path::new("x"), 0, 0).uncertain);

        let mut missing_time = SessionState::default();
        missing_time.apply(&json!({"type":"turn/start","data":{"turn":1}}));
        assert!(missing_time.problem.is_some());
        assert!(missing_time.live_work(Path::new("x"), 0, 0).uncertain);

        let mut missing_job_id = SessionState::default();
        missing_job_id.apply(&ev("job/registered", 100, json!({})));
        assert!(missing_job_id.problem.is_some());
        assert!(missing_job_id.live_work(Path::new("x"), 0, 0).uncertain);

        let mut missing_turn_end = SessionState::default();
        missing_turn_end.apply(&ev("turn/start", 100, json!({"turn": 1})));
        missing_turn_end.apply(&ev("turn/end", 101, json!({})));
        assert!(missing_turn_end.problem.is_some());
        assert!(missing_turn_end.live_work(Path::new("x"), 0, 0).uncertain);
        assert!(
            missing_turn_end
                .live_work(Path::new("x"), 0, 0)
                .open_turn
                .is_some()
        );

        let mut missing_step_end = SessionState::default();
        missing_step_end.apply(&ev("turn/start", 100, json!({"turn": 1})));
        missing_step_end.apply(&ev("step/start", 101, json!({"turn": 1, "step": 1})));
        missing_step_end.apply(&ev("step/end", 102, json!({"turn": 1})));
        assert!(missing_step_end.problem.is_some());
        assert!(missing_step_end.live_work(Path::new("x"), 0, 0).uncertain);
        assert!(
            missing_step_end
                .live_work(Path::new("x"), 0, 0)
                .open_step
                .is_some()
        );

        let mut missing_result_id = SessionState::default();
        missing_result_id.apply(&ev("turn/start", 100, json!({"turn": 1})));
        missing_result_id.apply(&ev(
            "tool/call",
            101,
            json!({"turn": 1, "step": 1, "callId": "c1", "name": "pwsh"}),
        ));
        missing_result_id.apply(&ev("tool/result", 102, json!({})));
        assert!(missing_result_id.problem.is_some());
        assert_eq!(
            missing_result_id.live_work(Path::new("x"), 0, 0).in_flight,
            1
        );
    }

    #[test]
    fn rewritten_or_rotated_log_is_reread_from_start() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let sdir = root.join("s1");
        fs::create_dir_all(&sdir).unwrap();
        let path = sdir.join("session.v4.jsonl");
        let now = now_ms();
        let old = format!(
            "{}\n{}\n",
            json!({"type": "session", "version": 4, "id": "s1"}),
            ev("turn/start", now, json!({"turn": 1}))
        );
        fs::write(&path, &old).unwrap();
        let mut monitor = LogMonitor::new();
        let snap = monitor.scan(&root, 0);
        assert!(snap.work[0].open_turn.is_some());
        assert!(!snap.work[0].uncertain);

        // A larger rewrite with an unrelated id must reset the cache, not be
        // interpreted as bytes appended to the old turn.
        let new = format!(
            "{}\n{}\n{}\n",
            json!({"type": "session", "version": 4, "id": "s2"}),
            ev("turn/end", now + 1, json!({"turn": 1})),
            " ".repeat(128)
        );
        assert!(new.len() > old.len());
        fs::write(&path, &new).unwrap();
        let snap = monitor.scan(&root, 0);
        assert!(snap.work[0].open_turn.is_none());
        assert!(!snap.work[0].uncertain);

        // Reproduce a same-size rewrite within one filesystem timestamp tick.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let prefix = format!(
            "{}\n{}\n",
            json!({"type": "session", "version": 4, "id": "s3"}),
            ev("turn/start", now + 2, json!({"turn": 2}))
        );
        let need = new.len().saturating_sub(prefix.len());
        assert!(need >= 1, "fixture must be large enough");
        let same = format!("{prefix}{}\n", " ".repeat(need - 1));
        assert_eq!(same.len(), new.len(), "fixture must keep the file size");
        fs::write(&path, &same).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let snap = monitor.scan(&root, 0);
        assert_eq!(snap.work[0].open_turn, Some(json!(2)));
        assert!(!snap.work[0].uncertain);
    }

    #[test]
    fn frozen_replay_detects_a_middle_rewrite_and_remembers_missing_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.v4.jsonl");
        let pad = " ".repeat(FINGERPRINT_BYTES + 1);
        let job = ev("job/registered", 100, json!({"jobId":"j"})).to_string();
        fs::write(&path, format!("{pad}{}{pad}\n", " ".repeat(job.len()))).unwrap();
        let mut monitor = LogMonitor::new();
        assert!(monitor.scan(dir.path(), 0).is_complete());
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, format!("{pad}{job}{pad}\n")).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let snap = monitor.rescan_frozen(dir.path(), 0);
        assert_eq!(snap.totals().jobs, 1);
        assert!(!snap.is_safe_point());
        fs::write(&path, "").unwrap();
        assert!(!monitor.rescan_frozen(dir.path(), 0).is_safe_point());
        fs::remove_file(&path).unwrap();
        assert!(!monitor.rescan_frozen(dir.path(), 0).is_safe_point());
    }

    #[test]
    fn step_and_turn_end_do_not_supply_a_missing_result() {
        let mut s = SessionState::default();
        s.apply(&ev("turn/start", 100, json!({"turn":1})));
        s.apply(&ev("step/start", 101, json!({"turn":1,"step":1})));
        s.apply(&ev(
            "tool/call",
            102,
            json!({"callId":"c","turn":1,"step":1}),
        ));
        s.apply(&ev("step/end", 103, json!({"turn":1,"step":1})));
        s.apply(&ev("turn/end", 104, json!({"turn":1})));
        let w = s.live_work(Path::new("x"), 100, 0);
        assert!(w.uncertain);
        assert_eq!(w.in_flight, 1);
        s.apply(&ev("tool/result", 105, json!({"toolCallId":"c"})));
        let w = s.live_work(Path::new("x"), 100, 0);
        assert!(!w.has_live_work() && !w.uncertain);
    }

    #[test]
    fn duplicate_job_registration_cannot_hide_current_work() {
        let mut s = SessionState::default();
        for at in [100, 101] {
            s.apply(&ev("job/registered", at, json!({"jobId":"j"})));
        }
        s.apply(&ev("job/settled", 102, json!({"jobId":"j"})));
        let snap = ScanSnapshot {
            work: vec![s.live_work(Path::new("x"), 100, 0)],
            warnings: vec![],
        };
        assert!(!snap.is_safe_point() && !snap.is_complete());
        assert!(!s.live_work(Path::new("x"), 101, 0).uncertain);
    }

    #[test]
    fn displaced_turn_is_uncertain_only_in_its_own_process() {
        let mut s = SessionState::default();
        s.apply(&ev("turn/start", 100, json!({"turn":1})));
        s.apply(&ev("turn/start", 101, json!({"turn":2})));
        s.apply(&ev("turn/end", 102, json!({"turn":2})));
        assert!(s.live_work(Path::new("x"), 100, 0).uncertain);
        assert!(!s.live_work(Path::new("x"), 101, 0).uncertain);
        s.apply(&ev("turn/start", 103, json!({"turn":3})));
        assert!(!s.live_work(Path::new("x"), 104, 0).has_live_work());
    }

    #[test]
    fn missing_active_file_blocks_until_restored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.v4.jsonl");
        let start = ev("turn/start", 100, json!({"turn":1}));
        fs::write(&file, format!("{start}\n")).unwrap();
        let mut m = LogMonitor::new();
        assert!(m.scan(dir.path(), 0).has_live_work());
        fs::remove_file(&file).unwrap();
        for _ in 0..2 {
            let snap = m.scan(dir.path(), 0);
            assert!(!snap.is_safe_point() && !snap.is_complete());
        }
        fs::write(&file, "").unwrap();
        assert!(!m.scan(dir.path(), 0).is_safe_point());
        let end = ev("turn/end", 101, json!({"turn":1}));
        fs::write(&file, format!("{start}\n{end}\n")).unwrap();
        assert!(m.scan(dir.path(), 0).is_complete());
    }

    #[test]
    fn header_or_whitespace_cannot_erase_busy_log() {
        for compressed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(if compressed {
                "session.v4.jsonl.zstd"
            } else {
                "session.v4.jsonl"
            });
            let write = |text: &str| {
                let bytes = if compressed {
                    zstd::bulk::compress(text.as_bytes(), 1).unwrap()
                } else {
                    text.as_bytes().to_vec()
                };
                fs::write(&path, bytes).unwrap();
            };
            let header = format!("{}\n", json!({"type":"session","id":"s","version":4}));
            let busy = format!(
                "{header}{}\n",
                ev("job/registered", 100, json!({"jobId":"j"}))
            );
            let mut m = LogMonitor::new();
            write(&busy);
            assert!(!m.scan(dir.path(), 0).is_safe_point());
            for empty in [&header[..], "  \r\n"] {
                write(empty);
                for snap in [m.scan(dir.path(), 0), m.rescan_frozen(dir.path(), 0)] {
                    assert!(!snap.is_safe_point() && !snap.is_complete());
                    assert!(!snap.warnings.is_empty());
                }
            }
            write(&format!(
                "{busy}{}\n",
                ev("job/settled", 101, json!({"jobId":"j"}))
            ));
            assert!(m.rescan_frozen(dir.path(), 0).is_complete());
        }
    }

    #[test]
    fn larger_replacement_with_matching_fingerprints_is_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.v4.jsonl");
        let pad = " ".repeat(96);
        let active = ev("job/registered", 100, json!({"jobId":"j"})).to_string();
        fs::write(&file, format!("{pad}{}\n{pad}\n", " ".repeat(active.len()))).unwrap();
        let mut m = LogMonitor::new();
        assert!(m.scan(dir.path(), 0).is_complete());
        fs::rename(&file, dir.path().join("old")).unwrap();
        fs::write(&file, format!("{pad}{active}\n{pad}\n\n")).unwrap();

        assert_eq!(m.scan(dir.path(), 0).totals().jobs, 1);
    }
}
