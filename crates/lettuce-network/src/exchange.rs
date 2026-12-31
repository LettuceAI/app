use std::{
    fmt,
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use reqwest::{Method, RequestBuilder};

const MAX_RECORDED_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECORDED_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

tokio::task_local! {
    static RECORDER: Arc<ExchangeRecorder>;
}

/// Runs `future` with every POST it sends through a `JsonClient` recorded,
/// each retry on its own. Tasks it spawns are not covered.
pub async fn record_exchanges<F: Future>(recorder: Arc<ExchangeRecorder>, future: F) -> F::Output {
    RECORDER.scope(recorder, future).await
}

#[derive(Clone, Default)]
pub struct RecordedBody {
    bytes: Vec<u8>,
    pub truncated: bool,
}

impl RecordedBody {
    fn append(&mut self, bytes: &[u8], limit: usize) {
        let room = limit.saturating_sub(self.bytes.len());
        self.truncated |= bytes.len() > room;
        self.bytes
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// One HTTP request and what came back. Headers and the URL's query are left
/// out, since either can carry a key.
#[derive(Clone)]
pub struct HttpExchange {
    started: Instant,
    pub url: String,
    pub request: RecordedBody,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub request_id: Option<String>,
    pub response: RecordedBody,
    pub elapsed_ms: u128,
    pub error: Option<&'static str>,
}

impl fmt::Debug for RecordedBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordedBody")
            .field("bytes", &self.bytes.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl fmt::Debug for HttpExchange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpExchange")
            .field("status", &self.status)
            .field("request", &self.request)
            .field("response", &self.response)
            .field("elapsed_ms", &self.elapsed_ms)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub struct ExchangeRecorder(Mutex<Vec<HttpExchange>>);

impl fmt::Debug for ExchangeRecorder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ExchangeRecorder([REDACTED])")
    }
}

impl ExchangeRecorder {
    #[must_use]
    pub fn exchanges(&self) -> Vec<HttpExchange> {
        self.entries().clone()
    }

    #[must_use]
    pub fn recorded_bytes(&self) -> usize {
        self.entries()
            .iter()
            .map(|exchange| exchange.request.bytes.len() + exchange.response.bytes.len())
            .sum()
    }

    fn entries(&self) -> MutexGuard<'_, Vec<HttpExchange>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct ActiveExchange {
    recorder: Arc<ExchangeRecorder>,
    index: usize,
}

impl ActiveExchange {
    pub(crate) fn begin(request: &RequestBuilder) -> Option<Self> {
        let recorder = RECORDER.try_with(Arc::clone).ok()?;
        let request = request.try_clone()?.build().ok()?;
        if request.method() != Method::POST {
            return None;
        }
        let mut url = request.url().clone();
        url.set_query(None);
        let mut body = RecordedBody::default();
        if let Some(bytes) = request.body().and_then(reqwest::Body::as_bytes) {
            body.append(bytes, MAX_RECORDED_REQUEST_BYTES);
        }
        let mut entries = recorder.entries();
        let index = entries.len();
        entries.push(HttpExchange {
            started: Instant::now(),
            url: url.into(),
            request: body,
            status: None,
            content_type: None,
            request_id: None,
            response: RecordedBody::default(),
            elapsed_ms: 0,
            error: None,
        });
        drop(entries);
        Some(Self { recorder, index })
    }

    pub(crate) fn answered(&self, response: &reqwest::Response) {
        self.update(|exchange| {
            exchange.status = Some(response.status().as_u16());
            exchange.content_type = super::bounded_header(response, "content-type");
            exchange.request_id = super::bounded_header(response, "x-request-id")
                .or_else(|| super::bounded_header(response, "request-id"))
                .or_else(|| super::bounded_header(response, "x-generation-id"));
        });
    }

    pub(crate) fn received(&self, bytes: &[u8]) {
        self.update(|exchange| {
            exchange.response.append(bytes, MAX_RECORDED_RESPONSE_BYTES);
        });
    }

    pub(crate) fn failed(&self, reason: &'static str) {
        self.update(|exchange| exchange.error = Some(reason));
    }

    fn update(&self, change: impl FnOnce(&mut HttpExchange)) {
        if let Some(exchange) = self.recorder.entries().get_mut(self.index) {
            change(exchange);
            exchange.elapsed_ms = exchange.started.elapsed().as_millis();
        }
    }
}
