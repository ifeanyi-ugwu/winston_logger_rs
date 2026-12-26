# ADR 0012 — Runtime reconfiguration

**Status:** Accepted. Implemented.

## Context

`configure` took `Option<LoggerOptions>` and documented that it replaces what is set and keeps
the rest. `LoggerOptions::new()` set a level, a format, a level table and an empty transport
list, so a call that changed only the level removed every transport, and a call that changed
only the format reset the level to `info`.

The behaviour followed Node winston, where `configure` removes every transport and resets the
level and default metadata, while keeping the format and level table. Node winston is a
starting point, not a specification: its behaviour is kept where it serves a caller.

## Decision

- **`configure` is a patch.** An unset option keeps the current value. Raising the level of a
  running service is the common change, and it must not close a file or a connection.
- **A transport list replaces the set.** `transport` appends within one `LoggerOptions`; the
  resulting list becomes the whole set.
- **Removing every transport is its own call, `clear_transports`.** `configure` takes
  `LoggerOptions` and not an `Option`, so `configure(None)` does not compile.
- **Defaults belong to creation.** `LoggerOptions::new()` sets nothing. A new logger supplies
  `info`, JSON and the standard level table.
- **`LoggerOptions` is used once.** Its fields are private and it is not `Clone`: clones share
  transports that can be attached only once, so applying a clone removed the live transport
  and attached nothing.
- **A level name the table lacks counts as unset.** A transport then follows the logger, and
  the logger uses `info` if the table has it, or else the table's least severe level. The name
  is kept, so level and table can change in either order. It is reported on stderr where it is
  set or the table changes. Node winston discards
  every entry here and reports nothing.

There is no operation that resets every setting. Setting each one does it.

## Consequences

- Every caller of `configure` changes, and none changes meaning without a compile error,
  except `configure(Default::default())`, which meant `configure(None)` and removed every
  transport, and now changes nothing.
- A listed clone of a transport the logger is running carries over, taking the clone's level
  and format. Attaching consumes the transport, so it cannot be closed and reopened, and
  closing it for being listed would contradict the list being the whole new set. Queue
  settings are fixed when the worker starts.
- A `LoggerTransport` otherwise attaches once. One that cannot attach is skipped and
  reported, and a list in which none attaches leaves the current transports in place.
- A child shares its parent's core, so `configure` on either affects both. A child's bindings
  are kept.
- Held entries are unaffected by a change that leaves the logger without transports. They are
  formatted and filtered by the settings in force when a transport takes them.
