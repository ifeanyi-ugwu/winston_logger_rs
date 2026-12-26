mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{entry, gzip, line, messages, names, today, Capture};
use futures::executor::block_on;
use tempfile::TempDir;
use winston_daily_rotate_file::{archive::ship_rotated_files, DailyRotateFile};
use winston_transport::Transport;

#[test]
fn building_prunes_files_left_by_earlier_runs() {
    let temp = TempDir::new().unwrap();
    for day in 1..=5 {
        let name = format!("app.log.2000-01-0{day}");
        std::fs::write(temp.path().join(name), line("old")).unwrap();
    }

    let _transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_files(3)
        .build()
        .unwrap();

    assert_eq!(
        names(temp.path()),
        [
            "app.log.2000-01-04".to_owned(),
            "app.log.2000-01-05".to_owned(),
            today("app.log")
        ]
    );
}

#[test]
fn retention_orders_by_the_date_in_the_name_and_deletes_plain_files() {
    let temp = TempDir::new().unwrap();
    // Written newest date first, so modification order is the reverse.
    for name in [
        "app.log.2000-01-03",
        "app.log.2000-01-02",
        "app.log.2000-01-01",
    ] {
        std::fs::write(temp.path().join(name), line("old")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .max_files(3)
        .zipped_archive(true)
        .build()
        .unwrap();
    block_on(transport.log(entry("first"))).unwrap();

    let left = names(temp.path());
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(
        !left.iter().any(|n| n.contains("2000-01-01")),
        "the oldest date outlived a newer one: {left:?}"
    );
}

/// Rotates and compresses on one thread while another ships continuously.
#[test]
fn shipping_during_compression_delivers_each_entry_once() {
    const ENTRIES: usize = 300;
    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .zipped_archive(true)
        .build()
        .unwrap();
    let rotation = transport.rotation_handle();
    let target = Capture::default();
    let done = Arc::new(AtomicBool::new(false));

    let shipper = std::thread::spawn({
        let (target, done) = (target.clone(), Arc::clone(&done));
        move || loop {
            let last = done.load(Ordering::SeqCst);
            let stats = block_on(ship_rotated_files(&rotation, &target, 10)).unwrap();
            assert_eq!(stats.ship_failures, 0, "{:?}", stats.last_ship_error);
            assert_eq!(stats.delete_failures, 0, "{:?}", stats.last_delete_error);
            if last {
                break;
            }
        }
    });
    for i in 0..ENTRIES {
        block_on(transport.log(entry(&i.to_string()))).unwrap();
    }
    block_on(transport.close()).unwrap();
    done.store(true, Ordering::SeqCst);
    shipper.join().unwrap();

    let mut seen = target.0.lock().unwrap().clone();
    for name in names(temp.path()) {
        assert!(!name.ends_with(".gz"), "unshipped {name}");
        seen.extend(messages(&temp.path().join(name)));
    }
    seen.sort_by_key(|m| m.parse::<usize>().unwrap());
    let expected: Vec<String> = (0..ENTRIES).map(|i| i.to_string()).collect();
    assert_eq!(seen, expected);
}

#[test]
fn a_compression_interrupted_by_a_crash_ships_once() {
    let temp = TempDir::new().unwrap();
    // Crash after the archive was completed, before the original was removed.
    std::fs::write(temp.path().join("app.log.2000-01-01"), line("a")).unwrap();
    gzip(&temp.path().join("app.log.2000-01-01.gz"), &line("a"));
    // Crash while the archive was being written.
    std::fs::write(temp.path().join("app.log.2000-01-02"), line("b")).unwrap();
    std::fs::write(temp.path().join("app.log.2000-01-02.gz.tmp"), "partial").unwrap();
    // Two different files whose names pair up.
    std::fs::write(temp.path().join("app.log.2000-01-03"), line("c")).unwrap();
    gzip(&temp.path().join("app.log.2000-01-03.gz"), &line("d"));

    let transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .zipped_archive(true)
        .build()
        .unwrap();
    let target = Capture::default();
    block_on(ship_rotated_files(
        &transport.rotation_handle(),
        &target,
        10,
    ))
    .unwrap();

    let mut shipped = target.0.lock().unwrap().clone();
    shipped.sort();
    assert_eq!(shipped, ["a", "b", "c", "d"]);
    assert_eq!(names(temp.path()), [today("app.log")]);
}

#[test]
fn a_directory_named_like_a_partial_archive_does_not_stop_the_cleanup() {
    let temp = TempDir::new().unwrap();
    let mut left = vec![today("app.log")];
    for day in 1..=9 {
        let log = format!("app.log.2000-01-0{day}");
        std::fs::write(temp.path().join(&log), line("a")).unwrap();
        gzip(&temp.path().join(format!("{log}.gz")), &line("a"));
        left.push(format!("{log}.gz"));
    }
    let directory = "app.log.2000-01-05.gz.tmp";
    std::fs::create_dir(temp.path().join(directory)).unwrap();
    left.push(directory.to_owned());

    let _transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .build()
        .unwrap();

    left.sort();
    assert_eq!(names(temp.path()), left);
}

#[test]
fn a_plain_file_of_an_earlier_run_is_compressed_once_its_date_has_passed() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("app.log.2000-01-01"), line("old")).unwrap();
    std::fs::write(temp.path().join(today("app.log")), line("today")).unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .zipped_archive(true)
        .build()
        .unwrap();
    for message in ["a", "b"] {
        block_on(transport.log(entry(message))).unwrap();
    }

    let mut expected = [
        "app.log.2000-01-01.gz".to_owned(),
        today("app.log"),
        today("app.log_1") + ".gz",
        today("app.log_2"),
    ];
    expected.sort();
    assert_eq!(names(temp.path()), expected);
}

#[test]
fn compression_does_not_replace_an_archive_with_other_content() {
    let temp = TempDir::new().unwrap();
    let log = temp.path().join("app.log.2000-01-01");
    let archive = temp.path().join("app.log.2000-01-01.gz");
    std::fs::write(&log, line("in the log")).unwrap();
    gzip(&archive, &line("in the archive"));
    let content = std::fs::read(&archive).unwrap();

    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .zipped_archive(true)
        .build()
        .unwrap();
    for message in ["a", "b"] {
        block_on(transport.log(entry(message))).unwrap();
    }

    assert_eq!(std::fs::read(&archive).unwrap(), content);
    assert_eq!(messages(&log), ["in the log"]);
    // The rotation did compress.
    assert!(temp.path().join(today("app.log") + ".gz").exists());
    assert_eq!(names(temp.path()).len(), 4, "{:?}", names(temp.path()));
}

#[test]
fn a_torn_final_line_is_set_aside_and_the_rest_ships() {
    let temp = TempDir::new().unwrap();
    let torn = temp.path().join("app.log.2000-01-01");
    std::fs::write(
        &torn,
        format!("{}{{\"level\":\"info\",\"mess", line("whole")),
    )
    .unwrap();
    // Unterminated but complete, so it is an entry like any other.
    std::fs::write(
        temp.path().join("app.log.2000-01-02"),
        line("complete").trim_end(),
    )
    .unwrap();
    // Cut short, then ended by whatever opened the file next.
    std::fs::write(
        temp.path().join("app.log.2000-01-03"),
        format!("{}{{\"level\n", line("ended")),
    )
    .unwrap();
    let transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .build()
        .unwrap();
    let target = Capture::default();

    let stats = block_on(ship_rotated_files(
        &transport.rotation_handle(),
        &target,
        10,
    ))
    .unwrap();

    assert_eq!(stats.ship_failures, 0, "{:?}", stats.last_ship_error);
    let mut shipped = target.0.lock().unwrap().clone();
    shipped.sort();
    assert_eq!(shipped, ["complete", "ended", "whole"]);
    assert_eq!(stats.side_files, 2);
    assert!(!torn.exists());
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app.log.2000-01-01.torn")).unwrap(),
        "{\"level\":\"info\",\"mess"
    );
}

#[test]
fn restarts_that_log_nothing_do_not_push_out_files_with_entries() {
    let temp = TempDir::new().unwrap();
    let build = || {
        DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .max_files(3)
            .build()
            .unwrap()
    };
    block_on(build().log(entry("kept"))).unwrap();
    for _ in 0..5 {
        drop(build());
    }

    assert_eq!(messages(&temp.path().join(today("app.log"))), ["kept"]);
}

#[test]
fn empty_files_of_earlier_dates_are_deleted_and_not_counted() {
    let temp = TempDir::new().unwrap();
    for (name, content) in [
        ("app.log.2000-01-01", line("kept")),
        ("app.log.2000-01-02", String::new()),
        ("app.log.2000-01-03", String::new()),
    ] {
        std::fs::write(temp.path().join(name), content).unwrap();
    }
    let _transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_files(2)
        .build()
        .unwrap();
    assert_eq!(
        names(temp.path()),
        ["app.log.2000-01-01".to_owned(), today("app.log")]
    );
}

#[test]
fn a_transport_that_starts_leaves_the_empty_file_of_another_alone() {
    let temp = TempDir::new().unwrap();
    let build = || {
        DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .max_files(14)
            .zipped_archive(true)
            .build()
            .unwrap()
    };
    let mut first = build();
    let mut second = build();
    for i in 0..100 {
        block_on(first.log(entry(&i.to_string()))).unwrap();
    }
    block_on(second.log(entry("second"))).unwrap();

    let mut found: Vec<_> = names(temp.path())
        .iter()
        .flat_map(|name| messages(&temp.path().join(name)))
        .collect();
    assert_eq!(found.pop().as_deref(), Some("second"));
    let expected: Vec<_> = (0..100).map(|i| i.to_string()).collect();
    assert_eq!(found, expected);
}

#[test]
fn an_empty_file_is_neither_rotated_by_size_nor_compressed() {
    let temp = TempDir::new().unwrap();
    // Left by a run that logged nothing.
    std::fs::write(temp.path().join(today("app.log")), "").unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .zipped_archive(true)
        .build()
        .unwrap();
    for message in ["one", "two"] {
        block_on(transport.log(entry(message))).unwrap();
    }
    assert_eq!(names(temp.path()).len(), 3, "{:?}", names(temp.path()));
    let archives = names(temp.path());
    let archives: Vec<_> = archives.iter().filter(|n| n.ends_with(".gz")).collect();
    assert_eq!(archives, [&format!("{}.gz", today("app.log_1"))]);
}

/// Reads every archive the moment it appears.
#[test]
fn an_archive_is_complete_as_soon_as_it_has_its_name() {
    use std::io::Read;

    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1_000_000)
        .zipped_archive(true)
        .build()
        .unwrap();
    let archive = temp.path().join(format!("{}.gz", today("app.log")));
    let reader = std::thread::spawn(move || loop {
        if let Ok(file) = std::fs::File::open(&archive) {
            let mut content = String::new();
            return flate2::read::GzDecoder::new(file)
                .read_to_string(&mut content)
                .map(|_| content.len());
        }
        std::thread::yield_now();
    });

    // About 0.9 MB in the first file, then one entry that rotates it.
    let batch = (0..9_000).map(|i| entry(&format!("{i:060}"))).collect();
    block_on(transport.log_batch(batch)).unwrap();
    block_on(transport.log(entry(&"x".repeat(200_000)))).unwrap();
    let read = reader.join().unwrap();
    assert!(read.is_ok(), "read a partial archive: {read:?}");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn no_entry_goes_to_a_deleted_file_when_its_path_cannot_be_read() {
        let start = |logs: &std::path::Path| {
            let transport = DailyRotateFile::builder()
                .filename(logs.join("app.log"))
                .build()
                .unwrap();
            let current = logs.join(today("app.log"));
            std::fs::remove_file(&current).unwrap();
            (transport, current)
        };

        let temp = TempDir::new().unwrap();
        let (mut transport, current) = start(temp.path());
        symlink(today("app.log"), &current).unwrap();
        block_on(transport.log(entry("a"))).unwrap();
        assert_eq!(messages(&temp.path().join(today("app.log_1"))), ["a"]);

        let logs = temp.path().join("logs");
        let (mut transport, current) = start(&logs);
        set_mode(&logs, 0);
        // Permissions do not stop root.
        let unreadable =
            std::fs::metadata(&current).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound);
        let result = block_on(transport.log(entry("b")));
        set_mode(&logs, 0o755);
        assert!(!unreadable || result.is_err());
    }

    #[test]
    fn logging_goes_on_when_another_file_took_the_name_of_the_current_one() {
        let temp = TempDir::new().unwrap();
        let mut transport = DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .zipped_archive(true)
            .build()
            .unwrap();
        let current = temp.path().join(today("app.log"));
        block_on(transport.log(entry("deleted"))).unwrap();
        std::fs::remove_file(&current).unwrap();
        std::fs::write(&current, line("of another process")).unwrap();
        for message in ["a", "b", "c"] {
            block_on(transport.log(entry(message))).unwrap();
        }

        assert_eq!(messages(&current), ["of another process"]);
        let own = temp.path().join(today("app.log_1"));
        assert_eq!(messages(&own), ["a", "b", "c"]);
    }

    #[test]
    fn a_renamed_file_is_written_to_only_while_a_new_one_cannot_be_created() {
        let temp = TempDir::new().unwrap();
        let mut transport = DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .build()
            .unwrap();
        let current = temp.path().join(today("app.log"));
        let renamed = temp.path().join("renamed");
        block_on(transport.log(entry("a"))).unwrap();
        std::fs::rename(&current, &renamed).unwrap();

        set_mode(temp.path(), 0o555);
        let accepted = block_on(transport.log(entry("b")));
        set_mode(temp.path(), 0o755);
        accepted.unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        block_on(transport.log(entry("c"))).unwrap();

        assert_eq!(messages(&renamed), ["a", "b"]);
        assert_eq!(messages(&current), ["c"]);
    }

    #[test]
    fn logging_goes_on_in_a_new_file_when_the_current_one_was_deleted() {
        let temp = TempDir::new().unwrap();
        let mut transport = DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .build()
            .unwrap();
        let current = temp.path().join(today("app.log"));
        block_on(transport.log(entry("one"))).unwrap();
        std::fs::remove_file(&current).unwrap();
        for message in ["two", "three"] {
            block_on(transport.log(entry(message))).unwrap();
        }
        assert_eq!(messages(&current), ["two", "three"]);

        std::fs::remove_file(&current).unwrap();
        set_mode(temp.path(), 0o555);
        let refused = block_on(transport.log(entry("four")));
        set_mode(temp.path(), 0o755);
        assert!(refused.is_err());
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_symlink_named_like_a_log_is_not_shipped() {
        let temp = TempDir::new().unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, line("outside")).unwrap();
        let logs = temp.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("app.log.2000-01-01"), line("inside")).unwrap();
        symlink(&outside, logs.join("app.log.2000-01-02")).unwrap();
        let transport = DailyRotateFile::builder()
            .filename(logs.join("app.log"))
            .max_files(2)
            .build()
            .unwrap();

        let target = Capture::default();
        block_on(ship_rotated_files(
            &transport.rotation_handle(),
            &target,
            10,
        ))
        .unwrap();

        assert_eq!(*target.0.lock().unwrap(), ["inside"]);
        assert!(logs.join("app.log.2000-01-02").is_symlink());
    }

    #[test]
    fn compression_does_not_write_through_a_planted_symlink() {
        let temp = TempDir::new().unwrap();
        let victim = temp.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        let logs = temp.path().join("logs");
        let mut transport = DailyRotateFile::builder()
            .filename(logs.join("app.log"))
            .max_size(40)
            .zipped_archive(true)
            .build()
            .unwrap();
        symlink(&victim, logs.join(format!("{}.gz.tmp", today("app.log")))).unwrap();

        for message in ["a", "b"] {
            block_on(transport.log(entry(message))).unwrap();
        }

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        // Neither compressed nor lost.
        assert_eq!(messages(&logs.join(today("app.log"))), ["a"]);
    }

    #[test]
    fn a_torn_line_is_not_written_through_a_planted_symlink() {
        let temp = TempDir::new().unwrap();
        let victim = temp.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        let log = temp.path().join("app.log.2000-01-01");
        std::fs::write(&log, "{\"level").unwrap();
        symlink(&victim, temp.path().join("app.log.2000-01-01.torn")).unwrap();
        let transport = DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .build()
            .unwrap();

        let target = Capture::default();
        block_on(ship_rotated_files(
            &transport.rotation_handle(),
            &target,
            10,
        ))
        .unwrap();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!log.exists());
        let saved = temp.path().join("app.log.2000-01-01.torn.1");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "{\"level");
    }

    #[test]
    fn nothing_ships_while_a_torn_line_cannot_be_saved() {
        let temp = TempDir::new().unwrap();
        let logs = temp.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        let content = format!("{}{{\"level", line("whole"));
        std::fs::write(logs.join("app.log.2000-01-01"), content).unwrap();
        let transport = DailyRotateFile::builder()
            .filename(logs.join("app.log"))
            .build()
            .unwrap();
        let rotation = transport.rotation_handle();
        let target = Capture::default();
        let pass = || block_on(ship_rotated_files(&rotation, &target, 10)).unwrap();

        set_mode(&logs, 0o555);
        let failed: Vec<_> = (0..3).map(|_| pass().ship_failures).collect();
        set_mode(&logs, 0o755);
        assert!(target.0.lock().unwrap().is_empty());
        assert_eq!(failed, [1, 1, 1]);

        assert_eq!(pass().files_shipped, 1);
        assert_eq!(*target.0.lock().unwrap(), ["whole"]);
    }

    #[test]
    fn an_archive_keeps_the_permissions_of_the_log() {
        let temp = TempDir::new().unwrap();
        let mut transport = DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .max_size(40)
            .zipped_archive(true)
            .build()
            .unwrap();
        set_mode(&temp.path().join(today("app.log")), 0o600);
        for message in ["a", "b"] {
            block_on(transport.log(entry(message))).unwrap();
        }
        let archive = temp.path().join(format!("{}.gz", today("app.log")));
        let mode = std::fs::metadata(archive).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn shipping_leaves_the_empty_file_of_another_transport_alone() {
    let temp = TempDir::new().unwrap();
    let build = || {
        DailyRotateFile::builder()
            .filename(temp.path().join("app.log"))
            .build()
            .unwrap()
    };
    let mut first = build();
    let second = build();
    let of_first = temp.path().join(today("app.log"));
    let old = temp.path().join("app.log.2000-01-01");
    std::fs::write(&old, "").unwrap();

    let rotation = second.rotation_handle();
    block_on(ship_rotated_files(&rotation, &Capture::default(), 10)).unwrap();

    assert!(of_first.exists(), "{:?}", names(temp.path()));
    assert!(!old.exists(), "an empty file of a past date stayed");
    assert!(!rotation.list_rotated_files().unwrap().contains(&of_first));
    block_on(first.log(entry("first"))).unwrap();
    assert_eq!(messages(&of_first), ["first"]);
}
