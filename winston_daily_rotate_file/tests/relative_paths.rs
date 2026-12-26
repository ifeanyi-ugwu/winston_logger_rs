//! Relative paths resolve against the working directory, which is process-wide.
//! These tests change it, so they have a binary of their own and run one at a
//! time.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use chrono::Local;
use futures::executor::block_on;
use tempfile::TempDir;
use winston_daily_rotate_file::DailyRotateFile;
use winston_transport::{FormattedEntry, LogInfo, Transport};

static CWD: Mutex<()> = Mutex::new(());

fn enter(dir: &TempDir) -> MutexGuard<'static, ()> {
    let guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_current_dir(dir.path()).expect("enter temp dir");
    guard
}

fn entry(message: &str) -> FormattedEntry {
    FormattedEntry::new(LogInfo::new("info", message), None)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn today(base: &str) -> String {
    format!("{base}.{}", Local::now().format("%Y-%m-%d"))
}

#[test]
fn the_first_file_is_created_in_dirname() {
    let temp = TempDir::new().unwrap();
    let _cwd = enter(&temp);

    let mut transport = DailyRotateFile::builder()
        .dirname("logs")
        .filename("app.log")
        .build()
        .unwrap();
    block_on(transport.log(entry("one"))).unwrap();

    assert_eq!(names(temp.path()), ["logs"]);
    assert_eq!(names(&temp.path().join("logs")), [today("app.log")]);
}

#[test]
fn the_active_file_is_not_listed_as_rotated() {
    let temp = TempDir::new().unwrap();
    let _cwd = enter(&temp);

    let mut transport = DailyRotateFile::builder()
        .filename("logs/app.log")
        .max_size(1)
        .build()
        .unwrap();
    let rotation = transport.rotation_handle();
    for message in ["one", "two", "three"] {
        block_on(transport.log(entry(message))).unwrap();
    }
    block_on(transport.flush()).unwrap();

    let rotated = rotation.list_rotated_files().unwrap();
    let on_disk = names(&temp.path().join("logs"));
    assert_eq!(rotated.len(), on_disk.len() - 1, "{rotated:?} {on_disk:?}");
    for path in &rotated {
        let content = std::fs::read_to_string(path).unwrap();
        assert!(!content.contains("three"), "active file listed: {path:?}");
    }
}

#[test]
fn a_bare_filename_is_listed_and_pruned_in_the_working_directory() {
    let temp = TempDir::new().unwrap();
    let _cwd = enter(&temp);

    let mut transport = DailyRotateFile::builder()
        .filename("app.log")
        .max_size(1)
        .max_files(2)
        .build()
        .unwrap();
    let rotation = transport.rotation_handle();
    for i in 0..5 {
        block_on(transport.log(entry(&i.to_string()))).unwrap();
    }

    assert_eq!(names(temp.path()).len(), 2);
    assert_eq!(rotation.list_rotated_files().unwrap().len(), 1);
}

#[test]
fn a_later_change_of_working_directory_does_not_move_the_logs() {
    let temp = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let _cwd = enter(&temp);

    let mut transport = DailyRotateFile::builder()
        .filename("app.log")
        .max_size(1)
        .build()
        .unwrap();
    std::env::set_current_dir(elsewhere.path()).unwrap();
    for i in 0..3 {
        block_on(transport.log(entry(&i.to_string()))).unwrap();
    }

    assert!(names(elsewhere.path()).is_empty());
    assert!(names(temp.path()).len() > 1);
}
