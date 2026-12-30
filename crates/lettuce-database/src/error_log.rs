use std::sync::Once;

use rusqlite::ffi;

const MAX_MESSAGE_CHARS: usize = 600;

/// Sends SQLite's own error log to `tracing`: the failed constraint or
/// trigger message with its statement, without bound values. It has to run
/// before the process opens its first database.
pub fn log_sqlite_errors() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // SAFETY: called once, before any other SQLite call, and `record`
        // makes no SQLite calls and is thread-safe.
        if let Err(error) = unsafe { rusqlite::trace::config_log(Some(record)) } {
            tracing::warn!(%error, "SQLite errors will not be logged");
        }
    });
}

fn record(code: std::ffi::c_int, message: &str) {
    let message = shortened(message);
    match code & 0xff {
        ffi::SQLITE_NOTICE => tracing::info!(code, detail = message, "SQLite notice"),
        ffi::SQLITE_WARNING | ffi::SQLITE_SCHEMA => {
            tracing::debug!(code, detail = message, "SQLite warning");
        }
        _ => tracing::warn!(code, detail = message, "SQLite error"),
    }
}

fn shortened(message: &str) -> &str {
    message
        .char_indices()
        .nth(MAX_MESSAGE_CHARS)
        .map_or(message, |(end, _)| &message[..end])
}

#[cfg(test)]
mod tests {
    use super::{MAX_MESSAGE_CHARS, shortened};

    #[test]
    fn long_statements_are_cut_on_a_character() {
        assert_eq!(shortened("short"), "short");
        let long = "é".repeat(MAX_MESSAGE_CHARS + 5);
        assert_eq!(shortened(&long).chars().count(), MAX_MESSAGE_CHARS);
    }
}
