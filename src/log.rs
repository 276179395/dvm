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

const CUTOFF_MARGIN_MS: i64 = 3_000;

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
    /// Inbox queues by target ("next-turn", "next-step", ...).
    pub queues: BTreeMap<String, VecDeque<QueueItem>>,
    pub last_seq: Option<u64>,
    pub last_type: Option<String>,
    /// Set when an event could not be parsed. It sticks until the file is
    /// truncated or replaced.
    pub problem: Option<String>,
}

impl SessionState {
    fn apply(&mut self, event: &Value) {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            self.problem
                .get_or_insert_with(|| "session event has no string type".into());
            return;
        };
        let data = event.get("data").unwrap_or(&Value::Null);
        let at = event.get("time").and_then(Value::as_i64).unwrap_or(0);
        let seq = event.get("seq").and_then(Value::as_u64);
        if kind == "session" {
            if let Some(id) = event.get("id").and_then(Value::as_str) {
                self.session_id = Some(id.to_string());
            }
            return;
        }
        self.last_type = Some(kind.to_string());
        if seq.is_some() {
            self.last_seq = seq;
        }
        match kind {
            "turn/start" => {
                let turn = data.get("turn").cloned().unwrap_or(Value::Null);
                if let Some(open) = &self.step
                    && open.turn != turn
                {
                    // A malformed log can open a new turn without closing the
                    // last step. The new turn is the current truth.
                    self.step = None;
                }
                self.calls.clear();
                self.turn = Some(TurnMark {
                    turn,
                    started_at: at,
                });
            }
            "turn/end" => {
                let ended = data.get("turn");
                let matches = match (&self.turn, ended) {
                    (Some(open), Some(ended)) => &open.turn == ended,
                    (_, None) => true,
                    _ => false,
                };
                if matches {
                    self.turn = None;
                    self.step = None;
                    self.calls.clear();
                }
            }
            "step/start" => {
                let turn = data.get("turn").cloned().unwrap_or(Value::Null);
                let step = data.get("step").cloned().unwrap_or(Value::Null);
                // A new step proves the previous one is no longer executing.
                self.calls
                    .retain(|_, call| call.turn == turn && call.step == step);
                self.step = Some(StepMark {
                    turn,
                    step,
                    started_at: at,
                });
            }
            "step/end" => {
                self.calls.retain(|_, call| {
                    !(data.get("turn").is_none_or(|t| t == &call.turn)
                        && data.get("step").is_none_or(|s| s == &call.step))
                });
                let ends = self.step.as_ref().is_some_and(|open| {
                    data.get("turn").is_none_or(|t| t == &open.turn)
                        && data.get("step").is_none_or(|s| s == &open.step)
                });
                if ends {
                    self.step = None;
                }
            }
            "job/registered" => {
                if let Some(id) = data.get("jobId").and_then(Value::as_str) {
                    self.jobs
                        .insert(id.to_string(), JobMark { registered_at: at });
                }
            }
            "job/settled" => {
                if let Some(id) = data.get("jobId").and_then(Value::as_str) {
                    self.jobs.remove(id);
                }
            }
            "tool/call" => {
                let id = data
                    .get("callId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("#seq-{}", self.last_seq.unwrap_or(0)));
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
                let id = data
                    .get("message")
                    .and_then(|m| m.get("toolCallId"))
                    .and_then(Value::as_str)
                    .or_else(|| data.get("toolCallId").and_then(Value::as_str));
                if let Some(id) = id {
                    self.calls.remove(id);
                }
            }
            "agent/inbox/spliced" => {
                let Some(target) = data.get("target").and_then(Value::as_str) else {
                    return;
                };
                let start = data.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                let removed = data
                    .get("removedCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let inserted = data
                    .get("inserted")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let queue = self.queues.entry(target.to_string()).or_default();
                let start = start.min(queue.len());
                let end = start.saturating_add(removed).min(queue.len());
                queue.drain(start..end);
                for i in 0..inserted {
                    queue.insert(start + i, QueueItem { at });
                }
            }
            _ => {}
        }
    }

    fn live_work(&self, path: &Path, cutoff_ms: i64, pending_bytes: usize) -> SessionWork {
        let pending_cutoff = cutoff_ms.saturating_sub(CUTOFF_MARGIN_MS);
        let open_turn = self
            .turn
            .as_ref()
            .filter(|t| t.started_at >= pending_cutoff)
            .map(|t| t.turn.clone());
        let open_step = self
            .step
            .as_ref()
            .filter(|s| s.started_at >= pending_cutoff)
            .map(|s| (s.turn.clone(), s.step.clone()));
        let jobs = self
            .jobs
            .values()
            .filter(|j| j.registered_at >= pending_cutoff)
            .count();
        let in_flight = self
            .calls
            .values()
            .filter(|c| c.started_at >= pending_cutoff)
            .count();
        let pending = self
            .queues
            .values()
            .flat_map(|q| q.iter())
            .filter(|item| item.at >= pending_cutoff)
            .count();
        let historical = self.turn.is_some()
            || !self.jobs.is_empty()
            || !self.calls.is_empty()
            || self.queues.values().any(|q| !q.is_empty());
        let historical_without_current_process = historical
            && open_turn.is_none()
            && open_step.is_none()
            && jobs == 0
            && in_flight == 0
            && pending == 0;
        SessionWork {
            path: path.to_path_buf(),
            session_id: self.session_id.clone(),
            open_turn,
            open_step,
            jobs,
            in_flight,
            pending,
            uncertain: self.problem.is_some() || pending_bytes > 0,
            problem: self.problem.clone(),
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
}

impl Cache {
    fn new(compressed: bool) -> Self {
        Self {
            offset: 0,
            pending: Vec::new(),
            line_buf: Vec::new(),
            state: SessionState::default(),
            compressed,
        }
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.pending.clear();
        self.line_buf.clear();
        self.state = SessionState::default();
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
        if self.compressed {
            self.pending.extend_from_slice(&buf);
            self.drain_frames();
        } else {
            self.line_buf.extend_from_slice(&buf);
            self.drain_lines();
        }
        Ok(())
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
                    self.line_buf.extend_from_slice(&out);
                    self.drain_lines();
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
            self.pending.drain(..consumed);
        }
        if let Some(failure) = failure
            && self.state.problem.is_none()
        {
            self.state.problem = Some(failure);
        }
    }

    fn drain_lines(&mut self) {
        while let Some(pos) = self.line_buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=pos).collect();
            let trimmed = trim_ascii(&line[..line.len().saturating_sub(1)]);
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

    /// Scan every log. Unchanged files cost a metadata lookup; appended bytes
    /// are decoded incrementally.
    pub fn scan(&mut self, sessions_root: &Path, cutoff_ms: i64) -> ScanSnapshot {
        let mut files = Vec::new();
        let mut warnings = Vec::new();
        collect_logs(sessions_root, &mut files, &mut warnings);
        let seen: HashSet<&PathBuf> = files.iter().collect();
        self.caches.retain(|p, _| seen.contains(p));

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
            if len < cache.offset {
                cache.reset();
            }
            if len != cache.offset
                && let Err(e) = cache.read_new(path, len)
            {
                warnings.push(format!("{}: {e}", path.display()));
            }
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
}
