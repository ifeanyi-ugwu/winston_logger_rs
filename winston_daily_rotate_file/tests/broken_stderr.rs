//! A service whose stderr goes to a pipe can outlive the reader. The transport
//! must keep logging when a report cannot be written.
#![cfg(unix)]

mod common;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use common::{entry, messages, today};
use futures::executor::block_on;
use tempfile::TempDir;
use winston_daily_rotate_file::DailyRotateFile;
use winston_transport::Transport;

const CHILD: &str = "WINSTON_TEST_BROKEN_STDERR_CHILD";

#[test]
fn a_failed_rotation_with_a_broken_stderr_does_not_panic() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--nocapture",
            "a_failed_rotation_with_a_broken_stderr_does_not_panic",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    // The child starts once its stdin closes, after its stderr has lost its
    // reader.
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

fn child() {
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();

    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("logs");
    let mut transport = DailyRotateFile::builder()
        .filename(dir.join("app.log"))
        .max_size(1)
        .build()
        .unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    block_on(transport.log(entry("one"))).unwrap();
    set_mode(0o555);
    let result = block_on(transport.log(entry("two")));
    set_mode(0o755);
    result.unwrap();
    assert_eq!(messages(&dir.join(today("app.log"))), ["one", "two"]);
}
