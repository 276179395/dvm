#![cfg(windows)]

//! End-to-end switching tests against a disposable DSH_HOME.
//!
//! A PowerShell process or Node Host with a unique command-line marker
//! stands in for a DSH Desktop process tree. The production detector supports
//! this marker only when DVM_DSH_CMDLINE_MARKER is set explicitly, so these
//! tests never see or touch the real Desktop running on the developer machine.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const DVM: &str = env!("CARGO_BIN_EXE_dvm");

struct Env {
    _dir: TempDir,
    home: PathBuf,
    sessions: PathBuf,
    marker: String,
}

impl Env {
    fn new(marker: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("dsh-home");
        fs::create_dir_all(home.join("profiles").join("desktop")).unwrap();
        let manifest = json!({"dsh":{"profile":{"bundles":[
            "@deepseek-ai/dsh-base", "@deepseek-ai/dsh-desktop-host"
        ]}}});
        fs::write(
            home.join("profiles/desktop/package.json"),
            manifest.to_string(),
        )
        .unwrap();
        fs::write(
            home.join("profiles/desktop/cordis.patch.yml"),
            "# user patch\n[]\n",
        )
        .unwrap();
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            home.join("profiles").join("desktop").join("settings.json"),
            "default",
        )
        .unwrap();
        fs::write(
            home.join("profiles")
                .join("desktop")
                .join("only-default.txt"),
            "v1",
        )
        .unwrap();
        let env = Self {
            _dir: dir,
            home,
            sessions,
            marker: marker.to_string(),
        };
        let out = env.run(&["init", "default"]);
        assert!(out.status.success(), "init failed: {}", stderr(&out));
        let out = env.run(&["create", "work", "--from", "default"]);
        assert!(out.status.success(), "create failed: {}", stderr(&out));
        fs::write(env.version("work").join("settings.json"), "work").unwrap();
        env
    }

    fn version(&self, name: &str) -> PathBuf {
        self.home.join("dvm").join("versions").join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(DVM);
        cmd.args(args)
            .env("DSH_HOME", &self.home)
            .env("DVM_DSH_CMDLINE_MARKER", &self.marker)
            .env_remove("DVM_HOME")
            .env_remove("DVM_DSH_EXE")
            .env_remove("DVM_DSH_CMDLINE_MARKER_NOT_SET");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn assert_uses(&self, expected: &str) {
        let out = self.run(&["current"]);
        assert!(out.status.success(), "current failed: {}", stderr(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
        let got = fs::read_to_string(
            self.home
                .join("profiles")
                .join("desktop")
                .join("settings.json"),
        )
        .unwrap();
        assert_eq!(
            got, expected,
            "the link must resolve to the selected profile"
        );
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct FakePid {
    child: Child,
}

impl FakePid {
    fn host(env: &Env) -> Self {
        let child = Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-host.mjs"))
            .arg(&env.marker)
            .env("DSH_HOME", &env.home)
            .env("DVM_DSH_CMDLINE_MARKER", &env.marker)
            .env_remove("DVM_HOME")
            .env_remove("DVM_DSH_EXE")
            .stdin(Stdio::null())
            .spawn()
            .expect("Node 24+ is required for the fake Desktop Host");
        let mut fake = Self { child };
        fake.wait_for(env, "started");
        fake
    }

    fn wait_for(&mut self, env: &Env, file: &str) {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !env.home.join(file).exists() {
            assert!(
                self.is_alive() && std::time::Instant::now() < until,
                "fake Host: {file}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn spawn(env: &Env) -> Self {
        let marker = &env.marker;
        // A trailing comment lets the marker appear in PowerShell's -Command
        // argument while Start-Sleep keeps the process alive until DVM kills it.
        let script = format!("Start-Sleep -Seconds 120 # {marker}");
        let child = Command::new("powershell.exe")
            .env("DSH_HOME", &env.home)
            .env("DVM_DSH_CMDLINE_MARKER", marker)
            .env_remove("DVM_HOME")
            .env_remove("DVM_DSH_EXE")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start fake DSH process");
        thread::sleep(Duration::from_millis(300));
        Self { child }
    }

    fn is_alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for FakePid {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn session_path(env: &Env) -> PathBuf {
    let dir = env.sessions.join("test-project").join("test-session");
    fs::create_dir_all(&dir).unwrap();
    dir.join("session.v4.jsonl.zstd")
}

fn append_frame(path: &Path, events: &[Value]) {
    let mut text = String::new();
    for event in events {
        text.push_str(&event.to_string());
        text.push('\n');
    }
    let frame = zstd::bulk::compress(text.as_bytes(), 1).unwrap();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(&frame).unwrap();
    file.flush().unwrap();
}

fn event(seq: u64, at: i64, kind: &str, data: Value) -> Value {
    json!({"seq": seq, "time": at, "type": kind, "data": data})
}

/// A turn with a foreground tool call, a background job and a queued message:
/// not safe and certainly not complete.
fn append_busy(path: &Path, at: i64) {
    let events = vec![
        json!({"type": "session", "id": "test-session", "version": 4}),
        event(1, at, "turn/start", json!({"turn": 1})),
        event(2, at, "step/start", json!({"turn": 1, "step": 1})),
        event(
            3,
            at,
            "agent/inbox/spliced",
            json!({"target": "next-step", "start": 0, "inserted": [{}]}),
        ),
        event(
            4,
            at,
            "tool/call",
            json!({"turn": 1, "step": 1, "callId": "c1", "name": "pwsh"}),
        ),
        event(
            5,
            at,
            "job/registered",
            json!({"jobId": "j1", "owner": "tool", "kind": "shell"}),
        ),
    ];
    append_frame(path, &events);
}

/// A safe point inside an unfinished turn: tool result recorded, job settled
/// and the queued message consumed, but the turn has not ended.
fn append_safe_point(path: &Path, at: i64) {
    let events = vec![
        event(6, at, "job/settled", json!({"jobId": "j1"})),
        event(
            7,
            at,
            "agent/inbox/spliced",
            json!({"target": "next-step", "start": 0, "removedCount": 1, "inserted": []}),
        ),
        event(
            8,
            at,
            "tool/result",
            json!({"message": {"toolCallId": "c1"}}),
        ),
        event(9, at, "step/end", json!({"turn": 1, "step": 1})),
    ];
    append_frame(path, &events);
}

fn append_turn_end(path: &Path, at: i64) {
    append_frame(
        path,
        &[event(
            10,
            at,
            "turn/end",
            json!({"turn": 1, "reason": "completed"}),
        )],
    );
}

fn spawn_dvm(env: &Env, args: &[&str]) -> Child {
    env.command(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dvm")
}

fn finish(child: Child) -> (ExitStatus, String, String) {
    let out = child.wait_with_output().unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn assert_still_waiting(child: &mut Child, stderr_so_far: &str) {
    match child.try_wait().unwrap() {
        None => {}
        Some(status) => {
            panic!("dvm exited early ({status}) instead of waiting; stderr: {stderr_so_far}")
        }
    }
}

#[test]
fn new_keeps_busy_desktop_and_credentials_untouched() {
    let env = Env::new(&format!("DVM_NEW_{}", std::process::id()));
    let active = env.version("default");
    assert!(active.join("dvm-bridge.mjs").is_file());
    let global = env.home.join(".credentials.yaml");
    fs::write(&global, "global-fixture").unwrap();
    fs::write(active.join(".env"), "DEEPSEEK_API_KEY=test-only").unwrap();
    let mut fake = FakePid::spawn(&env);
    append_busy(&session_path(&env), now_ms());

    let out = env.run(&["new", "fresh"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let fresh = env.version("fresh");
    assert!(fs::symlink_metadata(&fresh).unwrap().is_dir());
    assert!(fs::read_dir(&fresh).unwrap().next().is_none());
    assert!(!env.run(&["new", "FRESH"]).status.success());
    assert!(
        !env.run(&["new", "other", "--from", "default"])
            .status
            .success()
    );
    assert!(
        !env.run(&["new", "other", "--on-busy", "kill"])
            .status
            .success()
    );
    assert!(!env.version("other").exists());
    assert!(fake.is_alive());
    env.assert_uses("default");
    assert_eq!(fs::read_to_string(&global).unwrap(), "global-fixture");
    assert_eq!(
        fs::read_to_string(active.join(".env")).unwrap(),
        "DEEPSEEK_API_KEY=test-only"
    );

    drop(fake);
    let out = env.run(&["use", "fresh"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let entry = env.home.join("profiles/desktop");
    assert_eq!(
        fs::canonicalize(&entry).unwrap(),
        fs::canonicalize(&fresh).unwrap()
    );
    assert!(fs::read_dir(&entry).unwrap().next().is_none());
    assert_eq!(fs::read_to_string(&global).unwrap(), "global-fixture");
}

#[test]
fn kill_stops_busy_desktop_tree_and_switches() {
    let marker = format!("DVM_TEST_MARKER_KILL_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    let path = session_path(&env);
    append_busy(&path, now_ms());

    let out = env.run(&[
        "use",
        "work",
        "--on-busy",
        "kill",
        "--timeout",
        "10",
        "--poll-ms",
        "30",
    ]);
    assert!(
        out.status.success(),
        "use --on-busy kill failed: {}",
        stderr(&out)
    );
    assert!(
        !fake.is_alive(),
        "the fake DSH process tree must have been terminated"
    );
    env.assert_uses("work");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("已按 kill"), "unexpected output: {text}");
}

#[test]
fn safe_waits_for_tool_and_job_then_stops_before_turn_ends() {
    let marker = format!("DVM_TEST_MARKER_SAFE_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::host(&env);
    let path = session_path(&env);
    append_busy(&path, now_ms());

    let mut dvm = spawn_dvm(
        &env,
        &[
            "use",
            "work",
            "--on-busy",
            "safe",
            "--timeout",
            "20",
            "--poll-ms",
            "30",
        ],
    );
    thread::sleep(Duration::from_millis(500));
    assert_still_waiting(&mut dvm, "the tool call and job are still in flight");
    env.assert_uses("default");

    append_safe_point(&path, now_ms());
    let (status, stdout, stderr) = finish(dvm);
    assert!(status.success(), "use --on-busy safe failed: {stderr}");
    assert!(stdout.contains("已在安全点"), "unexpected output: {stdout}");
    assert!(
        !fake.is_alive(),
        "the fake DSH process tree must have been terminated at the safe point"
    );
    env.assert_uses("work");
}

#[test]
fn wait_does_not_stop_at_safe_point_until_turn_ends() {
    let marker = format!("DVM_TEST_MARKER_WAIT_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::host(&env);
    let path = session_path(&env);
    append_busy(&path, now_ms());

    let mut dvm = spawn_dvm(
        &env,
        &[
            "use",
            "work",
            "--on-busy",
            "wait",
            "--timeout",
            "20",
            "--poll-ms",
            "30",
        ],
    );
    thread::sleep(Duration::from_millis(400));
    assert_still_waiting(&mut dvm, "the turn is still open");
    env.assert_uses("default");

    append_safe_point(&path, now_ms());
    thread::sleep(Duration::from_millis(600));
    assert_still_waiting(
        &mut dvm,
        "an open turn is a safe point, but not a completed task",
    );
    assert!(
        fake.is_alive(),
        "wait must not stop the agent just because it reached a safe point"
    );

    append_turn_end(&path, now_ms());
    let (status, stdout, stderr) = finish(dvm);
    assert!(status.success(), "use --on-busy wait failed: {stderr}");
    assert!(
        stdout.contains("当前任务已完成"),
        "unexpected output: {stdout}"
    );
    assert!(!fake.is_alive());
    env.assert_uses("work");
}

#[test]
fn idle_desktop_is_stopped_without_prompt_or_policy() {
    let marker = format!("DVM_TEST_MARKER_IDLE_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    let path = session_path(&env);
    let at = now_ms();
    append_busy(&path, at);
    append_safe_point(&path, at);
    append_turn_end(&path, at);

    let out = env.run(&["use", "work", "--timeout", "10"]);
    assert!(out.status.success(), "idle use failed: {}", stderr(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("空闲"), "expected idle auto-stop: {stdout}");
    assert!(!fake.is_alive());
    env.assert_uses("work");
}

#[test]
fn busy_noninteractive_without_policy_fails_without_switching_or_killing() {
    let marker = format!("DVM_TEST_MARKER_PROMPT_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    let path = session_path(&env);
    append_busy(&path, now_ms());

    let out = env.run(&["use", "work"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("--on-busy"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(
        fake.is_alive(),
        "choosing nothing must leave Desktop and its work untouched"
    );
    env.assert_uses("default");
}

#[test]
fn active_name_case_and_inactive_clone_never_stop_desktop() {
    let marker = format!("DVM_TEST_MARKER_CASE_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    assert!(env.run(&["use", "DEFAULT"]).status.success());
    assert!(!env.run(&["remove", "DEFAULT", "--yes"]).status.success());
    assert!(!env.run(&["rename", "DEFAULT", "other"]).status.success());
    assert!(
        env.run(&["create", "copy", "--from", "work"])
            .status
            .success()
    );
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn deadline_beats_a_long_poll_even_if_work_finishes_late() {
    let marker = format!("DVM_TEST_MARKER_TIMEOUT_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    let path = session_path(&env);
    append_busy(&path, now_ms());
    let mut dvm = spawn_dvm(
        &env,
        &[
            "use",
            "work",
            "--on-busy",
            "wait",
            "--timeout",
            "1",
            "--poll-ms",
            "5000",
        ],
    );
    // Anchor the delayed completion to the actual start of waiting.
    let mut stderr = std::io::BufReader::new(dvm.stderr.take().unwrap());
    let mut first = String::new();
    std::io::BufRead::read_line(&mut stderr, &mut first).unwrap();
    assert!(first.contains("等待"), "{first}");
    thread::sleep(Duration::from_millis(1400));
    append_safe_point(&path, now_ms());
    append_turn_end(&path, now_ms());
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut rest).unwrap();
    assert!(!dvm.wait().unwrap().success());
    assert!(rest.contains("超时"), "{rest}");
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn gui_pipe_close_cancels_wait_without_stopping_desktop() {
    let marker = format!("DVM_TEST_MARKER_GUI_CANCEL_{}", std::process::id());
    let env = Env::new(&marker);
    fs::write(env.home.join("block"), "1").unwrap();
    let mut fake = FakePid::host(&env);
    append_busy(&session_path(&env), now_ms());
    let mut cli = env
        .command(&[
            "--cancel-on-stdin-close",
            "use",
            "--on-busy",
            "wait",
            "--timeout",
            "10",
            "--",
            "work",
        ])
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(cli.stderr.take().unwrap());
    let mut first = String::new();
    std::io::BufRead::read_line(&mut stderr, &mut first).unwrap();
    assert!(first.contains("请求取消"), "{first}");
    fake.wait_for(&env, "flushing");
    drop(cli.stdin.take());
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut rest).unwrap();
    assert!(!cli.wait().unwrap().success());
    assert!(rest.contains("收到取消请求"), "{rest}");
    fake.wait_for(&env, "released");
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn list_json_marks_the_selected_version() {
    let marker = format!("DVM_TEST_MARKER_GUI_LIST_{}", std::process::id());
    let env = Env::new(&marker);
    let output = env.run(&["list", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["can_adopt"], false);
    assert_eq!(
        report["profile"],
        env.home.join("profiles").join("desktop").to_str().unwrap()
    );
    assert_eq!(
        report["versions"],
        json!([
            {"name": "default", "active": true},
            {"name": "work", "active": false},
        ])
    );
}

// Run a second copy of this test as the marked parent. Only its unmarked
// PowerShell child should survive when the parent exits normally.
fn run_fake_parent() {
    let script = r#"
        [IO.File]::WriteAllText('child.pid', [string]$PID)
        for ($i = 0; $i -lt 600; $i++) {
            if ([IO.File]::Exists('finish-child')) {
                [IO.File]::WriteAllText('child-exiting', 'ok')
                break
            }
            Start-Sleep -Milliseconds 50
        }
    "#;
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(25);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < until {
        if Path::new("finish-root").exists() {
            // Leave the child running until it receives finish-child.
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn orphaned_child_blocks_switch_and_is_not_killed() {
    if std::env::args().any(|a| {
        a.starts_with("DVM_TEST_MARKER_ORPHAN_")
            && std::env::var("DVM_DSH_CMDLINE_MARKER").as_ref() == Ok(&a)
    }) {
        run_fake_parent();
        return;
    }
    let marker = format!("DVM_TEST_MARKER_ORPHAN_{}", std::process::id());
    let env = Env::new(&marker);
    // libtest accepts multiple exact filters. The second is unique to this run.
    let mut root = FakePid {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "orphaned_child_blocks_switch_and_is_not_killed",
                &marker,
            ])
            .env("DSH_HOME", &env.home)
            .env_remove("DVM_HOME")
            .env_remove("DVM_DSH_EXE")
            .env("DVM_DSH_CMDLINE_MARKER", &marker)
            .current_dir(&env.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    };
    let wait_for = |name: &str| {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = fs::read_to_string(env.home.join(name))
                && !text.is_empty()
            {
                return text;
            }
            assert!(std::time::Instant::now() < until, "{name} did not arrive");
            thread::sleep(Duration::from_millis(30));
        }
    };
    let pid = wait_for("child.pid");
    append_busy(&session_path(&env), now_ms());
    let mut dvm = spawn_dvm(
        &env,
        &[
            "use",
            "work",
            "--on-busy",
            "wait",
            "--timeout",
            "10",
            "--poll-ms",
            "400",
        ],
    );
    let mut stderr = std::io::BufReader::new(dvm.stderr.take().unwrap());
    let mut first = String::new();
    std::io::BufRead::read_line(&mut stderr, &mut first).unwrap();
    fs::write(env.home.join("finish-root"), "ok").unwrap();
    let status = dvm.wait().unwrap();
    fs::write(env.home.join("finish-child"), "ok").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut rest).unwrap();
    assert_eq!(wait_for("child-exiting"), "ok");
    assert!(first.contains("等待"), "{first}");
    assert!(
        !status.success() && rest.contains("残留 PID") && rest.contains(&pid),
        "{rest}"
    );
    assert!(!root.is_alive());
    env.assert_uses("default");
}

#[test]
fn remove_requires_confirmation_and_documents_recycling() {
    let env = Env::new(&format!("DVM_TEST_MARKER_RM_{}", std::process::id()));
    let out = env.run(&["rm", "work"]);
    assert!(!out.status.success() && stderr(&out).contains("--yes"));
    let help = env.run(&["remove", "--help"]);
    assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("回收站"));
    assert_eq!(
        fs::read_to_string(env.version("work").join("settings.json")).unwrap(),
        "work"
    );
    env.assert_uses("default");
}

#[test]
fn independent_desktops_are_not_stopped_even_with_kill() {
    let marker = format!("DVM_TEST_MARKER_MULTIPLE_{}", std::process::id());
    let env = Env::new(&marker);
    let mut a = FakePid::spawn(&env);
    let mut b = FakePid::spawn(&env);
    let status = env.run(&["status"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.status.success() && text.contains("跳过工作状态判定"),
        "{text}"
    );
    assert!(
        !text.contains("判定：") && !text.contains("全部完成"),
        "{text}"
    );
    let out = env.run(&["use", "work", "--on-busy", "kill"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("多个独立"), "{}", stderr(&out));
    assert!(a.is_alive() && b.is_alive());
    env.assert_uses("default");
}

#[test]
fn missing_tool_result_cannot_trigger_idle_auto_stop() {
    let marker = format!("DVM_TEST_MARKER_RESULT_{}", std::process::id());
    let env = Env::new(&marker);
    let mut fake = FakePid::spawn(&env);
    let path = session_path(&env);
    let at = now_ms();
    append_frame(
        &path,
        &[
            json!({"type":"session","version":4,"id":"unfinished"}),
            event(1, at, "turn/start", json!({"turn":1})),
            event(2, at, "step/start", json!({"turn":1,"step":1})),
            event(3, at, "tool/call", json!({"turn":1,"step":1,"callId":"c"})),
        ],
    );
    append_frame(
        &path,
        &[
            event(4, at, "step/end", json!({"turn":1,"step":1})),
            event(5, at, "turn/end", json!({"turn":1})),
        ],
    );
    let out = env.run(&["use", "work"]);
    assert!(!out.status.success() && stderr(&out).contains("--on-busy"));
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn plugin_follows_clone_and_can_be_removed_independently() {
    let env = Env::new(&format!("DVM_PLUGIN_{}", std::process::id()));
    let default = env.version("default").join("dvm-bridge.mjs");
    let work = env.version("work").join("dvm-bridge.mjs");
    assert_eq!(fs::read(&default).unwrap(), fs::read(&work).unwrap());
    let patch = env.version("work").join("cordis.patch.yml");
    let installed = fs::read(&patch).unwrap();
    assert!(env.run(&["plugin", "remove", "work"]).status.success());
    assert_eq!(fs::read_to_string(&patch).unwrap(), "# user patch\n[]\n");
    assert!(default.is_file() && !work.exists());
    assert!(env.run(&["plugin", "install", "work"]).status.success());
    assert_eq!(fs::read(&patch).unwrap(), installed);
    let mut fake = FakePid::spawn(&env);
    assert!(!env.run(&["plugin", "remove", "default"]).status.success());
    assert!(fake.is_alive() && default.is_file());
    env.assert_uses("default");
}

#[test]
fn explicit_safe_never_stops_an_idle_desktop_without_a_plugin_handshake() {
    let env = Env::new(&format!("DVM_NO_BRIDGE_{}", std::process::id()));
    assert!(env.run(&["plugin", "remove", "default"]).status.success());
    let mut fake = FakePid::spawn(&env);
    let out = env.run(&["use", "work", "--on-busy", "safe", "--timeout", "8"]);
    assert!(
        !out.status.success() && stderr(&out).contains("握手超时"),
        "{}",
        stderr(&out)
    );
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn aborting_cli_during_flush_releases_host_without_switching() {
    let env = Env::new(&format!("DVM_DISCONNECT_{}", std::process::id()));
    fs::write(env.home.join("block"), "1").unwrap();
    let mut fake = FakePid::host(&env);
    let mut child = spawn_dvm(
        &env,
        &["use", "work", "--on-busy", "wait", "--timeout", "15"],
    );
    fake.wait_for(&env, "flushing");
    assert!(!env.home.join("released").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    fake.wait_for(&env, "released");
    assert!(fake.is_alive());
    assert!(
        !env.home
            .join(format!(".dvm-bridge-{}.ticket", fake.child.id()))
            .exists()
    );
    env.assert_uses("default");
}

#[test]
fn persistence_failure_cancels_switch_and_releases_host() {
    let env = Env::new(&format!("DVM_FLUSH_{}", std::process::id()));
    fs::write(env.home.join("fail"), "1").unwrap();
    let mut fake = FakePid::host(&env);
    let out = env.run(&["use", "work", "--on-busy", "wait", "--timeout", "10"]);
    assert!(!out.status.success(), "{}", stderr(&out));
    fake.wait_for(&env, "released");
    assert!(fake.is_alive());
    env.assert_uses("default");
}

#[test]
fn switch_alias_and_no_restart_keep_a_closed_desktop_closed() {
    let env = Env::new(&format!("DVM_CLOSED_{}", std::process::id()));
    let out = env.run(&["switch", "work", "--on-busy", "wait", "--no-restart"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("已请求重新启动"));
    env.assert_uses("work");
    assert!(
        !env.run(&["create", "copy", "--no-restart"])
            .status
            .success()
    );
}
