// A level or key as it is logged: `r#` is Rust's escape, not part of the name.
#[doc(hidden)]
#[macro_export]
macro_rules! __name {
    ($name:ident) => {
        stringify!($name).trim_start_matches("r#")
    };
}

/// Logs one entry at `level`, to the global logger or to a logger given first.
///
/// - `log!(info, message)`
/// - `log!(info, message, key = value, ...)`
/// - `log!(@global, info, message, metadata)`
/// - `log!(logger, info, message)`
/// - `log!(logger, info, message, key = value, ...)`
/// - `log!(logger, info, message, metadata)`
///
/// `metadata` is an expression such as `meta!(...)`. With the global logger and
/// a metadata expression, a message that is a bare variable is read as the level
/// of an explicit logger, so write `log!(@global, info, msg, fields)`.
///
/// A trailing comma is accepted.
///
/// A raw identifier drops its `r#` in the level and in a key, so `r#type = 1`
/// sets the key `type`.
///
/// # Panics
/// The global logger forms panic if the global logger is not initialized.
#[macro_export]
macro_rules! log {
    // `@` starts no expression, so this arm cannot capture an explicit logger.
    (@global, $level:ident, $message:expr, $meta:expr $(,)?) => {{
        if $crate::is_level_enabled($crate::__name!($level)) {
            let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
            let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
            $crate::log(entry);
        }
    }};

    // First case: No logger, simple logging
    ($level:ident, $message:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        if $crate::is_level_enabled($crate::__name!($level)) {
            let entry = $crate::format::LogInfo::new($crate::__name!($level), $message)
                $(.with_meta($crate::__name!($key), $value))*;
            $crate::log(entry);
        }
    }};

    // Second case: With logger and key-value metadata
    ($logger:expr, $level:ident, $message:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        if $logger.is_level_enabled($crate::__name!($level)) {
            let entry = $crate::format::LogInfo::new($crate::__name!($level), $message)
                $(.with_meta($crate::__name!($key), $value))*;
            $logger.log(entry);
        }
    }};

    // Third case: With logger and metadata as an expression (e.g., meta!(key1 = value1, key2 = value2))
    ($logger:expr, $level:ident, $message:expr, $meta:expr $(,)?) => {{
        if $logger.is_level_enabled($crate::__name!($level)) {
            let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
            let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
            $logger.log(entry);
        }
    }};

    // Fourth case: No logger and with metadata as an expression (e.g., meta!(key1 = value1, key2 = value2))
    ($level:ident, $message:expr, $meta:expr $(,)?) => {{
        if $crate::is_level_enabled($crate::__name!($level)) {
            let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
            let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
            $crate::log(entry);
        }
    }};
}

/// Async twin of [`log!`], for use on an async runtime. Each arm mirrors
/// [`log!`] but dispatches through `log_async`, yielding the task under a
/// saturated `Block` slot instead of parking the thread.
///
/// It expands to an `async {}` block, so the suspend point stays **visible** at
/// the call site — invoke it with `.await`:
///
/// ```no_run
/// use winston::{log_async, Logger};
///
/// async fn save(logger: Logger, id: u64) {
///     log_async!(logger, info, "saved", user = id).await; // explicit logger
///     log_async!(info, "saved").await; // global logger
/// }
/// ```
///
/// With the global logger and a metadata expression, a message that is a bare
/// variable is read as the level of an explicit logger, so write
/// `log_async!(@global, info, msg, fields)`.
///
/// The level-gate is lazy (nothing is built when the level is off). While a
/// `Block` transport is full the future holds the entry, and dropping the future
/// then loses it for that transport. Opt-in behind the `async-log` feature; see
/// [`Logger::log_async`](crate::Logger::log_async) for the cancellation
/// contract.
///
/// # Panics
/// The global logger forms panic when polled if the global logger is not
/// initialized.
#[cfg(feature = "async-log")]
#[macro_export]
macro_rules! log_async {
    // `@` starts no expression, so this arm cannot capture an explicit logger.
    (@global, $level:ident, $message:expr, $meta:expr $(,)?) => {{
        async {
            if $crate::is_level_enabled($crate::__name!($level)) {
                let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
                $crate::log_async(entry).await;
            }
        }
    }};

    // Global logger, key-value metadata.
    ($level:ident, $message:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        async {
            if $crate::is_level_enabled($crate::__name!($level)) {
                let entry = $crate::format::LogInfo::new($crate::__name!($level), $message)
                    $(.with_meta($crate::__name!($key), $value))*;
                $crate::log_async(entry).await;
            }
        }
    }};

    // Explicit logger, key-value metadata.
    ($logger:expr, $level:ident, $message:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        async {
            if $logger.is_level_enabled($crate::__name!($level)) {
                let entry = $crate::format::LogInfo::new($crate::__name!($level), $message)
                    $(.with_meta($crate::__name!($key), $value))*;
                $logger.log_async(entry).await;
            }
        }
    }};

    // Explicit logger, metadata as an expression (e.g. `meta!(...)`).
    ($logger:expr, $level:ident, $message:expr, $meta:expr $(,)?) => {{
        async {
            if $logger.is_level_enabled($crate::__name!($level)) {
                let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
                $logger.log_async(entry).await;
            }
        }
    }};

    // Global logger, metadata as an expression.
    ($level:ident, $message:expr, $meta:expr $(,)?) => {{
        async {
            if $crate::is_level_enabled($crate::__name!($level)) {
                let entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                let entry = $meta.into_iter().fold(entry, |acc, (key, value)| acc.with_meta(key, value));
                $crate::log_async(entry).await;
            }
        }
    }};
}

/// Builds entry metadata from `key = value` pairs.
///
/// Pass the result where a metadata expression is taken: the `metadata` forms of
/// [`log!`], the macros from
/// [`create_level_macros!`](crate::create_level_macros), and, wrapped in `Some`,
/// the methods from [`create_log_methods!`](crate::create_log_methods). The inline
/// `key = value` form of [`log!`] takes values that convert into
/// `serde_json::Value`. `meta!` takes any `Serialize` value, such as a
/// user-defined struct.
///
/// The result is a `Vec<(&'static str, serde_json::Value)>` in the order
/// written. The calling crate does not need a `serde_json` dependency. A raw
/// identifier drops its `r#`, so `r#type = 1` gives the key `type`. A repeated key
/// appears twice, and the later value wins when the pairs are added to an
/// entry. A value is moved in; pass a reference to keep it. A NaN or infinite
/// float becomes `null`. At least one pair is required.
///
/// Written inline in a logging macro call, `meta!` runs only if the level is
/// enabled. Built beforehand, or passed to a generated method, it always runs.
///
/// # Panics
/// Panics if a value cannot be serialized to a `serde_json::Value`, such as a map
/// with keys that JSON cannot hold or an integer too large for a JSON number.
///
/// ```
/// let fields = winston::meta!(user_id = 42, tags = ["a", "b"]);
/// assert_eq!(fields[0].0, "user_id");
/// assert_eq!(fields.len(), 2);
/// ```
#[macro_export]
macro_rules! meta {
    ($($key:ident = $value:expr),+ $(,)?) => {{
        vec![
            $(
                ($crate::__name!($key), $crate::serde_json::to_value($value).unwrap())
            ),+
        ]
    }}
}

/// Generates a `LoggerMethods` trait, implemented for
/// [`Logger`](crate::Logger), with one method per level named:
/// `fn info(&self, message: &str, metadata: Option<Vec<(&'static str, serde_json::Value)>>)`.
///
/// The trait is defined where the macro is invoked. Import it from there to call
/// the methods in another module. The trait name is fixed, so list every level in
/// one invocation per module. There is no global-logger form.
///
/// A disabled level builds no entry, but the caller has already evaluated the
/// arguments. [`log!`] and the macros from
/// [`create_level_macros!`](crate::create_level_macros) skip that work. The names
/// are not checked at compile time. Entries at a level the logger's table lacks
/// are dropped, and the name is reported on stderr. A level that shares its name
/// with a `Logger` method, such as `log`, `flush` or `close`, is shadowed by that
/// method under dot-call syntax.
///
/// ```
/// winston::create_log_methods!(info, warn);
///
/// fn main() {
///     let logger = winston::Logger::builder()
///         .transport(winston::transports::stdout())
///         .build();
///
///     logger.info("ready", None);
///     logger.warn("disk space low", Some(winston::meta!(used_percent = 92)));
/// }
/// ```
#[macro_export]
macro_rules! create_log_methods {
    ($($level:ident),* $(,)?) => {
        pub trait LoggerMethods {
            $(
                fn $level(&self, message: &str, metadata: Option<Vec<(&'static str, $crate::serde_json::Value)>>);
            )*
        }

        impl LoggerMethods for $crate::Logger {
            $(
                fn $level(&self, message: &str, metadata: Option<Vec<(&'static str, $crate::serde_json::Value)>>) {
                    if self.is_level_enabled($crate::__name!($level)) {
                        let mut entry = $crate::format::LogInfo::new($crate::__name!($level), message);
                        if let Some(meta) = metadata {
                            for (key, value) in meta {
                                entry = entry.with_meta(key, value);
                            }
                        }
                        self.log(entry);
                    }
                }
            )*
        }
    };
}

/// Async twin of [`create_log_methods!`]: generates an `AsyncLoggerMethods`
/// trait (and its impl on [`Logger`](crate::Logger)) with an
/// `async fn ${level}_async` per level, dispatching through `log_async`. The
/// `_async` suffix keeps them from colliding with the sync
/// [`create_log_methods!`] methods; call them with `.await`. Opt-in behind the
/// `async-log` feature.
///
/// The trait is defined where the macro is invoked. Import it from there to
/// call the methods in another module.
///
/// ```
/// winston::create_async_log_methods!(info, warn, error);
///
/// async fn ready(logger: winston::Logger) {
///     logger.info_async("ready", None).await;
/// }
/// ```
#[cfg(feature = "async-log")]
#[macro_export]
macro_rules! create_async_log_methods {
    ($($level:ident),* $(,)?) => {
        $crate::paste::paste! {
            #[allow(async_fn_in_trait)]
            pub trait AsyncLoggerMethods {
                $(
                    async fn [<$level _async>](
                        &self,
                        message: &str,
                        metadata: Option<Vec<(&'static str, $crate::serde_json::Value)>>,
                    );
                )*
            }

            impl AsyncLoggerMethods for $crate::Logger {
                $(
                    async fn [<$level _async>](
                        &self,
                        message: &str,
                        metadata: Option<Vec<(&'static str, $crate::serde_json::Value)>>,
                    ) {
                        if self.is_level_enabled($crate::__name!($level)) {
                            let mut entry =
                                $crate::format::LogInfo::new($crate::__name!($level), message);
                            if let Some(meta) = metadata {
                                for (key, value) in meta {
                                    entry = entry.with_meta(key, value);
                                }
                            }
                            self.log_async(entry).await;
                        }
                    }
                )*
            }
        }
    };
}

/// Defines one logging macro per level name: `create_level_macros!(info, warn)`
/// gives `info!` and `warn!`. Each takes these forms:
///
/// - `info!(message)`: global logger
/// - `info!("literal", metadata)`: global logger, literal message only
/// - `info!(@global, message, metadata)`: global logger, any message expression
/// - `info!(logger, message)`
/// - `info!(logger, message, metadata)`
///
/// A trailing comma is accepted.
///
/// `metadata` is an expression such as [`meta!`]`(..)`. The inline `key = value`
/// form of [`log!`] is not accepted. A variable message followed by metadata is
/// read as a logger and a message, so write `info!(@global, message, metadata)`.
///
/// The generated macros are not exported. They are visible after the invocation,
/// in the same module and in modules declared later inside it. Invoke at the top
/// of the crate root, before the `mod` items, to use them across the crate. From
/// any other module, `#[macro_use]` on that module makes them visible after it.
///
/// A level named like a standard macro, such as `panic` or `r#try`, cannot be
/// used here: calling the generated macro is the error E0659, because Rust does
/// not let a macro generated by another macro shadow a standard one. Log at that
/// level with [`log!`] or a method from
/// [`create_log_methods!`](crate::create_log_methods).
///
/// The message and metadata are evaluated only if the level is enabled. The logger
/// expression is evaluated twice when the entry is logged, so pass a variable. The
/// names are not checked at compile time. Entries at a level the logger's table
/// lacks are dropped, and the name is reported on stderr. A generated macro that is
/// never invoked raises `unused_macros` in the calling crate.
///
/// # Panics
/// The global logger forms panic if the global logger is not initialized.
///
/// ```
/// winston::create_level_macros!(info, warn);
///
/// fn main() {
///     let logger = winston::Logger::builder()
///         .transport(winston::transports::stdout())
///         .build();
///
///     info!(logger, "ready");
///     warn!(logger, "disk space low", winston::meta!(used_percent = 92));
/// }
/// ```
#[macro_export]
macro_rules! create_level_macros {
    ($($level:ident),* $(,)?) => {
        $(
            $crate::__level_macro!(($) $level);
        )*
    };
}

// The generator of one macro for `create_level_macros!`. `$d` is a `$` passed in,
// because a `$(..)` written in the generator itself would be read as its own
// repetition.
#[doc(hidden)]
#[macro_export]
macro_rules! __level_macro {
    (($d:tt) $level:ident) => {
        macro_rules! $level {
            // using the @global is unclean, this would still allow them pass in string literals naturally whilst keeping the @global arm for flexibility of passing the message via an expression
            ($message:literal, $meta:expr $d(,)?) => {{
                if $crate::is_level_enabled($crate::__name!($level)) {
                    let mut entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                    for (key, value) in $meta {
                        entry = entry.with_meta(key, value);
                    }
                    $crate::log(entry);
                }
            }};

            // First arm: Log without metadata
            ($logger:expr, $message:expr $d(,)?) => {
                $crate::log!($logger, $level, $message)
            };

            // Second arm: Log with metadata
            ($logger:expr, $message:expr, $meta:expr $d(,)?) => {{
                if $logger.is_level_enabled($crate::__name!($level)) {
                    let mut entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                    for (key, value) in $meta {
                        entry = entry.with_meta(key, value);
                    }
                    $logger.log(entry);
                }
            }};

            // Third arm: Log without metadata using the global logger
            ($message:expr $d(,)?) => {
                $crate::log!($level, $message)
            };

            // Fourth arm: Log with metadata using the global logger
            // Modified to use a special marker to distinguish from the first arm
            (@global, $message:expr, $meta:expr $d(,)?) => {{
                if $crate::is_level_enabled($crate::__name!($level)) {
                    let mut entry = $crate::format::LogInfo::new($crate::__name!($level), $message);
                    for (key, value) in $meta {
                        entry = entry.with_meta(key, value);
                    }
                    $crate::log(entry);
                }
            }};
        }
    };
}

/// Async twin of [`create_level_macros!`]: for each `$level`, generates a
/// `${level}_async!` macro (e.g. `info` → `info_async!`) that dispatches through
/// [`log_async!`]. Each generated macro expands to an `async {}` block —
/// call it with `.await`. Opt-in behind the `async-log` feature.
///
/// The global logger takes metadata directly when the message is a literal, and
/// needs `@global` when the message is any other expression. A trailing comma
/// is accepted.
///
/// ```no_run
/// winston::create_async_level_macros!(error, warn, info, debug, trace);
///
/// async fn run(logger: winston::Logger, region: &str, status: String) {
///     info_async!(logger, "ready").await;
///     warn_async!("degraded").await; // global logger
///     warn_async!("degraded", winston::meta!(region = region)).await;
///     warn_async!(@global, status, winston::meta!(region = region)).await;
/// }
/// # fn main() {}
/// ```
#[cfg(feature = "async-log")]
#[macro_export]
macro_rules! create_async_level_macros {
    ($($level:ident),* $(,)?) => {
        $(
            $crate::__async_level_macro!(($) $level);
        )*
    };
}

// Twin of `__level_macro!` for `create_async_level_macros!`.
#[cfg(feature = "async-log")]
#[doc(hidden)]
#[macro_export]
macro_rules! __async_level_macro {
    (($d:tt) $level:ident) => {
        $crate::paste::paste! {
            #[macro_export]
            macro_rules! [<$level _async>] {
                // Global logger, literal message and metadata. Precedes the
                // explicit logger arms, which match the same two tokens.
                ($message:literal, $meta:expr $d(,)?) => {
                    $crate::log_async!($level, $message, $meta)
                };
                // Explicit logger, no metadata.
                ($logger:expr, $message:expr $d(,)?) => {
                    $crate::log_async!($logger, $level, $message)
                };
                // Explicit logger, metadata expression.
                ($logger:expr, $message:expr, $meta:expr $d(,)?) => {
                    $crate::log_async!($logger, $level, $message, $meta)
                };
                // Global logger, no metadata.
                ($message:expr $d(,)?) => {
                    $crate::log_async!($level, $message)
                };
                // Global logger, metadata expression.
                (@global, $message:expr, $meta:expr $d(,)?) => {
                    $crate::log_async!($level, $message, $meta)
                };
            }
        }
    };
}
