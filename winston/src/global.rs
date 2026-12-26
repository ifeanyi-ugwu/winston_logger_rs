use crate::{
    logger::{AddTransportError, TransportHandle},
    Logger,
};
use std::sync::OnceLock;

static GLOBAL_LOGGER: OnceLock<Logger> = OnceLock::new();

/// Initialize the global logger. Call this before using the global logger:
/// apart from [`try_log`], [`is_initialized`] and [`is_level_enabled`], the
/// global functions panic without it.
///
/// # Panics
/// Panics if called more than once.
///
/// # Example
/// ```rust
/// use winston::{transports::stdout, Logger};
///
/// // Create and configure logger
/// let logger = Logger::new(None);
/// logger.add_transport(stdout()).unwrap();
///
/// // Make it global
/// winston::init(logger);
/// ```
pub fn init(logger: Logger) {
    GLOBAL_LOGGER
        .set(logger)
        .expect("Global logger already initialized. Call init() only once.");
}

/// Like [`init`], and returns a guard that flushes and closes the global logger
/// when it drops.
///
/// The global logger lives in a `static`, which is never dropped, so entries
/// still queued and the contents of buffered writers are lost at exit unless
/// something closes it. Bind the guard in `main` and let it drop on return:
///
/// ```rust
/// let _guard = winston::init_guarded(winston::Logger::new(None));
/// // ... runs until the guard drops at the end of `main`.
/// ```
///
/// The guard does not run on `std::process::exit` or an abort, so call
/// [`close`] before either. `init` returns nothing because a guard returned
/// from it would close the logger at once for any caller that ignores the
/// result.
///
/// # Panics
/// Panics if called more than once.
pub fn init_guarded(logger: Logger) -> Guard {
    init(logger);
    Guard(())
}

/// Flushes and closes the global logger on drop, and waits for a close that a
/// transport started. Returned by [`init_guarded`].
///
/// The drop waits as [`Logger::close`] does. If a transport hangs, it hangs too,
/// also after a `close_async` on the logger that timed out. Dropping it inside a
/// `futures` executor can panic.
#[must_use = "dropping the guard closes the global logger; bind it to a variable that lives until exit"]
pub struct Guard(());

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(logger) = try_global_logger() {
            logger.close();
        }
    }
}

/// Get the global logger instance.
///
/// # Panics
/// Panics if `init()` hasn't been called yet.
fn global_logger() -> &'static Logger {
    GLOBAL_LOGGER
        .get()
        .expect("Global logger not initialized. Call winston::init() first.")
}

/// Try to get the global logger instance without panicking.
/// Returns None if not initialized.
fn try_global_logger() -> Option<&'static Logger> {
    GLOBAL_LOGGER.get()
}

/// Check if the global logger has been initialized.
pub fn is_initialized() -> bool {
    GLOBAL_LOGGER.get().is_some()
}

/// Log against the global logger.
#[cfg_attr(
    feature = "async-log",
    doc = "",
    doc = "On an async runtime, prefer [`log_async`](crate::log_async()), which yields the",
    doc = "task under a saturated `Block` slot instead of parking the worker."
)]
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn log(entry: logform::LogInfo) {
    global_logger().log(entry);
}

/// Async dispatch against the global logger — the cooperative twin of [`log()`].
/// Yields the task under a saturated `Block` slot instead of parking the
/// thread. See [`Logger::log_async`](crate::Logger::log_async) for the
/// semantics and the cancellation contract.
///
/// # Panics
/// Panics if the global logger is not initialized.
#[cfg(feature = "async-log")]
pub async fn log_async(entry: logform::LogInfo) {
    global_logger().log_async(entry).await;
}

/// Level check against the global logger without constructing an entry.
/// Returns `true` if the global logger is not yet initialized (let the later
/// `log()` call handle the panic) or if the level passes the cached filter.
pub fn is_level_enabled(level: &str) -> bool {
    match try_global_logger() {
        Some(logger) => logger.is_level_enabled(level),
        None => true,
    }
}

/// Try to log without panicking if not initialized.
/// Returns false if logger not initialized.
pub fn try_log(entry: logform::LogInfo) -> bool {
    if let Some(logger) = try_global_logger() {
        logger.log(entry);
        true
    } else {
        false
    }
}

/// See [`Logger::configure`](crate::Logger::configure).
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn configure(options: crate::LoggerOptions) {
    global_logger().configure(options);
}

/// See [`Logger::clear_transports`](crate::Logger::clear_transports).
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn clear_transports() {
    global_logger().clear_transports();
}

/// See [`Logger::flush`](crate::Logger::flush).
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn flush() -> Result<(), crate::FlushError> {
    global_logger().flush()
}

/// Flushes and closes the global logger. See
/// [`Logger::close`](crate::Logger::close).
///
/// Call it before the process exits, `std::process::exit` included, unless the
/// [`Guard`] from [`init_guarded`] does it: the logger lives in a `static`, which
/// is never dropped.
///
/// The logger stays initialized. Afterwards [`is_initialized`] is still `true`,
/// [`log()`] discards entries, [`try_log`] returns `true` for an entry it
/// discards, and [`init`] still panics. Closing again is harmless.
///
/// # Panics
/// Panics if the global logger is not initialized. Like
/// [`Logger::close`](crate::Logger::close), it also panics if it has to wait
/// inside a `futures` executor; await [`close_async`] there.
pub fn close() {
    global_logger().close();
}

/// Async query against the global logger: one result per queryable transport.
/// See [`Logger::query`](crate::Logger::query).
///
/// # Panics
/// Panics if the global logger is not initialized.
pub async fn query(options: &winston_transport::LogQuery) -> Vec<crate::TransportQueryResult> {
    global_logger().query(options).await
}

/// Async twin of [`flush`] for the global logger.
///
/// # Panics
/// Panics if the global logger is not initialized.
pub async fn flush_async() {
    global_logger().flush_async().await;
}

/// Async twin of [`close`] for the global logger.
///
/// # Panics
/// Panics if the global logger is not initialized.
pub async fn close_async() {
    global_logger().close_async().await;
}

/// Add a transport to the global logger and return a handle for later removal.
///
/// # Errors
/// As [`Logger::add_transport`].
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn add_transport(
    transport: impl crate::logger_transport::IntoLoggerTransport,
) -> Result<TransportHandle, AddTransportError> {
    global_logger().add_transport(transport)
}

/// Remove a transport by its handle.
/// Returns `true` if the transport was found and removed, `false` otherwise.
///
/// # Panics
/// Panics if the global logger is not initialized.
pub fn remove_transport(handle: TransportHandle) -> bool {
    global_logger().remove_transport(handle)
}

/// Register the global logger with the `log` crate.
/// Must be called after `init()`.
///
/// # Errors
/// Returns an error if the `log` crate already has a logger.
///
/// # Panics
/// Panics if the global logger is not initialized.
#[cfg(feature = "log-backend")]
pub fn register_with_log() -> Result<(), log::SetLoggerError> {
    let logger = global_logger();
    log::set_logger(logger)?;
    log::set_max_level(log::LevelFilter::Trace);
    Ok(())
}
