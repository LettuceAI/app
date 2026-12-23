# lettuce-observability

Sets up the global `tracing` subscriber, writes and sanitizes daily log files, reads them back for the in-app log viewer, and writes panic reports.

Other crates only emit standard `tracing` spans and events. User-facing progress belongs in typed job or app events, not log parsing.

Logs go to `app-YYYY-MM-DD.log` (one file per local day) through a bounded non-blocking queue that drops lines if full rather than blocking callers. `TRACE` events are skipped. `LineLayer` formats each event onto one line, runs `sanitize_message` to escape newlines, strip request/response bodies, and mask bearer tokens and secret fields (`api_key`, `token`, `authorization`, `x-api-key`, etc.), and appends the span path. `LogSink` lets the frontend write into the same file and mirrors lines to a live observer.

`LogDirectory` serves the viewer: listing `.log` files, reading/paging, plain or regex search, finding related lines by UUID or nearby component messages, and deleting/clearing files.

`Sensitive<T>` and `UserContent<T>` print `[REDACTED]` in both `Debug` and `Display`. `CorrelationContext` opens a `lettuce.operation` span carrying IDs only. `install_panic_reports` writes a timestamped `panic-*.log` with a forced backtrace on panic.
