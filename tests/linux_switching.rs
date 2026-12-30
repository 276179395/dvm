#![cfg(target_os = "linux")]

use std::fs;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use serde_json::json;

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

struct FakeDesktop(Child);

impl Drop for FakeDesktop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn switches_only_after_confirming_the_fake_desktop_and_preserves_versions() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("home");
    let profile = home.join("profiles/desktop");
    let sessions = home.join("sessions/test");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(&sessions).unwrap();
    fs::write(profile.join("settings"), "default").unwrap();
    let marker = format!(
        "dvm-linux-{}",
        sandbox.path().file_name().unwrap().display()
    );

    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dvm"));
        cmd.env("DSH_HOME", &home)
            .env_remove("DVM_HOME")
            .env_remove("DVM_DSH_EXE")
            .env("DVM_DSH_CMDLINE_MARKER", &marker)
            .stdin(Stdio::null());
        cmd
    };
    let run = |args: &[&str]| command().args(args).output().unwrap();
    success(run(&["init"]));
    success(run(&["create", "work", "--from", "default"]));
    let versions = home.join("dvm/versions");
    fs::write(versions.join("work/settings"), "work").unwrap();
    success(run(&["new", "blank"]));
    assert!(!run(&["new", "BLANK"]).status.success());
    assert_eq!(fs::read_dir(versions.join("blank")).unwrap().count(), 0);

    // bash exec supplies an isolated argv marker without leaving a shell child.
    let mut fake = FakeDesktop(
        Command::new("bash")
            .args(["-c", "exec -a \"$1\" sleep 120", "fake-desktop", &marker])
            .spawn()
            .unwrap(),
    );
    let cmdline = format!("/proc/{}/cmdline", fake.0.id());
    for _ in 0..100 {
        if fs::read(&cmdline).unwrap().starts_with(marker.as_bytes()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(fs::read(&cmdline).unwrap().starts_with(marker.as_bytes()));
    let log = sessions.join("session.v4.jsonl");
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    fs::write(
        &log,
        format!(
            "{}\n{}\n",
            json!({"type":"session","id":"test","version":4}),
            json!({"type":"turn/start","seq":1,"time":time,"data":{"turn":1}}),
        ),
    )
    .unwrap();

    let timed_out = run(&["use", "work", "--on-busy", "wait", "--timeout", "1"]);
    assert!(!timed_out.status.success());
    assert!(String::from_utf8_lossy(&timed_out.stderr).contains("等待超时"));
    assert_eq!(fs::read_link(&profile).unwrap(), versions.join("default"));
    assert!(fake.0.try_wait().unwrap().is_none());
    success(run(&["create", "copy", "--from", "work"]));
    assert!(fake.0.try_wait().unwrap().is_none());

    success(run(&[
        "use",
        "work",
        "--on-busy",
        "safe",
        "--timeout",
        "5",
        "--no-restart",
    ]));
    assert!(!fake.0.wait().unwrap().success());
    assert_eq!(fs::read_link(&profile).unwrap(), versions.join("work"));
    assert_eq!(
        fs::read_to_string(profile.join("settings")).unwrap(),
        "work"
    );
    assert_eq!(
        fs::read_to_string(versions.join("default/settings")).unwrap(),
        "default"
    );
    assert_eq!(
        fs::read_to_string(versions.join("copy/settings")).unwrap(),
        "work"
    );
    assert!(!run(&["remove", "default"]).status.success());
    assert!(!run(&["remove", "work", "--yes"]).status.success());

    // Confine GIO's trash to a disposable HOME and XDG_DATA_HOME.
    let xdg_data = sandbox.path().join("data");
    fs::create_dir_all(&xdg_data).unwrap();
    let config = |cmd: &mut Command| {
        cmd.env("HOME", sandbox.path())
            .env("XDG_DATA_HOME", &xdg_data)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("GIO_USE_VFS", "local");
    };
    let mut remove = command();
    config(&mut remove);
    success(
        remove
            .args(["remove", "default", "--yes"])
            .output()
            .unwrap(),
    );
    assert!(!versions.join("default").exists());
    let trashed = xdg_data.join("Trash/files/default");
    assert_eq!(
        fs::read_to_string(trashed.join("settings")).unwrap(),
        "default"
    );
    let info = fs::read_to_string(xdg_data.join("Trash/info/default.trashinfo")).unwrap();
    assert!(info.contains(&format!("Path={}", versions.join("default").display())));
    fs::rename(trashed, versions.join("default")).unwrap();
    assert!(success(run(&["list"])).contains("default"));
}
