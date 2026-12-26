//! Two transports on one filename, which share nothing but the directory, as
//! two processes would.

mod common;

use common::{entry, messages, names, today};
use futures::executor::block_on;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use winston_daily_rotate_file::DailyRotateFile;
use winston_transport::Transport;

/// Entries of every file in `dir`, archives unpacked.
fn all_messages(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for name in names(dir) {
        let path = dir.join(&name);
        if name.ends_with(".gz") {
            let unpacked = TempDir::new().unwrap();
            let plain = unpacked.path().join("plain");
            let archive = std::fs::File::open(&path).unwrap();
            std::io::copy(
                &mut flate2::read::GzDecoder::new(archive),
                &mut std::fs::File::create(&plain).unwrap(),
            )
            .unwrap();
            found.extend(messages(&plain));
        } else {
            assert!(!name.ends_with(".tmp"), "left over: {name}");
            found.extend(messages(&path));
        }
    }
    found.sort();
    found
}

/// Log from both until `enough` says so for the next index, and return what was
/// accepted.
fn log_from_two(
    mut transports: [DailyRotateFile; 2],
    enough: impl Fn(usize) -> bool + Sync,
) -> Vec<String> {
    let mut accepted = std::thread::scope(|scope| {
        let writers: Vec<_> = transports
            .iter_mut()
            .enumerate()
            .map(|(writer, transport)| {
                let enough = &enough;
                scope.spawn(move || {
                    let messages = (0..).take_while(|i| !enough(*i));
                    messages
                        .map(|i| format!("{writer}-{i:07}"))
                        .inspect(|message| block_on(transport.log(entry(message))).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        writers
            .into_iter()
            .flat_map(|writer| writer.join().unwrap())
            .collect::<Vec<_>>()
    });
    accepted.sort();
    accepted
}

/// Not `assert_eq`, which would print every entry.
fn assert_all_kept(dir: &Path, accepted: &[String]) {
    let found = all_messages(dir);
    assert_eq!(found.len(), accepted.len(), "entries found, accepted");
    assert!(found == accepted, "other entries than the accepted ones");
    assert!(names(dir).iter().any(|name| name.ends_with(".gz")));
}

#[test]
fn compression_by_size_loses_no_entry_of_another_transport() {
    for round in 0..20 {
        let temp = TempDir::new().unwrap();
        let build = || {
            DailyRotateFile::builder()
                .filename(temp.path().join("app.log"))
                .max_size(20_000)
                .zipped_archive(true)
                .build()
                .unwrap()
        };
        // One is ahead of the other, or they would rotate at the same moment.
        let mut first = build();
        block_on(first.log(entry(&"x".repeat(1_000 * round)))).unwrap();
        let mut accepted = log_from_two([first, build()], |i| i == 1_000);
        accepted.push("x".repeat(1_000 * round));
        accepted.sort();
        assert_all_kept(temp.path(), &accepted);
    }
}

#[test]
fn only_the_transport_that_writes_a_file_compresses_it_on_the_same_date() {
    let temp = TempDir::new().unwrap();
    let build = || {
        DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .max_size(1)
            .zipped_archive(true)
            .build()
            .unwrap()
    };
    let (mut first, mut second) = (build(), build());
    block_on(first.log(entry("first"))).unwrap();
    for message in ["a", "b", "c"] {
        block_on(second.log(entry(message))).unwrap();
    }

    let of_first = temp.path().join(today("app.log"));
    assert_eq!(messages(&of_first), ["first"]);
    let archives = names(temp.path())
        .iter()
        .filter(|name| name.ends_with(".gz"))
        .count();
    assert_eq!(archives, 2);

    block_on(first.log(entry("again"))).unwrap();
    assert!(!of_first.exists());
    assert_eq!(all_messages(temp.path()).len(), 5);
}

/// Both find each other's files of the last second, and compress the same ones.
#[test]
fn compression_by_date_loses_no_entry_of_another_transport() {
    let temp = TempDir::new().unwrap();
    let build = || {
        DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .date_pattern("%Y-%m-%d_%H-%M-%S")
            .zipped_archive(true)
            .build()
            .unwrap()
    };
    let start = Instant::now();
    let accepted = log_from_two([build(), build()], |_| {
        start.elapsed() > Duration::from_millis(3_500)
    });
    assert_all_kept(temp.path(), &accepted);
}
