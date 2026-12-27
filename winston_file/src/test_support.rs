//! Helpers the tests of more than one module use.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use logform::{FinalizeExt, FormattedEntry, LogInfo, json, timestamp};
use winston_transport::{LogQuery, QuerySource, TransportResult};

use crate::{FileDrain, FileSource};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn unique_path(stem: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "winston_file_{stem}_{}_{n}.log",
        std::process::id()
    ))
}

pub(crate) fn json_log(level: &str, msg: &str) -> FormattedEntry {
    let log = LogInfo::new(level, msg);
    timestamp().finalize(json()).apply(log).unwrap()
}

pub(crate) fn thread_spawner<F>(fut: F) -> std::thread::JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    std::thread::spawn(move || futures::executor::block_on(fut))
}

pub(crate) fn messages(lines: impl AsRef<[u8]>, query: LogQuery) -> Vec<String> {
    let reader = std::io::Cursor::new(lines.as_ref().to_vec());
    let mut source = FileSource::from_reader(Box::new(reader), query);
    futures::executor::block_on(async {
        let mut messages = Vec::new();
        while let Some(entry) = QuerySource::next(&mut source).await.unwrap() {
            messages.push(entry.message);
        }
        messages
    })
}

/// Everything the drain yields. Deletes the drained file.
pub(crate) fn drained(drain: FileDrain) -> TransportResult<Vec<String>> {
    let (renamed, mut source) = drain.into_parts();
    let mut drained = Vec::new();
    let result = futures::executor::block_on(async {
        while let Some(entry) = source.next_dyn().await? {
            drained.push(entry.message);
        }
        Ok(())
    });
    let _ = std::fs::remove_file(renamed);
    result.map(|()| drained)
}
