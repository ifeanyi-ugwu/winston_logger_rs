//! Closing a `DirectLayer` and counting what its transports did.

mod common;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, OnceLock,
};

use common::{finishes, Capture};
use logform::FormattedEntry;
use tracing_subscriber::prelude::*;
use winston::{default_spawner, Medium, Transport, TransportResult};
use winston_tracing::DirectLayer;

struct Closing {
    inner: Capture,
    closed: Arc<AtomicBool>,
}

impl Transport for Closing {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.inner.log(entry).await
    }

    async fn close(self) -> TransportResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn closing_layer() -> (DirectLayer, Capture, Arc<AtomicBool>) {
    let (inner, closed) = (Capture::default(), Arc::new(AtomicBool::new(false)));
    let layer = DirectLayer::builder(default_spawner())
        .transport(Closing {
            inner: inner.clone(),
            closed: Arc::clone(&closed),
        })
        .build();
    (layer, inner, closed)
}

#[test]
fn close_writes_queued_entries_and_closes_the_transport_while_installed() {
    let (layer, capture, closed) = closing_layer();
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .set_default();

    for _ in 0..50 {
        tracing::info!("queued");
    }
    layer.close();

    assert_eq!(capture.entries().len(), 50);
    assert!(closed.load(Ordering::SeqCst));

    tracing::info!("too late");
    layer.flush();
    layer.close();
    assert_eq!(capture.entries().len(), 50);
}

#[test]
fn close_async_does_the_same() {
    let (layer, capture, closed) = closing_layer();
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .set_default();

    tracing::info!("queued");
    futures::executor::block_on(layer.close_async());

    assert_eq!(capture.messages(), ["queued"]);
    assert!(closed.load(Ordering::SeqCst));
}

/// Holds its first write until the gate opens.
struct Gated {
    started: mpsc::SyncSender<()>,
    gate: Mutex<mpsc::Receiver<()>>,
}

impl Transport for Gated {
    const MEDIUM: Medium = Medium::Remote;

    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        let _ = self.started.try_send(());
        let _ = self.gate.lock().unwrap().recv();
        Ok(())
    }
}

#[test]
fn stats_count_the_entries_a_full_queue_dropped() {
    let (started, on_start) = mpsc::sync_channel(1);
    let (open, gate) = mpsc::channel();
    let layer = DirectLayer::builder(default_spawner())
        .transport(Gated {
            started,
            gate: Mutex::new(gate),
        })
        .transport(Capture::default())
        .build();
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .set_default();

    tracing::info!("being written");
    on_start.recv().unwrap();
    for _ in 0..DirectLayer::QUEUE_CAPACITY + 5 {
        tracing::info!("queued or dropped");
    }

    let stats = layer.transport_stats();
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].dropped_total, 5);
    assert_eq!(
        stats[0].dispatched_total,
        DirectLayer::QUEUE_CAPACITY as u64 + 1
    );
    drop(open);
}

#[test]
fn close_async_finishes_when_a_full_queues_worker_shares_the_thread() {
    let (send, mut spawned) = futures::channel::mpsc::unbounded();
    let layer = DirectLayer::builder(Arc::new(move |task| send.unbounded_send(task).unwrap()))
        .transport(Capture::default())
        .build();
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .set_default();
    for _ in 0..DirectLayer::QUEUE_CAPACITY + 1 {
        tracing::info!("queued or dropped");
    }

    finishes("close_async", move || {
        let worker = spawned.try_next().unwrap().unwrap();
        // `join` polls the close before the worker has made any room.
        futures::executor::block_on(futures::future::join(layer.close_async(), worker));
    });
}

/// Calls into the layer that feeds it before each write.
struct CallsItsLayer {
    inner: Capture,
    layer: Arc<OnceLock<DirectLayer>>,
    call: fn(&DirectLayer),
}

impl Transport for CallsItsLayer {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        (self.call)(self.layer.get().unwrap());
        self.inner.log(entry).await
    }
}

fn written_while_calling(call: fn(&DirectLayer)) -> Vec<String> {
    let (capture, slot) = (Capture::default(), Arc::new(OnceLock::new()));
    let layer = DirectLayer::builder(default_spawner())
        .transport(CallsItsLayer {
            inner: capture.clone(),
            layer: Arc::clone(&slot),
            call,
        })
        .build();
    let _ = slot.set(layer.clone());
    let _guard = tracing_subscriber::registry()
        .with(layer.clone())
        .set_default();

    for message in ["one", "two"] {
        tracing::info!("{message}");
        let layer = layer.clone();
        finishes("flush", move || layer.flush());
    }
    capture.messages()
}

#[test]
fn flush_from_a_transport_does_nothing() {
    assert_eq!(written_while_calling(DirectLayer::flush), ["one", "two"]);
}

#[test]
fn close_from_a_transport_does_nothing() {
    assert_eq!(written_while_calling(DirectLayer::close), ["one", "two"]);
}
