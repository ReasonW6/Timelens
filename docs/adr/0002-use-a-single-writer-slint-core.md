---
status: accepted
---

# Use a single-writer Slint core with a bounded collector spool

Timelens V1 uses one normal-privilege Rust, windows-rs, and Slint core as its tray process, UI host, query coordinator, and exclusive SQLite WAL writer. A separately elevated collector sends versioned, length-bounded Protobuf event batches over a mutually authenticated local named pipe and retains unacknowledged aggregates in a 32 MiB checksummed ring spool; overflow preserves the newest observations and creates an explicit monitoring gap. Authoritative activity intervals, application sessions, minute input buckets, and system states are stored directly, while totals and timeline projections remain rebuildable.

## Considered Options

A separate headless core plus UI was rejected because the elevated collector already supplies the necessary crash boundary and another resident process would add memory and IPC. Shared database access, file exchange, and localhost HTTP were rejected because they weaken single-writer ownership or enlarge the privileged protocol. Permanent low-level event sourcing was rejected because it retains unnecessary event detail and increases storage cost; summary-only storage was rejected because reports and projections could not be repaired.

## Consequences

`Timelens.exe` is a single normal per-user instance with an asynchronous SQLite writer and typed UI queries. Snapshot capture runs on a bounded worker thread, while AI work runs as an on-demand normal child process. `Timelens.Collector.exe` has no database, UI, update, AI, or network capability. The normal core and elevated collector start through separate logon tasks, restart after crashes, and both stop on an explicit user exit. Only one Windows session for a user may own the local dataset at a time.

## Consequences as implemented

The decision above still holds; these notes record where the implementation differs from the consequences first written down.

- The core only accepts a collector run that starts at its first event and has no holes, so the spool cannot drop just the oldest batches of a run. A full spool drops whole runs, oldest first, and leaves one monitoring gap over their time in their place. To keep that loss small, a run that has piled up an eighth of the spool undelivered ends, and collection goes on in a new run without a gap; windows open at that moment continue as new window instances.
- There is no separate asynchronous writer. `Storage` lives in an `Arc<Mutex<Storage>>` shared by the UI thread, the named-pipe service thread that ingests collector batches, the snapshot scheduler and the hourly maintenance thread. Writes are serialized by that mutex, so there is still exactly one writing connection; slow queries run on background threads and hand their results back to the UI thread over `mpsc` channels.
- AI summaries were removed ([ticket 18](../wayfinder/timelens-v1/issues/18-remove-ai-summaries.md)). There is no AI child process, and the core makes no network requests.
- Requests from the core for the collector to stop or to pause are not pipe messages but sentinel files in the data directory, whose names are defined in `timelens-ipc`: `collector-stop.request` asks the collector to drain and exit, and `collector-reset.request` / `collector-reset.paused` coordinate pausing it while data is cleared. They work even when the pipe is down. The user's pause and exclusions take a file route too: the core writes them to `collection-policy.dpapi` in the data directory (DPAPI-protected, fixed fields only), and the collector rereads it when the file changes.
