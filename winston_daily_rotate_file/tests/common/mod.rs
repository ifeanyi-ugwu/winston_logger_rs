// Each test binary uses a part of this.
#![allow(dead_code)]

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::Local;
use winston_transport::{DynIngestHandle, FormattedEntry, LogInfo, TransportResult};

pub fn entry(message: &str) -> FormattedEntry {
    let info = LogInfo::new("info", message);
    let line = info.to_flat_value().to_string();
    FormattedEntry::new(info, Some(line))
}

pub fn line(message: &str) -> String {
    format!("{{\"level\":\"info\",\"message\":\"{message}\"}}\n")
}

pub fn today(base: &str) -> String {
    format!("{base}.{}", Local::now().format("%Y-%m-%d"))
}

pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

pub fn messages(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap_or_else(|e| panic!("{l:?}: {e}"))
                ["message"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct Capture(pub Arc<Mutex<Vec<String>>>);

impl DynIngestHandle for Capture {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        self.0
            .lock()
            .unwrap()
            .extend(logs.into_iter().map(|l| l.message));
        Box::pin(async { Ok(()) })
    }
}

pub fn gzip(path: &Path, content: &str) {
    use std::io::Write;
    let file = std::fs::File::create(path).unwrap();
    let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    encoder.write_all(content.as_bytes()).unwrap();
    encoder.finish().unwrap();
}
