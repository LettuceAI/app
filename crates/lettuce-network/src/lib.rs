//! Small, policy-bound HTTP transports used by the modular application.

#![deny(unsafe_op_in_unsafe_fn)]

mod exchange;

use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, RwLock, Weak},
    time::{Duration, Instant},
};

use exchange::ActiveExchange;
pub use exchange::{ExchangeRecorder, HttpExchange, RecordedBody, record_exchanges};
use lettuce_settings::{HeaderName, SecretValue};
use reqwest::{Url, header, redirect};
use tokio::time::sleep;

/// Chat request bodies inline base64 image and audio attachments, so they
/// share the bulk bound.
pub const MAX_REQUEST_BYTES: usize = MAX_BULK_REQUEST_BYTES;
const MAX_RESPONSE_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;
const MAX_BULK_REQUEST_BYTES: usize = lettuce_types::limits::MAX_DOCUMENT_BYTES;
const MAX_BULK_RESPONSE_BYTES: usize = 512 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 256;
const MAX_ENDPOINT_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const GENERATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole budget of a catalog read (`RequestTimeout::Browse`).
pub const BROWSE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const REFERER_HEADER: &str = "https://github.com/LettuceAI/";
const TITLE_HEADER: &str = "LettuceAI";
const ARTIFACT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const ARTIFACT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ARTIFACT_REDIRECTS: usize = 5;
const MAX_JSON_REDIRECTS: usize = 10;

/// A one-shot credential for a JSON POST. It is consumed by the request and
/// is never installed as a client default.
pub enum JsonAuth {
    Bearer(SecretValue),
    Header {
        name: HeaderName,
        value: SecretValue,
    },
    Query {
        name: String,
        value: SecretValue,
    },
    None,
}

impl fmt::Debug for JsonAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JsonAuth([REDACTED])")
    }
}

/// An already validated provider-specific secret header.
pub struct JsonSecretHeader {
    pub name: HeaderName,
    pub value: SecretValue,
}

/// A small set of static, non-secret headers supplied for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonStaticHeader {
    pub name: &'static str,
    pub value: &'static str,
}

/// A non-secret provider-owned query value. Secret query authentication stays
/// in `JsonAuth::Query` so credentials cannot enter reusable URL strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonQueryParameter<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

impl fmt::Debug for JsonSecretHeader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonSecretHeader")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

/// The bounded result of a single HTTP request. Error responses are returned
/// here so provider adapters can classify them without losing the bounded body.
pub struct JsonResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub request_id: Option<String>,
    pub retry_after: Option<String>,
    pub content_type: Option<String>,
}

/// Bounded ownership of an HTTP response body. Dropping this value closes the
/// request; callers pull one transport chunk at a time so backpressure reaches
/// the socket instead of an unbounded task or channel.
pub struct JsonResponseStream {
    response: reqwest::Response,
    pub status: u16,
    pub request_id: Option<String>,
    pub retry_after: Option<String>,
    received_bytes: usize,
    error_body_limit: usize,
    idle_timeout: Duration,
    terminal: Option<Result<(), JsonClientError>>,
    exchange: Option<ActiveExchange>,
}

impl fmt::Debug for JsonResponseStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonResponseStream")
            .field("status", &self.status)
            .field("request_id", &"[REDACTED]")
            .field("retry_after", &"[REDACTED]")
            .field("received_bytes", &self.received_bytes)
            .finish()
    }
}

impl JsonResponseStream {
    /// Reads the next response chunk with an idle timeout. The total size of
    /// a streamed body is not bounded. `None` is a clean end of stream.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, JsonClientError> {
        if let Some(terminal) = self.terminal {
            return terminal.map(|()| None);
        }
        let chunk = match tokio::time::timeout(self.idle_timeout, self.response.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(error)) => {
                let (io_kind, io_code, cause_depth) = io_failure(&error);
                tracing::warn!(
                    status = self.status,
                    received_bytes = self.received_bytes,
                    http_version = ?self.response.version(),
                    timeout = error.is_timeout(),
                    connect = error.is_connect(),
                    body = error.is_body(),
                    decode = error.is_decode(),
                    io_kind = ?io_kind,
                    io_code = ?io_code,
                    cause_depth,
                    reason = "chunk_read_failed",
                    "HTTP response stream read failed",
                );
                if let Some(exchange) = &self.exchange {
                    exchange.failed("response stream read failed");
                }
                self.terminal = Some(Err(JsonClientError::Transport {
                    reason: "response stream read failed",
                }));
                return Err(JsonClientError::Transport {
                    reason: "response stream read failed",
                });
            }
            Err(_) => {
                tracing::warn!(
                    status = self.status,
                    received_bytes = self.received_bytes,
                    idle_timeout_ms = self.idle_timeout.as_millis(),
                    reason = "idle_timeout",
                    "HTTP response stream read failed",
                );
                if let Some(exchange) = &self.exchange {
                    exchange.failed("response stream read failed");
                }
                self.terminal = Some(Err(JsonClientError::Transport {
                    reason: "response stream read failed",
                }));
                return Err(JsonClientError::Transport {
                    reason: "response stream read failed",
                });
            }
        };
        let Some(chunk) = chunk else {
            self.terminal = Some(Ok(()));
            return Ok(None);
        };
        let Some(received_bytes) = self.received_bytes.checked_add(chunk.len()) else {
            self.terminal = Some(Err(JsonClientError::ResponseTooLarge));
            return Err(JsonClientError::ResponseTooLarge);
        };
        self.received_bytes = received_bytes;
        if let Some(exchange) = &self.exchange {
            exchange.received(&chunk);
        }
        Ok(Some(chunk.to_vec()))
    }

    /// Buffers the rest of a non-success body, bounded by the client's
    /// buffered response limit.
    pub async fn read_error_body(&mut self) -> Result<Vec<u8>, JsonClientError> {
        if self
            .response
            .content_length()
            .is_some_and(|length| length > self.error_body_limit as u64)
        {
            return Err(JsonClientError::ResponseTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            if body.len().saturating_add(chunk.len()) > self.error_body_limit {
                return Err(JsonClientError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn io_failure(
    error: &(dyn std::error::Error + 'static),
) -> (Option<std::io::ErrorKind>, Option<i32>, usize) {
    let mut io_kind = None;
    let mut io_code = None;
    let mut cause_depth = 0;
    let mut source = Some(error);
    while let Some(cause) = source {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            io_kind = Some(error.kind());
            io_code = error.raw_os_error();
        }
        source = cause.source();
        if source.is_some() {
            cause_depth += 1;
        }
    }
    (io_kind, io_code, cause_depth)
}

impl fmt::Debug for JsonResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonResponse")
            .field("status", &self.status)
            .field("body", &"[REDACTED]")
            .field("request_id", &"[REDACTED]")
            .field("retry_after", &"[REDACTED]")
            .field("content_type", &self.content_type)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum JsonClientError {
    #[error("HTTP client configuration failed: {reason}")]
    ClientConfiguration { reason: &'static str },
    #[error("request URL is invalid: {reason}")]
    InvalidUrl { reason: &'static str },
    #[error("request is invalid: {reason}")]
    InvalidRequest { reason: &'static str },
    #[error("request body is too large")]
    RequestTooLarge,
    #[error("response body is too large")]
    ResponseTooLarge,
    #[error("HTTP transport failed: {reason}")]
    Transport { reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactDownloadError {
    #[error("artifact request is invalid: {reason}")]
    InvalidRequest { reason: &'static str },
    #[error("artifact response is invalid: {reason}")]
    InvalidResponse { reason: &'static str },
    #[error("artifact transport failed: {reason}")]
    Transport { reason: &'static str },
    /// No response or no bytes arrived within the stall timeout.
    #[error("artifact download stalled and timed out")]
    TimedOut,
    /// The server answered with a status other than 200 or 206;
    /// `signed_in` says whether a token went with the request.
    #[error("artifact request was refused with status {status}")]
    Refused { status: u16, signed_in: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactProbeError {
    #[error(transparent)]
    Download(#[from] ArtifactDownloadError),
    #[error("artifact request was refused with status {0}")]
    Refused(u16),
}

#[derive(Clone)]
pub struct ArtifactDownloadClient {
    client: reqwest::Client,
    hugging_face_token: Option<(std::sync::Arc<SecretValue>, Url)>,
    civitai_token: Option<std::sync::Arc<SecretValue>>,
}

impl fmt::Debug for ArtifactDownloadClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ArtifactDownloadClient")
    }
}

pub struct ArtifactDownloadStream {
    response: reqwest::Response,
    start: u64,
    expected_size: u64,
    received: u64,
}

impl fmt::Debug for ArtifactDownloadStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArtifactDownloadStream")
            .field("start", &self.start)
            .field("expected_size", &self.expected_size)
            .field("received", &self.received)
            .finish()
    }
}

impl ArtifactDownloadClient {
    pub fn new() -> Result<Self, ArtifactDownloadError> {
        Self::with_tls(&TlsPolicy::default())
    }

    pub fn with_tls(policy: &TlsPolicy) -> Result<Self, ArtifactDownloadError> {
        let redirect = redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_ARTIFACT_REDIRECTS
                || attempt.url().scheme() != "https"
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        });
        let roots = trusted_roots(policy).map_err(|error| {
            tracing::warn!(%error, "trusted root certificates could not be loaded");
            ArtifactDownloadError::Transport {
                reason: "trusted root certificates could not be loaded",
            }
        })?;
        let mut builder = reqwest::Client::builder()
            .redirect(redirect)
            .referer(false)
            .connect_timeout(ARTIFACT_CONNECT_TIMEOUT);
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        let client = builder.build().map_err(|error| {
            tracing::warn!(%error, "artifact http client could not be built");
            ArtifactDownloadError::Transport {
                reason: "artifact http client could not be built",
            }
        })?;
        Ok(Self {
            client,
            hugging_face_token: None,
            civitai_token: None,
        })
    }

    pub async fn download_avatar(
        policy: &TlsPolicy,
        url: &str,
        max_bytes: u64,
        deadline: Duration,
    ) -> Result<Vec<u8>, ArtifactDownloadError> {
        let url = Url::parse(url).map_err(|error| {
            tracing::warn!(%error, "artifact url could not be parsed");
            ArtifactDownloadError::InvalidRequest {
                reason: "artifact url could not be parsed",
            }
        })?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || max_bytes == 0
        {
            return Err(ArtifactDownloadError::InvalidRequest {
                reason: "artifact url is not http or https, lacks a host, has credentials or a fragment, or the size limit is zero",
            });
        }
        let deadline = tokio::time::Instant::now() + deadline;
        let mut builder = reqwest::Client::builder()
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= MAX_ARTIFACT_REDIRECTS
                    || !matches!(attempt.url().scheme(), "http" | "https")
                    || !attempt.url().username().is_empty()
                    || attempt.url().password().is_some()
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .referer(false)
            .connect_timeout(ARTIFACT_CONNECT_TIMEOUT);
        for root in trusted_roots(policy).map_err(|error| {
            tracing::warn!(%error, "trusted root certificates could not be loaded");
            ArtifactDownloadError::Transport {
                reason: "trusted root certificates could not be loaded",
            }
        })? {
            builder = builder.add_root_certificate(root);
        }
        let client = builder.build().map_err(|error| {
            tracing::warn!(%error, "artifact http client could not be built");
            ArtifactDownloadError::Transport {
                reason: "artifact http client could not be built",
            }
        })?;
        let mut response = tokio::time::timeout_at(
            deadline.min(tokio::time::Instant::now() + ARTIFACT_IDLE_TIMEOUT),
            client.get(url).send(),
        )
        .await
        .map_err(|_| ArtifactDownloadError::TimedOut)?
        .map_err(|error| {
            let error = error.without_url();
            tracing::warn!(?error, "artifact request could not be sent");
            ArtifactDownloadError::Transport {
                reason: "artifact request could not be sent",
            }
        })?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(ArtifactDownloadError::Refused {
                status: response.status().as_u16(),
                signed_in: false,
            });
        }
        if response
            .content_length()
            .is_some_and(|size| size > max_bytes)
        {
            return Err(ArtifactDownloadError::InvalidResponse {
                reason: "declared artifact size exceeds the limit",
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = tokio::time::timeout_at(
            deadline.min(tokio::time::Instant::now() + ARTIFACT_IDLE_TIMEOUT),
            response.chunk(),
        )
        .await
        .map_err(|_| ArtifactDownloadError::TimedOut)?
        .map_err(|error| {
            let error = error.without_url();
            tracing::warn!(?error, "artifact body stream read failed");
            ArtifactDownloadError::Transport {
                reason: "artifact body stream read failed",
            }
        })? {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(ArtifactDownloadError::InvalidResponse {
                    reason: "artifact body exceeds the size limit",
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Signs Hugging Face downloads in with `token`, for gated repositories.
    /// The token is only sent to URLs of `endpoint`'s origin.
    pub fn with_hugging_face_token(
        mut self,
        token: SecretValue,
        endpoint: &str,
    ) -> Result<Self, ArtifactDownloadError> {
        let origin = https_url(endpoint)?;
        self.hugging_face_token = Some((std::sync::Arc::new(token), origin));
        Ok(self)
    }

    /// Signs downloads from civitai.com in with `token`; it is not sent on to
    /// the host a redirect leads to.
    #[must_use]
    pub fn with_civitai_token(mut self, token: SecretValue) -> Self {
        self.civitai_token = Some(std::sync::Arc::new(token));
        self
    }

    fn civitai_token_for(&self, url: &Url) -> Option<std::sync::Arc<SecretValue>> {
        url.host_str()
            .filter(|host| *host == "civitai.com" || host.ends_with(".civitai.com"))
            .and(self.civitai_token.clone())
    }

    /// The size of an HTTPS artifact, from a one-byte ranged request; a
    /// refusal carries the HTTP status.
    pub async fn probe_https_size(&self, url: &str) -> Result<u64, ArtifactProbeError> {
        let url = Url::parse(url).map_err(|error| {
            tracing::warn!(%error, "artifact probe url could not be parsed");
            ArtifactDownloadError::InvalidRequest {
                reason: "artifact probe url could not be parsed",
            }
        })?;
        if url.scheme() != "https"
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(ArtifactDownloadError::InvalidRequest { reason: "artifact probe url is not http or https, lacks a host, has credentials or a fragment" }.into());
        }
        let token = self.civitai_token_for(&url);
        let mut request = self.client.get(url).header(header::RANGE, "bytes=0-0");
        if let Some(token) = token.as_deref() {
            request = request.header(header::AUTHORIZATION, Self::bearer(token)?);
        }
        let response = tokio::time::timeout(ARTIFACT_IDLE_TIMEOUT, request.send())
            .await
            .map_err(|_| ArtifactDownloadError::TimedOut)?
            .map_err(|error| {
                let error = error.without_url();
                tracing::warn!(?error, "artifact probe request could not be sent");
                ArtifactDownloadError::Transport {
                    reason: "artifact probe request could not be sent",
                }
            })?;
        match response.status().as_u16() {
            206 => response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.rsplit_once('/'))
                .and_then(|(_, total)| total.parse::<u64>().ok())
                .filter(|total| *total > 0)
                .ok_or(
                    ArtifactDownloadError::InvalidResponse {
                        reason: "content range total is missing or not a positive number",
                    }
                    .into(),
                ),
            200 => response
                .content_length()
                .filter(|length| *length > 0)
                .ok_or(
                    ArtifactDownloadError::InvalidResponse {
                        reason: "content length is missing or zero",
                    }
                    .into(),
                ),
            status => Err(ArtifactProbeError::Refused(status)),
        }
    }

    fn bearer(token: &SecretValue) -> Result<header::HeaderValue, ArtifactDownloadError> {
        let mut value = token
            .with(|token| header::HeaderValue::from_str(&format!("Bearer {token}")))
            .map_err(|_| ArtifactDownloadError::InvalidRequest {
                reason: "bearer token is not a valid header value",
            })?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Opens a Hugging Face file at `url`, signed in with the Hugging Face
    /// token when one is set.
    pub async fn open_hugging_face(
        &self,
        url: &str,
        offset: u64,
        expected_size: u64,
    ) -> Result<ArtifactDownloadStream, ArtifactDownloadError> {
        if expected_size == 0 || offset > expected_size {
            return Err(ArtifactDownloadError::InvalidRequest {
                reason: "expected size is zero or the offset is past the expected size",
            });
        }
        let url = https_url(url)?;
        let token = self
            .hugging_face_token
            .as_ref()
            .filter(|(_, origin)| same_origin(&url, origin))
            .map(|(token, _)| std::sync::Arc::clone(token));
        self.open(url, offset, expected_size, token.as_deref())
            .await
    }

    /// Up to `length` leading bytes of the Hugging Face file at `url`, signed
    /// in with `token` when one is given and `url` has `endpoint`'s origin;
    /// the token is not sent on to another host a redirect leads to.
    pub async fn read_hugging_face_prefix(
        &self,
        url: &str,
        endpoint: &str,
        length: u64,
        token: Option<&SecretValue>,
    ) -> Result<Vec<u8>, ArtifactDownloadError> {
        self.read_hugging_face_range(url, endpoint, (0, length), None, token)
            .await
    }

    pub async fn read_hugging_face_range(
        &self,
        url: &str,
        endpoint: &str,
        range: (u64, u64),
        expected_size: Option<u64>,
        token: Option<&SecretValue>,
    ) -> Result<Vec<u8>, ArtifactDownloadError> {
        self.read_hugging_face_range_url(https_url(url)?, endpoint, range, expected_size, token)
            .await
    }

    async fn read_hugging_face_range_url(
        &self,
        url: Url,
        endpoint: &str,
        range: (u64, u64),
        expected_size: Option<u64>,
        token: Option<&SecretValue>,
    ) -> Result<Vec<u8>, ArtifactDownloadError> {
        let (offset, length) = range;
        let end = offset
            .checked_add(length)
            .and_then(|end| end.checked_sub(1))
            .ok_or(ArtifactDownloadError::InvalidRequest {
                reason: "range end overflows",
            })?;
        if length == 0 {
            return Err(ArtifactDownloadError::InvalidRequest {
                reason: "range length is zero",
            });
        }
        let limit = usize::try_from(length).map_err(|_| ArtifactDownloadError::InvalidRequest {
            reason: "range length exceeds the platform size",
        })?;
        let token =
            token.filter(|_| https_url(endpoint).is_ok_and(|origin| same_origin(&url, &origin)));
        let mut request = self
            .client
            .get(url)
            .header(header::USER_AGENT, "LettuceAI/1.0")
            .header(header::RANGE, format!("bytes={offset}-{end}"));
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, Self::bearer(token)?);
        }
        let mut response = tokio::time::timeout(ARTIFACT_IDLE_TIMEOUT, request.send())
            .await
            .map_err(|_| ArtifactDownloadError::TimedOut)?
            .map_err(|error| {
                let error = error.without_url();
                tracing::warn!(?error, "range request could not be sent");
                ArtifactDownloadError::Transport {
                    reason: "range request could not be sent",
                }
            })?;
        if !response.status().is_success() {
            return Err(ArtifactDownloadError::InvalidResponse {
                reason: "range request did not return a success status",
            });
        }
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let raw = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or(ArtifactDownloadError::InvalidResponse {
                    reason: "content range header is missing or not text",
                })?;
            let (extent, total) = raw
                .strip_prefix("bytes ")
                .and_then(|raw| raw.split_once('/'))
                .ok_or(ArtifactDownloadError::InvalidResponse {
                    reason: "content range header is not in bytes start-end/total form",
                })?;
            let (start, last) =
                extent
                    .split_once('-')
                    .ok_or(ArtifactDownloadError::InvalidResponse {
                        reason: "content range extent has no start-end separator",
                    })?;
            let start =
                start
                    .parse::<u64>()
                    .map_err(|_| ArtifactDownloadError::InvalidResponse {
                        reason: "content range start is not a number",
                    })?;
            let last = last
                .parse::<u64>()
                .map_err(|_| ArtifactDownloadError::InvalidResponse {
                    reason: "content range end is not a number",
                })?;
            let total =
                total
                    .parse::<u64>()
                    .map_err(|_| ArtifactDownloadError::InvalidResponse {
                        reason: "content range total is not a number",
                    })?;
            if start != offset
                || last != end.min(total.saturating_sub(1))
                || last < start
                || expected_size.is_some_and(|expected| expected != total)
            {
                return Err(ArtifactDownloadError::InvalidResponse {
                    reason: "content range does not match the requested offset or expected size",
                });
            }
        } else if offset != 0 {
            return Err(ArtifactDownloadError::InvalidResponse {
                reason: "server ignored the resume offset",
            });
        }
        let mut bytes = Vec::with_capacity(limit.min(1 << 20));
        while bytes.len() < limit {
            let chunk = tokio::time::timeout(ARTIFACT_IDLE_TIMEOUT, response.chunk())
                .await
                .map_err(|_| ArtifactDownloadError::TimedOut)?
                .map_err(|error| {
                    let error = error.without_url();
                    tracing::warn!(?error, "range body read failed");
                    ArtifactDownloadError::Transport {
                        reason: "range body read failed",
                    }
                })?;
            let Some(chunk) = chunk else {
                break;
            };
            let take = chunk.len().min(limit - bytes.len());
            bytes.extend_from_slice(&chunk[..take]);
        }
        Ok(bytes)
    }

    /// Opens a pinned HTTPS artifact, such as a GitHub release asset, whose
    /// size is known; redirects stay on HTTPS.
    pub async fn open_https(
        &self,
        url: &str,
        offset: u64,
        expected_size: u64,
    ) -> Result<ArtifactDownloadStream, ArtifactDownloadError> {
        let url = Url::parse(url).map_err(|error| {
            tracing::warn!(%error, "artifact url could not be parsed");
            ArtifactDownloadError::InvalidRequest {
                reason: "artifact url could not be parsed",
            }
        })?;
        if url.scheme() != "https"
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || expected_size == 0
            || offset > expected_size
        {
            return Err(ArtifactDownloadError::InvalidRequest {
                reason: "artifact url is not https, lacks a host, has credentials or a fragment, or the size or offset is out of range",
            });
        }
        let token = self.civitai_token_for(&url);
        self.open(url, offset, expected_size, token.as_deref())
            .await
    }

    async fn open(
        &self,
        url: Url,
        offset: u64,
        expected_size: u64,
        token: Option<&SecretValue>,
    ) -> Result<ArtifactDownloadStream, ArtifactDownloadError> {
        let mut request = self.client.get(url);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, Self::bearer(token)?);
        }
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let started = Instant::now();
        let response = tokio::time::timeout(ARTIFACT_IDLE_TIMEOUT, request.send())
            .await
            .map_err(|_| ArtifactDownloadError::TimedOut)?
            .map_err(|error| {
                let error = error.without_url();
                tracing::warn!(?error, "artifact request could not be sent");
                ArtifactDownloadError::Transport {
                    reason: "artifact request could not be sent",
                }
            })?;
        log_response(&response, started);
        let status = response.status().as_u16();
        let start = if status == 206 {
            parse_content_range(response.headers(), expected_size)?
        } else if status == 200 {
            0
        } else {
            return Err(ArtifactDownloadError::Refused {
                status,
                signed_in: token.is_some(),
            });
        };
        let remaining =
            expected_size
                .checked_sub(start)
                .ok_or(ArtifactDownloadError::InvalidResponse {
                    reason: "resume offset is past the expected size",
                })?;
        if response
            .content_length()
            .is_some_and(|length| length > remaining)
        {
            return Err(ArtifactDownloadError::InvalidResponse {
                reason: "declared content length exceeds the remaining size",
            });
        }
        Ok(ArtifactDownloadStream {
            response,
            start,
            expected_size,
            received: 0,
        })
    }
}

impl ArtifactDownloadStream {
    #[must_use]
    pub const fn start(&self) -> u64 {
        self.start
    }

    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArtifactDownloadError> {
        let chunk = tokio::time::timeout(ARTIFACT_IDLE_TIMEOUT, self.response.chunk())
            .await
            .map_err(|_| ArtifactDownloadError::TimedOut)?
            .map_err(|error| {
                let error = error.without_url();
                tracing::warn!(?error, "artifact body chunk read failed");
                ArtifactDownloadError::Transport {
                    reason: "artifact body chunk read failed",
                }
            })?;
        let Some(chunk) = chunk else {
            return Ok(None);
        };
        self.received = self
            .received
            .checked_add(u64::try_from(chunk.len()).map_err(|_| {
                ArtifactDownloadError::InvalidResponse {
                    reason: "chunk length exceeds the u64 range",
                }
            })?)
            .ok_or(ArtifactDownloadError::InvalidResponse {
                reason: "received byte count overflowed",
            })?;
        if self.start.saturating_add(self.received) > self.expected_size {
            return Err(ArtifactDownloadError::InvalidResponse {
                reason: "received bytes exceed the expected size",
            });
        }
        Ok(Some(chunk.to_vec()))
    }
}

fn https_url(value: &str) -> Result<Url, ArtifactDownloadError> {
    Url::parse(value)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
        .ok_or(ArtifactDownloadError::InvalidRequest {
            reason: "url is not https, lacks a host, or has credentials or a fragment",
        })
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn parse_content_range(
    headers: &header::HeaderMap,
    expected_size: u64,
) -> Result<u64, ArtifactDownloadError> {
    let value = headers
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .ok_or(ArtifactDownloadError::InvalidResponse {
            reason: "content range header is missing or not text",
        })?;
    let range = value
        .strip_prefix("bytes ")
        .ok_or(ArtifactDownloadError::InvalidResponse {
            reason: "content range header does not start with bytes",
        })?;
    let (bounds, total) = range
        .split_once('/')
        .ok_or(ArtifactDownloadError::InvalidResponse {
            reason: "content range has no total separator",
        })?;
    let (start, end) = bounds
        .split_once('-')
        .ok_or(ArtifactDownloadError::InvalidResponse {
            reason: "content range bounds have no start-end separator",
        })?;
    let start = start
        .parse::<u64>()
        .map_err(|_| ArtifactDownloadError::InvalidResponse {
            reason: "content range start is not a number",
        })?;
    let end = end
        .parse::<u64>()
        .map_err(|_| ArtifactDownloadError::InvalidResponse {
            reason: "content range end is not a number",
        })?;
    let total = total
        .parse::<u64>()
        .map_err(|_| ArtifactDownloadError::InvalidResponse {
            reason: "content range total is not a number",
        })?;
    if total != expected_size || start > end || end >= total {
        return Err(ArtifactDownloadError::InvalidResponse {
            reason: "content range does not match the expected size",
        });
    }
    Ok(start)
}

/// Extra PEM roots the user trusts (`appState.trustedCertificates`).
/// Invalid entries are skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsPolicy {
    pub trusted_roots_pem: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTimeout {
    /// 30-minute generation budget.
    Generation,
    /// 30-minute budget for a non-repeatable external operation, sent once.
    GenerationOnce,
    /// 10-second key-verification probe.
    Probe,
    /// A long streamed transfer such as a model pull: sent once, with no
    /// practical total deadline; only the stream's idle timeout applies.
    Transfer,
    /// 30-second catalog read (a model hub page, a hardware probe), sent
    /// once.
    Browse,
}

/// Per-request transport choices owned by the caller's provider policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestPolicy {
    pub timeout: RequestTimeout,
    /// Skips certificate validation. Callers must only set this from an
    /// explicit per-account opt-in, never from a provider default.
    pub allow_invalid_tls: bool,
}

impl RequestPolicy {
    pub const GENERATION: Self = Self {
        timeout: RequestTimeout::Generation,
        allow_invalid_tls: false,
    };
    pub const GENERATION_ONCE: Self = Self {
        timeout: RequestTimeout::GenerationOnce,
        allow_invalid_tls: false,
    };
    pub const PROBE: Self = Self {
        timeout: RequestTimeout::Probe,
        allow_invalid_tls: false,
    };
    pub const BROWSE: Self = Self {
        timeout: RequestTimeout::Browse,
        allow_invalid_tls: false,
    };
}

/// A concrete, purpose-scoped buffered JSON client (POST and GET).
struct JsonTlsClients {
    strict: reqwest::Client,
    insecure: reqwest::Client,
    strict_once: reqwest::Client,
    insecure_once: reqwest::Client,
}

#[derive(Clone)]
pub struct JsonClient {
    tls: Arc<RwLock<JsonTlsClients>>,
    max_response_bytes: usize,
}

impl fmt::Debug for JsonClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JsonClient")
    }
}

pub struct WeakJsonClient {
    tls: Weak<RwLock<JsonTlsClients>>,
    max_response_bytes: usize,
}
impl fmt::Debug for WeakJsonClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WeakJsonClient")
    }
}
impl WeakJsonClient {
    pub fn upgrade(&self) -> Option<JsonClient> {
        self.tls.upgrade().map(|tls| JsonClient {
            tls,
            max_response_bytes: self.max_response_bytes,
        })
    }
}

impl JsonClient {
    pub fn downgrade(&self) -> WeakJsonClient {
        WeakJsonClient {
            tls: Arc::downgrade(&self.tls),
            max_response_bytes: self.max_response_bytes,
        }
    }
    pub fn new() -> Result<Self, JsonClientError> {
        Self::with_tls(&TlsPolicy::default())
    }

    pub fn with_tls(policy: &TlsPolicy) -> Result<Self, JsonClientError> {
        Ok(Self {
            tls: Arc::new(RwLock::new(Self::build_tls(policy)?)),
            max_response_bytes: MAX_RESPONSE_BYTES,
        })
    }

    fn build_tls(policy: &TlsPolicy) -> Result<JsonTlsClients, JsonClientError> {
        let roots = trusted_roots(policy)?;
        Ok(JsonTlsClients {
            strict: build_client(&roots, false)?,
            insecure: build_client(&roots, true)?,
            strict_once: build_client_with_redirects(&roots, false, redirect::Policy::none())?,
            insecure_once: build_client_with_redirects(&roots, true, redirect::Policy::none())?,
        })
    }

    pub fn reload_tls(&self, policy: &TlsPolicy) -> Result<(), JsonClientError> {
        let clients = Self::build_tls(policy)?;
        *self
            .tls
            .write()
            .map_err(|_| JsonClientError::ClientConfiguration {
                reason: "http client lock is poisoned",
            })? = clients;
        Ok(())
    }

    /// Raises (or lowers) the buffered response cap from its 8 MiB default,
    /// for callers whose responses carry media. Streamed responses are not
    /// capped.
    #[must_use]
    pub const fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    fn client(&self, policy: RequestPolicy) -> Result<reqwest::Client, JsonClientError> {
        let clients = self
            .tls
            .read()
            .map_err(|_| JsonClientError::ClientConfiguration {
                reason: "http client lock is poisoned",
            })?;
        Ok(if policy.timeout == RequestTimeout::GenerationOnce {
            if policy.allow_invalid_tls {
                clients.insecure_once.clone()
            } else {
                clients.strict_once.clone()
            }
        } else if policy.allow_invalid_tls {
            clients.insecure.clone()
        } else {
            clients.strict.clone()
        })
    }

    /// Sends one logical GET and buffers the JSON (or error) body.
    pub async fn get_json(
        &self,
        endpoint: &str,
        path: &str,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        self.get_json_with_query(
            endpoint,
            path,
            &[],
            static_headers,
            auth,
            secret_headers,
            policy,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn get_json_with_query(
        &self,
        endpoint: &str,
        path: &str,
        query: &[JsonQueryParameter<'_>],
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        let mut url = build_url(endpoint, path)?;
        validate_query(query)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|entry| (entry.name, entry.value)));
        }
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self.client(policy)?.get(url).timeout(timeout_for(policy));
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        self.send_with_headers(request, secret_headers, retries_for(policy))
            .await
    }

    /// Sends one logical request. Server errors, rate limits with a short
    /// `Retry-After`, timeouts, and connection failures are retried a bounded
    /// number of times with backoff. Dropping the returned future is the only
    /// cancellation mechanism; no detached task is created here.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_json(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        self.post_json_with_query(
            endpoint,
            path,
            &[],
            body,
            static_headers,
            auth,
            secret_headers,
            policy,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_json_with_query(
        &self,
        endpoint: &str,
        path: &str,
        query: &[JsonQueryParameter<'_>],
        body: Vec<u8>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        if body.len() > MAX_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let mut url = build_url(endpoint, path)?;
        validate_query(query)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|entry| (entry.name, entry.value)));
        }
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self
            .client(policy)?
            .post(url)
            .timeout(timeout_for(policy))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        self.send_with_headers(request, secret_headers, retries_for(policy))
            .await
    }

    /// Sends a JSON DELETE with a body, as some local servers expect; it is
    /// never retried, since a lost response may hide a completed delete.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn delete_json(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        if body.len() > MAX_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let url = build_url(endpoint, path)?;
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self
            .client(policy)?
            .delete(url)
            .timeout(timeout_for(policy))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        self.send_with_headers(request, secret_headers, 0).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_multipart(
        &self,
        endpoint: &str,
        path: &str,
        fields: Vec<MultipartField>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponse, JsonClientError> {
        let size = fields
            .iter()
            .map(|field| match field {
                MultipartField::Text { value, .. } => value.len(),
                MultipartField::File { bytes, .. } => bytes.len(),
            })
            .sum::<usize>();
        if size > MAX_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let url = build_url(endpoint, path)?;
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let mut form = reqwest::multipart::Form::new();
        for field in fields {
            form = match field {
                MultipartField::Text { name, value } => form.text(name, value),
                MultipartField::File {
                    name,
                    filename,
                    mime_type,
                    bytes,
                } => form.part(
                    name,
                    reqwest::multipart::Part::bytes(bytes)
                        .file_name(filename)
                        .mime_str(&mime_type)
                        .map_err(|error| {
                            tracing::warn!(%error, "multipart mime type is invalid");
                            JsonClientError::InvalidRequest {
                                reason: "multipart mime type is invalid",
                            }
                        })?,
                ),
            };
        }
        let request = self
            .client(policy)?
            .post(url)
            .timeout(timeout_for(policy))
            .multipart(form);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        self.send_with_headers(request, secret_headers, 0).await
    }

    /// Starts a JSON POST while leaving the response body attached to the
    /// caller. Retries only happen before any body bytes become observable.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_json_stream(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponseStream, JsonClientError> {
        self.post_json_stream_with_query(
            endpoint,
            path,
            body,
            &[],
            static_headers,
            auth,
            secret_headers,
            policy,
        )
        .await
    }

    /// Starts a streaming JSON POST with a bounded set of non-secret static
    /// query parameters used by provider protocols such as Gemini SSE.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_json_stream_with_query(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
        query: &[JsonQueryParameter<'_>],
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        policy: RequestPolicy,
    ) -> Result<JsonResponseStream, JsonClientError> {
        if body.len() > MAX_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let mut url = build_url(endpoint, path)?;
        validate_query(query)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|entry| (entry.name, entry.value)));
        }
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self
            .client(policy)?
            .post(url)
            .timeout(timeout_for(policy))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        let request = apply_secret_headers(request, secret_headers)?;
        self.send_stream(request, retries_for(policy), idle_timeout_for(policy))
            .await
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        max_retries: u32,
    ) -> Result<JsonResponse, JsonClientError> {
        let mut attempt = 0_u32;
        loop {
            let current = request.try_clone().ok_or(JsonClientError::InvalidRequest {
                reason: "request body cannot be cloned for a retry",
            })?;
            let exchange = ActiveExchange::begin(&current);
            let started = Instant::now();
            match current.send().await {
                Ok(response) => {
                    log_response(&response, started);
                    if let Some(exchange) = &exchange {
                        exchange.answered(&response);
                    }
                    let delay = (attempt < max_retries)
                        .then(|| retry_delay_for_status(&response, attempt + 1))
                        .flatten();
                    match delay {
                        Some(delay) => {
                            attempt += 1;
                            sleep(delay).await;
                        }
                        None => {
                            let read =
                                read_response_limited(response, self.max_response_bytes).await;
                            if let Some(exchange) = &exchange {
                                match &read {
                                    Ok(response) => exchange.received(&response.body),
                                    Err(_) => exchange.failed("response body read failed"),
                                }
                            }
                            return read;
                        }
                    }
                }
                Err(error) => {
                    if let Some(exchange) = &exchange {
                        exchange.failed("no response");
                    }
                    if attempt < max_retries && (error.is_timeout() || error.is_request()) {
                        attempt += 1;
                        tracing::warn!(attempt, error = ?error.without_url(), "request failed and will be retried");
                        sleep(backoff_delay(attempt)).await;
                    } else {
                        tracing::warn!(error = ?error.without_url(), "request failed after the retry budget");
                        return Err(JsonClientError::Transport {
                            reason: "request failed after the retry budget",
                        });
                    }
                }
            }
        }
    }

    async fn send_stream(
        &self,
        request: reqwest::RequestBuilder,
        max_retries: u32,
        idle_timeout: Duration,
    ) -> Result<JsonResponseStream, JsonClientError> {
        let mut attempt = 0_u32;
        loop {
            let current = request.try_clone().ok_or(JsonClientError::InvalidRequest {
                reason: "request body cannot be cloned for a retry",
            })?;
            let exchange = ActiveExchange::begin(&current);
            let started = Instant::now();
            match current.send().await {
                Ok(response) => {
                    log_response(&response, started);
                    if let Some(exchange) = &exchange {
                        exchange.answered(&response);
                    }
                    let delay = (attempt < max_retries)
                        .then(|| retry_delay_for_status(&response, attempt + 1))
                        .flatten();
                    if let Some(delay) = delay {
                        attempt += 1;
                        sleep(delay).await;
                        continue;
                    }
                    return Ok(response_stream(
                        response,
                        idle_timeout,
                        self.max_response_bytes,
                        exchange,
                    ));
                }
                Err(error) => {
                    if let Some(exchange) = &exchange {
                        exchange.failed("no response");
                    }
                    if attempt < max_retries && (error.is_timeout() || error.is_request()) {
                        attempt += 1;
                        tracing::warn!(attempt, error = ?error.without_url(), "request failed and will be retried");
                        sleep(backoff_delay(attempt)).await;
                    } else {
                        tracing::warn!(error = ?error.without_url(), "request failed after the retry budget");
                        return Err(JsonClientError::Transport {
                            reason: "request failed after the retry budget",
                        });
                    }
                }
            }
        }
    }
    async fn send_with_headers(
        &self,
        request: reqwest::RequestBuilder,
        secret_headers: Vec<JsonSecretHeader>,
        max_retries: u32,
    ) -> Result<JsonResponse, JsonClientError> {
        let request = apply_secret_headers(request, secret_headers)?;
        self.send(request, max_retries).await
    }
}

/// One field of a multipart request.
pub enum MultipartField {
    Text {
        name: String,
        value: String,
    },
    File {
        name: String,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
}

impl fmt::Debug for MultipartField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { name, .. } => formatter
                .debug_struct("Text")
                .field("name", name)
                .finish_non_exhaustive(),
            Self::File {
                name,
                filename,
                mime_type,
                bytes,
            } => formatter
                .debug_struct("File")
                .field("name", name)
                .field("filename", filename)
                .field("mime_type", mime_type)
                .field("bytes", &bytes.len())
                .finish(),
        }
    }
}

/// An HTTP status as the code and its reason phrase.
#[must_use]
pub fn status_text(status: u16) -> String {
    reqwest::StatusCode::from_u16(status)
        .map_or_else(|_| status.to_string(), |status| status.to_string())
}

/// A buffered client for image requests and results, which carry encoded
/// images: 64 MiB requests and 256 MiB responses. The client never retries
/// on its own, since a retry could run a paid or long generation twice;
/// callers decide when a request is worth sending again.
struct BulkTlsClients {
    strict: reqwest::Client,
    insecure: reqwest::Client,
    fetch: reqwest::Client,
}

#[derive(Clone)]
pub struct BulkHttpClient {
    tls: Arc<RwLock<BulkTlsClients>>,
}

impl fmt::Debug for BulkHttpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BulkHttpClient")
    }
}

pub struct WeakBulkHttpClient {
    tls: Weak<RwLock<BulkTlsClients>>,
}
impl fmt::Debug for WeakBulkHttpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WeakBulkHttpClient")
    }
}
impl WeakBulkHttpClient {
    pub fn upgrade(&self) -> Option<BulkHttpClient> {
        self.tls.upgrade().map(|tls| BulkHttpClient { tls })
    }
}

impl BulkHttpClient {
    pub fn downgrade(&self) -> WeakBulkHttpClient {
        WeakBulkHttpClient {
            tls: Arc::downgrade(&self.tls),
        }
    }
    pub fn new() -> Result<Self, JsonClientError> {
        Self::with_tls(&TlsPolicy::default())
    }

    pub fn with_tls(policy: &TlsPolicy) -> Result<Self, JsonClientError> {
        Ok(Self {
            tls: Arc::new(RwLock::new(Self::build_tls(policy)?)),
        })
    }

    fn build_tls(policy: &TlsPolicy) -> Result<BulkTlsClients, JsonClientError> {
        let roots = trusted_roots(policy)?;
        let mut fetch = reqwest::Client::builder()
            .redirect(redirect::Policy::limited(MAX_ARTIFACT_REDIRECTS))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(GENERATION_TIMEOUT);
        for root in &roots {
            fetch = fetch.add_root_certificate(root.clone());
        }
        Ok(BulkTlsClients {
            strict: build_client(&roots, false)?,
            insecure: build_client(&roots, true)?,
            fetch: fetch.build().map_err(|error| {
                tracing::warn!(%error, "fetch http client could not be built");
                JsonClientError::ClientConfiguration {
                    reason: "fetch http client could not be built",
                }
            })?,
        })
    }

    pub fn reload_tls(&self, policy: &TlsPolicy) -> Result<(), JsonClientError> {
        let clients = Self::build_tls(policy)?;
        *self
            .tls
            .write()
            .map_err(|_| JsonClientError::ClientConfiguration {
                reason: "http client lock is poisoned",
            })? = clients;
        Ok(())
    }

    fn client(&self, allow_invalid_tls: bool) -> Result<reqwest::Client, JsonClientError> {
        let clients = self
            .tls
            .read()
            .map_err(|_| JsonClientError::ClientConfiguration {
                reason: "http client lock is poisoned",
            })?;
        Ok(if allow_invalid_tls {
            clients.insecure.clone()
        } else {
            clients.strict.clone()
        })
    }

    fn fetch_client(&self) -> Result<reqwest::Client, JsonClientError> {
        Ok(self
            .tls
            .read()
            .map_err(|_| JsonClientError::ClientConfiguration {
                reason: "http client lock is poisoned",
            })?
            .fetch
            .clone())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn get(
        &self,
        endpoint: &str,
        path: &str,
        query: &[JsonQueryParameter<'_>],
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        allow_invalid_tls: bool,
    ) -> Result<JsonResponse, JsonClientError> {
        let mut url = build_url(endpoint, path)?;
        validate_query(query)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|entry| (entry.name, entry.value)));
        }
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self
            .client(allow_invalid_tls)?
            .get(url)
            .timeout(GENERATION_TIMEOUT);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        let request = apply_secret_headers(request, secret_headers)?;
        let started = Instant::now();
        let response = request.send().await.map_err(|error| {
            let error = error.without_url();
            tracing::warn!(?error, "get request could not be sent");
            JsonClientError::Transport {
                reason: "get request could not be sent",
            }
        })?;
        log_response(&response, started);
        read_response_limited(response, MAX_BULK_RESPONSE_BYTES).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_json(
        &self,
        endpoint: &str,
        path: &str,
        query: &[JsonQueryParameter<'_>],
        body: Vec<u8>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        allow_invalid_tls: bool,
    ) -> Result<JsonResponse, JsonClientError> {
        if body.len() > MAX_BULK_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let mut url = build_url(endpoint, path)?;
        validate_query(query)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|entry| (entry.name, entry.value)));
        }
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let request = self
            .client(allow_invalid_tls)?
            .post(url)
            .timeout(GENERATION_TIMEOUT)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        let request = apply_secret_headers(request, secret_headers)?;
        let started = Instant::now();
        let response = request.send().await.map_err(|error| {
            let error = error.without_url();
            tracing::warn!(?error, "post request could not be sent");
            JsonClientError::Transport {
                reason: "post request could not be sent",
            }
        })?;
        log_response(&response, started);
        read_response_limited(response, MAX_BULK_RESPONSE_BYTES).await
    }
}

impl BulkHttpClient {
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct transport concern; bundling them hides the policy"
    )]
    pub async fn post_multipart(
        &self,
        endpoint: &str,
        path: &str,
        fields: Vec<MultipartField>,
        static_headers: &[JsonStaticHeader],
        auth: JsonAuth,
        secret_headers: Vec<JsonSecretHeader>,
        allow_invalid_tls: bool,
    ) -> Result<JsonResponse, JsonClientError> {
        let size = fields
            .iter()
            .map(|field| match field {
                MultipartField::Text { value, .. } => value.len(),
                MultipartField::File { bytes, .. } => bytes.len(),
            })
            .sum::<usize>();
        if size > MAX_BULK_REQUEST_BYTES {
            return Err(JsonClientError::RequestTooLarge);
        }
        let url = build_url(endpoint, path)?;
        let (static_headers, auth, secret_headers) =
            resolve_header_collection(static_headers, auth, secret_headers)?;
        let mut form = reqwest::multipart::Form::new();
        for field in fields {
            form = match field {
                MultipartField::Text { name, value } => form.text(name, value),
                MultipartField::File {
                    name,
                    filename,
                    mime_type,
                    bytes,
                } => form.part(
                    name,
                    reqwest::multipart::Part::bytes(bytes)
                        .file_name(filename)
                        .mime_str(&mime_type)
                        .map_err(|error| {
                            tracing::warn!(%error, "multipart mime type is invalid");
                            JsonClientError::InvalidRequest {
                                reason: "multipart mime type is invalid",
                            }
                        })?,
                ),
            };
        }
        let request = self
            .client(allow_invalid_tls)?
            .post(url)
            .timeout(GENERATION_TIMEOUT)
            .multipart(form);
        let request = apply_static_headers(request, &static_headers)?;
        let request = apply_auth(request, auth)?;
        let request = apply_secret_headers(request, secret_headers)?;
        let started = Instant::now();
        let response = request.send().await.map_err(|error| {
            let error = error.without_url();
            tracing::warn!(?error, "multipart request could not be sent");
            JsonClientError::Transport {
                reason: "multipart request could not be sent",
            }
        })?;
        log_response(&response, started);
        read_response_limited(response, MAX_BULK_RESPONSE_BYTES).await
    }

    /// Fetches an image a provider linked to with a plain client; only
    /// HTTP(S) URLs are followed.
    pub async fn fetch_url(&self, url: &str) -> Result<JsonResponse, JsonClientError> {
        let parsed = Url::parse(url).map_err(|error| {
            tracing::warn!(%error, "request url could not be parsed");
            JsonClientError::InvalidUrl {
                reason: "request url could not be parsed",
            }
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(JsonClientError::InvalidUrl {
                reason: "request url is not http or https",
            });
        }
        let started = Instant::now();
        let response = self
            .fetch_client()?
            .get(parsed)
            .send()
            .await
            .map_err(|error| {
                let error = error.without_url();
                tracing::warn!(?error, "fetch request could not be sent");
                JsonClientError::Transport {
                    reason: "fetch request could not be sent",
                }
            })?;
        log_response(&response, started);
        read_response_limited(response, MAX_BULK_RESPONSE_BYTES).await
    }
}

/// Logs what a server answered, without the query, which can hold a key.
fn log_response(response: &reqwest::Response, started: Instant) {
    let host = response.url().host_str().unwrap_or_default();
    let path = response.url().path();
    let status = response.status().as_u16();
    let elapsed_ms = started.elapsed().as_millis();
    if status >= 400 {
        tracing::warn!(host, path, status, elapsed_ms, "HTTP response");
    } else {
        tracing::debug!(host, path, status, elapsed_ms, "HTTP response");
    }
}

fn response_stream(
    response: reqwest::Response,
    idle_timeout: Duration,
    error_body_limit: usize,
    exchange: Option<ActiveExchange>,
) -> JsonResponseStream {
    JsonResponseStream {
        status: response.status().as_u16(),
        request_id: bounded_header(&response, "x-request-id")
            .or_else(|| bounded_header(&response, "request-id"))
            .or_else(|| bounded_header(&response, "x-generation-id")),
        retry_after: bounded_header(&response, "retry-after"),
        response,
        received_bytes: 0,
        error_body_limit,
        idle_timeout,
        terminal: None,
        exchange,
    }
}

fn apply_secret_headers(
    mut request: reqwest::RequestBuilder,
    secret_headers: Vec<JsonSecretHeader>,
) -> Result<reqwest::RequestBuilder, JsonClientError> {
    for secret_header in secret_headers {
        let header_name = to_header_name(&secret_header.name)?;
        let header_value = secret_header
            .value
            .with(header::HeaderValue::from_str)
            .map_err(|_| JsonClientError::InvalidRequest {
                reason: "secret header value is not a valid header value",
            })?;
        request = sensitive_header(request, header_name, header_value);
    }
    Ok(request)
}

pub fn validate_tls_policy(policy: &TlsPolicy) -> Result<(), JsonClientError> {
    for pem in &policy.trusted_roots_pem {
        parse_trusted_roots(pem)?;
    }
    Ok(())
}

fn parse_trusted_roots(pem: &str) -> Result<Vec<reqwest::Certificate>, JsonClientError> {
    let roots = reqwest::Certificate::from_pem_bundle(pem.as_bytes()).map_err(|error| {
        tracing::warn!(%error, "trusted root pem bundle could not be parsed");
        JsonClientError::ClientConfiguration {
            reason: "trusted root pem bundle could not be parsed",
        }
    })?;
    if roots.is_empty() {
        return Err(JsonClientError::ClientConfiguration {
            reason: "trusted root pem bundle has no certificates",
        });
    }
    let mut builder = reqwest::Client::builder();
    for root in &roots {
        builder = builder.add_root_certificate(root.clone());
    }
    builder.build().map_err(|error| {
        tracing::warn!(%error, "http client with trusted roots could not be built");
        JsonClientError::ClientConfiguration {
            reason: "http client with trusted roots could not be built",
        }
    })?;
    Ok(roots)
}

fn trusted_roots(policy: &TlsPolicy) -> Result<Vec<reqwest::Certificate>, JsonClientError> {
    let mut roots = Vec::new();
    for pem in &policy.trusted_roots_pem {
        match parse_trusted_roots(pem) {
            Ok(bundle) => roots.extend(bundle),
            Err(error) => tracing::warn!(%error, "invalid stored trusted certificate skipped"),
        }
    }
    Ok(roots)
}

fn build_client(
    roots: &[reqwest::Certificate],
    accept_invalid: bool,
) -> Result<reqwest::Client, JsonClientError> {
    build_client_with_redirects(roots, accept_invalid, same_host_redirects())
}

fn build_client_with_redirects(
    roots: &[reqwest::Certificate],
    accept_invalid: bool,
    redirects: redirect::Policy,
) -> Result<reqwest::Client, JsonClientError> {
    let mut default_headers = header::HeaderMap::with_capacity(2);
    default_headers.insert(
        "http-referer",
        header::HeaderValue::from_static(REFERER_HEADER),
    );
    default_headers.insert("x-title", header::HeaderValue::from_static(TITLE_HEADER));
    let mut builder = reqwest::Client::builder()
        .redirect(redirects)
        .referer(false)
        .default_headers(default_headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(GENERATION_TIMEOUT)
        .danger_accept_invalid_certs(accept_invalid);
    for root in roots {
        builder = builder.add_root_certificate(root.clone());
    }
    builder.build().map_err(|error| {
        tracing::warn!(%error, "http client could not be built");
        JsonClientError::ClientConfiguration {
            reason: "http client could not be built",
        }
    })
}

/// Redirects are followed up to ten times, but only on the host the request
/// went to and never from HTTPS back to HTTP, so no credential header reaches
/// another host.
fn same_host_redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        let (Some(first), Some(last)) = (previous.first(), previous.last()) else {
            return attempt.stop();
        };
        if previous.len() > MAX_JSON_REDIRECTS
            || attempt.url().host_str() != first.host_str()
            || (last.scheme() == "https" && attempt.url().scheme() != "https")
        {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

/// Non-repeatable operations, probes and reads never enter the retry loop.
fn retries_for(policy: RequestPolicy) -> u32 {
    match policy.timeout {
        RequestTimeout::Generation => MAX_RETRIES,
        RequestTimeout::GenerationOnce
        | RequestTimeout::Probe
        | RequestTimeout::Transfer
        | RequestTimeout::Browse => 0,
    }
}

fn timeout_for(policy: RequestPolicy) -> Duration {
    match policy.timeout {
        RequestTimeout::Generation | RequestTimeout::GenerationOnce => GENERATION_TIMEOUT,
        RequestTimeout::Probe => PROBE_TIMEOUT,
        RequestTimeout::Transfer => TRANSFER_TIMEOUT,
        RequestTimeout::Browse => BROWSE_TIMEOUT,
    }
}

fn idle_timeout_for(policy: RequestPolicy) -> Duration {
    match policy.timeout {
        RequestTimeout::Transfer => GENERATION_TIMEOUT,
        RequestTimeout::Generation
        | RequestTimeout::GenerationOnce
        | RequestTimeout::Probe
        | RequestTimeout::Browse => timeout_for(policy),
    }
}

fn apply_auth(
    request: reqwest::RequestBuilder,
    auth: JsonAuth,
) -> Result<reqwest::RequestBuilder, JsonClientError> {
    Ok(match auth {
        JsonAuth::Bearer(value) => {
            let header_value = value
                .with(|secret| header::HeaderValue::from_str(&format!("Bearer {secret}")))
                .map_err(|_| JsonClientError::InvalidRequest {
                    reason: "bearer secret is not a valid header value",
                })?;
            sensitive_header(request, header::AUTHORIZATION, header_value)
        }
        JsonAuth::Header { name, value } => {
            let header_name = to_header_name(&name)?;
            let header_value = value.with(header::HeaderValue::from_str).map_err(|_| {
                JsonClientError::InvalidRequest {
                    reason: "secret header value is not a valid header value",
                }
            })?;
            sensitive_header(request, header_name, header_value)
        }
        JsonAuth::Query { name, value } => {
            if name.is_empty()
                || name.len() > 128
                || name.chars().any(|character| character.is_control())
            {
                return Err(JsonClientError::InvalidRequest {
                    reason: "query auth name is empty, too long or has control characters",
                });
            }
            value.with(|secret| request.query(&[(name.as_str(), secret)]))
        }
        JsonAuth::None => request,
    })
}

async fn read_response_limited(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<JsonResponse, JsonClientError> {
    let status = response.status().as_u16();
    let request_id = bounded_header(&response, "x-request-id")
        .or_else(|| bounded_header(&response, "request-id"))
        .or_else(|| bounded_header(&response, "x-generation-id"));
    let retry_after = bounded_header(&response, "retry-after");
    let content_type = bounded_header(&response, "content-type");
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(JsonClientError::ResponseTooLarge);
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        let error = error.without_url();
        tracing::warn!(?error, "response body chunk read failed");
        JsonClientError::Transport {
            reason: "response body chunk read failed",
        }
    })? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(JsonClientError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(JsonResponse {
        status,
        body,
        request_id,
        retry_after,
        content_type,
    })
}

fn retry_delay_for_status(response: &reqwest::Response, attempt: u32) -> Option<Duration> {
    let status = response.status();
    if status.as_u16() == 429 {
        match bounded_header(response, "retry-after").and_then(|value| value.parse::<u64>().ok()) {
            Some(seconds) => {
                let delay = Duration::from_secs(seconds);
                (delay <= MAX_RETRY_AFTER).then_some(delay)
            }
            None => Some(backoff_delay(attempt)),
        }
    } else if status.is_server_error() {
        Some(backoff_delay(attempt))
    } else {
        None
    }
}

fn backoff_delay(attempt: u32) -> Duration {
    Duration::from_millis(200 * (1_u64 << attempt.saturating_sub(1).min(3)))
}

/// Header precedence: the account's own headers override the auth header,
/// which overrides the provider's static headers, and a later header of the
/// same name replaces an earlier one. Transport headers the client
/// owns are never taken from the account.
fn resolve_header_collection(
    static_headers: &[JsonStaticHeader],
    auth: JsonAuth,
    secret_headers: Vec<JsonSecretHeader>,
) -> Result<(Vec<JsonStaticHeader>, JsonAuth, Vec<JsonSecretHeader>), JsonClientError> {
    let mut secrets: Vec<JsonSecretHeader> = Vec::with_capacity(secret_headers.len());
    for header in secret_headers {
        if is_transport_reserved_header(header.name.as_str()) {
            tracing::warn!(
                reason = "header is owned by the http client",
                "ignoring an account header"
            );
            continue;
        }
        secrets.retain(|existing| {
            !existing
                .name
                .as_str()
                .eq_ignore_ascii_case(header.name.as_str())
        });
        secrets.push(header);
    }
    let account_header = |name: &str| {
        secrets
            .iter()
            .any(|header| header.name.as_str().eq_ignore_ascii_case(name))
    };
    let auth_name = match &auth {
        JsonAuth::Bearer(_) => Some("authorization".to_owned()),
        JsonAuth::Header { name, .. } => {
            if is_transport_reserved_header(name.as_str()) {
                return Err(JsonClientError::InvalidRequest {
                    reason: "auth header name is reserved by the transport",
                });
            }
            Some(name.as_str().to_ascii_lowercase())
        }
        JsonAuth::Query { .. } | JsonAuth::None => None,
    };
    let auth = if auth_name.as_deref().is_some_and(account_header) {
        JsonAuth::None
    } else {
        auth
    };
    let mut statics: Vec<JsonStaticHeader> = Vec::with_capacity(static_headers.len());
    for header in static_headers {
        let name = header_name_from_static(header.name)?;
        if is_transport_reserved_header(name.as_str())
            || header::HeaderValue::from_str(header.value).is_err()
        {
            return Err(JsonClientError::InvalidRequest {
                reason: "static header name is reserved or its value is not a valid header value",
            });
        }
        if account_header(header.name)
            || auth_name
                .as_deref()
                .is_some_and(|auth_name| auth_name.eq_ignore_ascii_case(header.name))
        {
            continue;
        }
        statics.retain(|existing| !existing.name.eq_ignore_ascii_case(header.name));
        statics.push(*header);
    }
    Ok((statics, auth, secrets))
}

fn apply_static_headers(
    mut request: reqwest::RequestBuilder,
    static_headers: &[JsonStaticHeader],
) -> Result<reqwest::RequestBuilder, JsonClientError> {
    for header in static_headers {
        request = request.header(
            header_name_from_static(header.name)?,
            header::HeaderValue::from_str(header.value).map_err(|_| {
                JsonClientError::InvalidRequest {
                    reason: "static header value is not a valid header value",
                }
            })?,
        );
    }
    Ok(request)
}

fn header_name_from_static(name: &'static str) -> Result<header::HeaderName, JsonClientError> {
    name.parse().map_err(|_| JsonClientError::InvalidRequest {
        reason: "static header name is not a valid header name",
    })
}

fn sensitive_header(
    request: reqwest::RequestBuilder,
    name: header::HeaderName,
    mut value: header::HeaderValue,
) -> reqwest::RequestBuilder {
    value.set_sensitive(true);
    request.header(name, value)
}

fn to_header_name(name: &HeaderName) -> Result<header::HeaderName, JsonClientError> {
    name.as_str()
        .parse()
        .map_err(|_| JsonClientError::InvalidRequest {
            reason: "header name is not a valid header name",
        })
}

fn is_transport_reserved_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "content-type"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "keep-alive"
            | "te"
            | "trailer"
            | "proxy-authorization"
            | "proxy-connection"
    )
}

fn validate_query(query: &[JsonQueryParameter<'_>]) -> Result<(), JsonClientError> {
    if query.len() > 16 {
        return Err(JsonClientError::InvalidRequest {
            reason: "query has more than 16 parameters",
        });
    }
    let mut names = HashSet::with_capacity(query.len());
    for entry in query {
        if entry.name.is_empty()
            || entry.name.len() > 128
            || entry.value.len() > 256
            || entry.name.chars().any(char::is_control)
            || entry.value.chars().any(char::is_control)
            || !names.insert(entry.name)
        {
            return Err(JsonClientError::InvalidRequest {
                reason: "query parameter name or value is empty, oversized, has control characters or is duplicated",
            });
        }
    }
    Ok(())
}

/// Joins a provider path onto its endpoint. The path may carry a fixed query
/// (a custom endpoint such as `/chat/completions?api-version=...`); the
/// endpoint itself never does.
fn build_url(endpoint: &str, path: &str) -> Result<Url, JsonClientError> {
    let (path, fixed_query) = path.split_once('?').unwrap_or((path, ""));
    if fixed_query.contains('#')
        || fixed_query
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(JsonClientError::InvalidUrl {
            reason: "fixed query contains a fragment, control characters or whitespace",
        });
    }
    if endpoint.trim() != endpoint
        || endpoint.is_empty()
        || endpoint.len() > MAX_ENDPOINT_BYTES
        || endpoint
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        || path.trim() != path
        || path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.contains("//")
        || path.contains(['?', '#'])
        || path
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(JsonClientError::InvalidUrl {
            reason: "endpoint or path is empty, oversized, untrimmed, malformed or has control characters",
        });
    }
    let authority_start = endpoint.find("://").map_or(0, |index| index + 3);
    let raw_path_start = endpoint[authority_start..]
        .find('/')
        .map_or(endpoint.len(), |offset| authority_start + offset);
    if !safe_path(&endpoint[raw_path_start..]) {
        return Err(JsonClientError::InvalidUrl {
            reason: "endpoint path is not safe",
        });
    }
    let mut url = Url::parse(endpoint).map_err(|error| {
        tracing::warn!(%error, "endpoint could not be parsed as a url");
        JsonClientError::InvalidUrl {
            reason: "endpoint could not be parsed as a url",
        }
    })?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(JsonClientError::InvalidUrl {
            reason: "endpoint scheme is not http or https",
        });
    }
    url.host_str().ok_or(JsonClientError::InvalidUrl {
        reason: "endpoint has no host",
    })?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || endpoint_authority_contains_userinfo(endpoint)
    {
        return Err(JsonClientError::InvalidUrl {
            reason: "endpoint has credentials, a fragment or a query",
        });
    }
    if !safe_path(url.path()) || !safe_path(path) {
        return Err(JsonClientError::InvalidUrl {
            reason: "endpoint or request path is not safe",
        });
    }
    let base_path = url.path().trim_end_matches('/');
    let chat_path = path.trim_start_matches('/');
    let joined_path = if base_path.is_empty() {
        format!("/{chat_path}")
    } else if chat_path.is_empty() {
        format!("{base_path}/")
    } else {
        format!("{base_path}/{chat_path}")
    };
    url.set_path(&joined_path);
    url.set_query((!fixed_query.is_empty()).then_some(fixed_query));
    url.set_fragment(None);
    Ok(url)
}

fn safe_path(path: &str) -> bool {
    let lowered = path.to_ascii_lowercase();
    !path.contains('\\')
        && !lowered.contains("%2f")
        && !lowered.contains("%5c")
        && !lowered
            .split('/')
            .any(|segment| segment == "." || segment == ".." || segment.contains("%2e"))
}

fn endpoint_authority_contains_userinfo(endpoint: &str) -> bool {
    let Some(authority_start) = endpoint.find("://").map(|index| index + 3) else {
        return true;
    };
    let authority_end = endpoint[authority_start..]
        .find('/')
        .map_or(endpoint.len(), |offset| authority_start + offset);
    endpoint[authority_start..authority_end].contains('@')
}

fn bounded_header(response: &reqwest::Response, name: &str) -> Option<String> {
    let value = response.headers().get(name)?.to_str().ok()?;
    if value.len() <= MAX_METADATA_BYTES && !value.chars().any(|character| character.is_control()) {
        Some(value.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    #[test]
    fn invalid_pem_is_a_typed_client_error() {
        assert!(
            validate_tls_policy(&TlsPolicy {
                trusted_roots_pem: vec!["not a PEM certificate".into()]
            })
            .is_err()
        );
    }

    #[test]
    fn an_unparsable_trusted_root_is_skipped_instead_of_failing_every_client() {
        let policy = TlsPolicy {
            trusted_roots_pem: vec![
                "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----".to_owned(),
            ],
        };
        assert!(trusted_roots(&policy).expect("roots").is_empty());
        assert!(JsonClient::with_tls(&policy).is_ok());
        assert!(BulkHttpClient::with_tls(&policy).is_ok());
    }

    async fn test_server(response: impl Into<String>) -> (String, oneshot::Receiver<Vec<u8>>) {
        let response = response.into();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let body_start = loop {
                let read = stream.read(&mut buffer).await.expect("read request");
                if read == 0 {
                    break None;
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break Some(position + 4);
                }
            };
            if let Some(body_start) = body_start {
                let headers = String::from_utf8_lossy(&request[..body_start]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                    })
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).await.expect("read body");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
            }
            let _ = sender.send(request);
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });
        (format!("http://{address}"), receiver)
    }

    async fn sequence_server(
        responses: Vec<&'static str>,
    ) -> (String, oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let mut requests = Vec::with_capacity(responses.len());
            for response in responses {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).await.expect("read request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                requests.push(String::from_utf8_lossy(&request).into_owned());
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            let _ = sender.send(requests);
        });
        (format!("http://{address}"), receiver)
    }

    fn client() -> JsonClient {
        JsonClient::new().expect("client")
    }

    #[tokio::test]
    async fn hf_header_ranges_validate_nonzero_offsets_and_do_not_read_huge_full_bodies() {
        let client = ArtifactDownloadClient::new().expect("client");
        let (endpoint, request) = test_server("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 32-63/1099511627776\r\nContent-Length: 32\r\n\r\n01234567890123456789012345678901").await;
        let bytes = client
            .read_hugging_face_range_url(
                Url::parse(&endpoint).expect("url"),
                "https://example.test",
                (32, 32),
                Some(1u64 << 40),
                None,
            )
            .await
            .expect("range");
        assert_eq!(bytes.len(), 32);
        let request = String::from_utf8(request.await.expect("request")).expect("utf8");
        assert!(request.to_ascii_lowercase().contains("range: bytes=32-63"));
        for response in [
            "HTTP/1.1 200 OK\r\nContent-Length: 1099511627776\r\n\r\n01234567890123456789012345678901",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-31/1099511627776\r\nContent-Length: 32\r\n\r\n01234567890123456789012345678901",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 32-63/9999999999999\r\nContent-Length: 32\r\n\r\n01234567890123456789012345678901",
        ] {
            let (endpoint, _) = test_server(response).await;
            assert!(matches!(
                client
                    .read_hugging_face_range_url(
                        Url::parse(&endpoint).expect("url"),
                        "https://example.test",
                        (32, 32),
                        Some(1u64 << 40),
                        None
                    )
                    .await,
                Err(ArtifactDownloadError::InvalidResponse { .. })
            ));
        }
        let (endpoint, _) = test_server("HTTP/1.1 200 OK\r\nContent-Length: 1099511627776\r\n\r\n01234567890123456789012345678901").await;
        let prefix = client
            .read_hugging_face_range_url(
                Url::parse(&endpoint).expect("url"),
                "https://example.test",
                (0, 16),
                Some(1u64 << 40),
                None,
            )
            .await
            .expect("bounded prefix");
        assert_eq!(prefix.len(), 16);
    }

    #[tokio::test]
    async fn a_broken_stream_keeps_its_failure_and_is_never_replayed() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stream server");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let (sent, received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buffer = [0_u8; 4096];
            let mut request = Vec::new();
            while request
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .is_none_or(|start| request.len() < start + 4 + b"{}".len())
            {
                let read = socket.read(&mut buffer).await.expect("request");
                assert_ne!(read, 0);
                request.extend_from_slice(&buffer[..read]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Generation-Id: gen-canary\r\n\r\n1\r\nx\r\n").await.expect("response");
            drop(socket);
            let _ = sent.send(());
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let mut stream = client()
            .post_json_stream(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("stream headers");
        received.await.expect("server closed");
        assert_eq!(stream.request_id.as_deref(), Some("gen-canary"));
        assert_eq!(
            stream.next_chunk().await.expect("first byte"),
            Some(b"x".to_vec())
        );
        assert!(matches!(
            stream.next_chunk().await,
            Err(JsonClientError::Transport { .. })
        ));
        assert_eq!(stream.received_bytes, 1);
        assert!(matches!(
            stream.next_chunk().await,
            Err(JsonClientError::Transport { .. })
        ));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn stream_idle_timeout_is_terminal_without_replaying_the_request() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stream server");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let (release, released) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buffer = [0_u8; 4096];
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.expect("request");
                assert_ne!(read, 0);
                request.extend_from_slice(&buffer[..read]);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .expect("headers");
            let _ = released.await;
        });
        let response = reqwest::Client::new()
            .get(&endpoint)
            .send()
            .await
            .expect("headers");
        let mut stream = response_stream(response, Duration::ZERO, 1024, None);
        assert!(matches!(
            stream.next_chunk().await,
            Err(JsonClientError::Transport { .. })
        ));
        assert!(matches!(
            stream.next_chunk().await,
            Err(JsonClientError::Transport { .. })
        ));
        assert_eq!(stream.received_bytes, 0);
        let _ = release.send(());
        server.await.expect("server");
    }

    #[test]
    fn transport_diagnostics_keep_only_safe_io_metadata() {
        #[derive(Debug, thiserror::Error)]
        #[error("https://example.test/?key=secret-canary")]
        struct Outer(#[source] std::io::Error);
        let error = Outer(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "body-canary",
        ));
        let details = io_failure(&error);
        assert_eq!(details.0, Some(std::io::ErrorKind::ConnectionReset));
        assert_eq!(details.1, None);
        assert_eq!(details.2, 1);
        let diagnostic = format!("{details:?}");
        assert!(!diagnostic.contains("secret-canary"));
        assert!(!diagnostic.contains("body-canary"));
    }

    #[tokio::test]
    async fn recorded_posts_keep_both_bodies_and_never_the_key() {
        let recorder = Arc::new(ExchangeRecorder::default());
        let (endpoint, _request) =
            test_server("HTTP/1.1 400 Bad Request\r\nContent-Length: 4\r\n\r\nnope").await;
        let secret = || JsonAuth::Query {
            name: "key".into(),
            value: SecretValue::new("query-canary").expect("secret"),
        };
        record_exchanges(
            Arc::clone(&recorder),
            client().post_json(
                &endpoint,
                "/buffered",
                b"{\"a\":1}".to_vec(),
                &[],
                secret(),
                Vec::new(),
                RequestPolicy::GENERATION,
            ),
        )
        .await
        .expect("buffered response");
        let (endpoint, _request) =
            test_server("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9\r\n\r\ndata: 1\n\n").await;
        let mut stream = record_exchanges(
            Arc::clone(&recorder),
            client().post_json_stream(
                &endpoint,
                "/streamed",
                b"{\"b\":2}".to_vec(),
                &[],
                secret(),
                Vec::new(),
                RequestPolicy::GENERATION,
            ),
        )
        .await
        .expect("stream");
        while stream.next_chunk().await.expect("chunk").is_some() {}

        let exchanges = recorder.exchanges();
        assert_eq!(exchanges.len(), 2);
        assert_eq!(exchanges[0].status, Some(400));
        assert_eq!(exchanges[0].request.text(), "{\"a\":1}");
        assert_eq!(exchanges[0].response.text(), "nope");
        assert!(exchanges[0].url.ends_with("/buffered"));
        assert_eq!(exchanges[1].response.text(), "data: 1\n\n");
        assert_eq!(
            exchanges[1].content_type.as_deref(),
            Some("text/event-stream")
        );
        assert!(
            exchanges
                .iter()
                .all(|exchange| !exchange.url.contains("canary"))
        );
    }

    #[tokio::test]
    async fn streaming_post_preserves_metadata_and_bounds_pull_based_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stream server");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut request = vec![0_u8; 2_048];
            let _ = socket.read(&mut request).await.expect("read request");
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Request-Id: stream-canary\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("headers");
            for chunk in [
                b"D\r\ndata: first\n\n\r\n".as_slice(),
                b"E\r\ndata: second\n\n\r\n".as_slice(),
            ] {
                socket.write_all(chunk).await.expect("stream chunk");
                tokio::task::yield_now().await;
            }
            socket.write_all(b"0\r\n\r\n").await.expect("stream end");
        });

        let mut response = client()
            .post_json_stream(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("stream response");
        assert_eq!(response.status, 200);
        assert_eq!(response.request_id.as_deref(), Some("stream-canary"));
        let mut body = Vec::new();
        while let Some(chunk) = response.next_chunk().await.expect("next chunk") {
            body.extend_from_slice(&chunk);
        }
        assert_eq!(body, b"data: first\n\ndata: second\n\n");
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn streamed_responses_are_not_capped_by_the_buffered_limit() {
        let body = "a".repeat(9 * 1024 * 1024);
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (endpoint, _) = test_server(response).await;
        let mut stream = client()
            .post_json_stream(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("stream over the buffered cap");
        let mut received = 0;
        while let Some(chunk) = stream.next_chunk().await.expect("next chunk") {
            received += chunk.len();
        }
        assert_eq!(received, body.len());
    }

    #[tokio::test]
    async fn streamed_error_bodies_keep_the_buffered_limit() {
        let (endpoint, _) =
            test_server("HTTP/1.1 500 Internal Server Error\r\nContent-Length: 64\r\n\r\n").await;
        let mut stream = client()
            .with_max_response_bytes(16)
            .post_json_stream(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::PROBE,
            )
            .await
            .expect("error stream");
        assert_eq!(
            stream.read_error_body().await,
            Err(JsonClientError::ResponseTooLarge)
        );
        let (endpoint, _) =
            test_server("HTTP/1.1 400 Bad Request\r\nContent-Length: 4\r\n\r\nnope").await;
        let mut stream = client()
            .post_json_stream(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::PROBE,
            )
            .await
            .expect("error stream");
        assert_eq!(stream.read_error_body().await.expect("body"), b"nope");
    }

    #[tokio::test]
    async fn bulk_requests_carry_large_bodies_and_are_never_retried() {
        let (endpoint, request) =
            test_server("HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 4\r\n\r\nbusy")
                .await;
        let body = vec![b'x'; 2 * 1024 * 1024 + 1];
        let response = BulkHttpClient::new()
            .expect("client")
            .post_json(
                &endpoint,
                "/sdcpp/v1/img_gen",
                &[],
                body.clone(),
                &[],
                JsonAuth::None,
                Vec::new(),
                false,
            )
            .await
            .expect("unretried response");
        assert_eq!(response.status, 503);
        assert_eq!(response.body, b"busy");
        let request = request.await.expect("request");
        assert!(request.ends_with(&body));
        assert_eq!(
            BulkHttpClient::new()
                .expect("client")
                .post_json(
                    &endpoint,
                    "/x",
                    &[],
                    vec![0; MAX_BULK_REQUEST_BYTES + 1],
                    &[],
                    JsonAuth::None,
                    Vec::new(),
                    false,
                )
                .await
                .map(|response| response.status),
            Err(JsonClientError::RequestTooLarge)
        );
    }

    #[tokio::test]
    async fn retries_server_errors_and_short_rate_limits_then_succeeds() {
        let (endpoint, requests) = sequence_server(vec![
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}",
        ])
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("response after retries");
        assert_eq!(response.status, 200);
        let requests = requests.await.expect("requests received");
        assert_eq!(requests.len(), 3);
        for request in &requests {
            let lower = request.to_ascii_lowercase();
            assert!(lower.contains("http-referer: https://github.com/lettuceai/\r\n"));
            assert!(lower.contains("x-title: lettuceai\r\n"));
        }
    }

    #[tokio::test]
    async fn stops_retrying_after_the_bounded_attempts_and_long_retry_after() {
        let (endpoint, requests) = sequence_server(vec![
            "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("final server error response");
        assert_eq!(response.status, 503);
        assert_eq!(requests.await.expect("requests received").len(), 3);

        let (endpoint, requests) = sequence_server(vec![
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("long retry-after is returned, not slept on");
        assert_eq!(response.status, 429);
        assert_eq!(response.retry_after.as_deref(), Some("3600"));
        assert_eq!(requests.await.expect("requests received").len(), 1);
    }

    #[tokio::test]
    async fn posts_exact_json_and_percent_encodes_query_credentials() {
        let (endpoint, request) =
            test_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").await;
        let accept = JsonStaticHeader {
            name: "accept",
            value: "application/json",
        };
        let response = client()
            .post_json(
                &endpoint,
                "/v1/chat/completions",
                br#"{"model":"canary"}"#.to_vec(),
                &[accept],
                JsonAuth::Query {
                    name: "api-key".to_owned(),
                    value: SecretValue::new("secret+canary&=").expect("secret"),
                },
                vec![JsonSecretHeader {
                    name: HeaderName::new("x-extra").expect("header"),
                    value: SecretValue::new("header-canary").expect("secret"),
                }],
                RequestPolicy::GENERATION,
            )
            .await
            .expect("response");
        assert_eq!(response.status, 200);
        let request = String::from_utf8(request.await.expect("request received")).expect("HTTP");
        assert!(
            request.starts_with("POST /v1/chat/completions?api-key=secret%2Bcanary%26%3D HTTP/1.1")
        );
        let request_lower = request.to_ascii_lowercase();
        assert!(request_lower.contains("content-type: application/json\r\n"));
        assert!(request_lower.contains("accept: application/json\r\n"));
        assert!(request_lower.contains("x-extra: header-canary\r\n"));
        assert!(request.ends_with(r#"{"model":"canary"}"#));
    }

    #[tokio::test]
    async fn preserves_bounded_error_body_and_does_not_follow_cross_host_redirects() {
        let (endpoint, request) = test_server(
            "HTTP/1.1 401 Unauthorized\r\nX-Request-Id: request-canary\r\nRetry-After: 4\r\nContent-Length: 17\r\n\r\nerror-canary-body",
        )
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::Bearer(SecretValue::new("token-canary").expect("secret")),
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("response");
        assert_eq!(response.status, 401);
        assert_eq!(response.body, b"error-canary-body");
        assert_eq!(response.request_id.as_deref(), Some("request-canary"));
        assert_eq!(response.retry_after.as_deref(), Some("4"));
        let request = String::from_utf8(request.await.expect("request received")).expect("HTTP");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer token-canary\r\n")
        );

        let (endpoint, _) = test_server(
            "HTTP/1.1 302 Found\r\nLocation: http://other.invalid/other\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/redirect",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("redirect response");
        assert_eq!(response.status, 302);
    }

    #[tokio::test]
    async fn follows_same_host_redirects_with_the_body_like_legacy() {
        let (endpoint, requests) = sequence_server(vec![
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
        ])
        .await;
        let response = client()
            .post_json(
                &endpoint,
                "/renamed",
                br#"{"a":1}"#.to_vec(),
                &[],
                JsonAuth::Bearer(SecretValue::new("token-canary").expect("secret")),
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("redirected response");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"ok");
        let requests = requests.await.expect("requests");
        assert!(requests[1].starts_with("POST /moved HTTP/1.1"));
    }

    #[tokio::test]
    async fn avatar_download_has_one_total_deadline_despite_arriving_chunks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}/avatar", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = [0; 4096];
            let size = stream.read(&mut request).await.expect("request");
            assert!(size > 0);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("header");
            for _ in 0..20 {
                if stream.write_all(b"1\r\nx\r\n").await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });
        let result = ArtifactDownloadClient::download_avatar(
            &TlsPolicy::default(),
            &endpoint,
            1024,
            Duration::from_millis(80),
        )
        .await;
        assert_eq!(result, Err(ArtifactDownloadError::TimedOut));
        server.abort();
    }

    #[tokio::test]
    async fn avatar_download_bounds_declared_and_streamed_sizes() {
        for response in [
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n9\r\n123456789\r\n0\r\n\r\n",
        ] {
            let (endpoint, _) = test_server(response).await;
            let error = ArtifactDownloadClient::download_avatar(
                &TlsPolicy::default(),
                &endpoint,
                8,
                Duration::from_secs(180),
            )
            .await
            .expect_err("avatar limit");
            assert!(matches!(
                error,
                ArtifactDownloadError::InvalidResponse { .. }
            ));
        }
        let (endpoint, _) = test_server("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nok\r\n0\r\n\r\n").await;
        let client = ArtifactDownloadClient::new().expect("client");
        assert_eq!(
            ArtifactDownloadClient::download_avatar(
                &TlsPolicy::default(),
                &endpoint,
                8,
                Duration::from_secs(180)
            )
            .await
            .expect("unknown size"),
            b"ok"
        );
        assert!(matches!(
            client
                .open_https(&endpoint, 0, 2)
                .await
                .expect_err("strict artifact"),
            ArtifactDownloadError::InvalidRequest { .. }
        ));
    }

    #[tokio::test]
    async fn a_raised_response_cap_admits_large_media() {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_RESPONSE_BYTES + 1
        );
        let (endpoint, _) = test_server(&header).await;
        let error = client()
            .with_max_response_bytes(16)
            .post_json(
                &endpoint,
                "/large",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect_err("still over the lowered cap");
        assert_eq!(error, JsonClientError::ResponseTooLarge);
        let body = "a".repeat(9 * 1024 * 1024);
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (endpoint, _) = test_server(response).await;
        let response = client()
            .with_max_response_bytes(16 * 1024 * 1024)
            .post_json(
                &endpoint,
                "/audio",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect("large media response");
        assert_eq!(response.body.len(), body.len());
    }

    #[tokio::test]
    async fn rejects_response_over_the_buffer_limit_and_redacts_debug() {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_RESPONSE_BYTES + 1
        );
        let (endpoint, _) = test_server(&header).await;
        let error = client()
            .post_json(
                &endpoint,
                "/large",
                b"{}".to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect_err("oversized response");
        assert_eq!(error, JsonClientError::ResponseTooLarge);
        assert!(!format!("{error:?}").contains("canary"));
        let auth = JsonAuth::Bearer(SecretValue::new("secret-canary").expect("secret"));
        assert!(!format!("{auth:?}").contains("secret-canary"));
        let response = JsonResponse {
            status: 200,
            body: b"prompt-canary".to_vec(),
            request_id: Some("header-canary".to_owned()),
            retry_after: Some("retry-canary".to_owned()),
            content_type: None,
        };
        let debug = format!("{response:?}");
        assert!(!debug.contains("prompt-canary"));
        assert!(!debug.contains("header-canary"));
        assert!(!debug.contains("retry-canary"));
    }

    #[test]
    fn allows_plain_http_hosts_and_rejects_userinfo_and_encoded_separators() {
        assert_eq!(
            build_url("http://192.168.1.20:1234", "/v1/chat/completions")
                .expect("LAN http endpoint")
                .as_str(),
            "http://192.168.1.20:1234/v1/chat/completions"
        );
        assert!(matches!(
            build_url("https://user:pass@example.com", "/chat"),
            Err(JsonClientError::InvalidUrl { .. })
        ));
        assert!(matches!(
            build_url("https://example.com", "/chat%2F..%2Fadmin"),
            Err(JsonClientError::InvalidUrl { .. })
        ));
        assert_eq!(
            build_url("http://localhost", "/chat")
                .expect("loopback")
                .path(),
            "/chat"
        );
        assert_eq!(
            build_url("https://example.com/v1", "/chat")
                .expect("base path join")
                .path(),
            "/v1/chat"
        );
        assert_eq!(
            build_url("https://example.com/v1/", "/chat")
                .expect("trim base slash")
                .path(),
            "/v1/chat"
        );
        assert!(matches!(
            build_url("https://example.com/v1", "/../chat"),
            Err(JsonClientError::InvalidUrl { .. })
        ));
        assert!(matches!(
            build_url("https://example.com/v1/../", "/chat"),
            Err(JsonClientError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn hugging_face_urls_must_be_https_and_the_token_stays_on_its_origin() {
        assert!(https_url("http://huggingface.co/a/b/resolve/main/f").is_err());
        assert!(https_url("https://user@huggingface.co/a").is_err());
        assert!(https_url("https://huggingface.co/a#x").is_err());
        let endpoint = https_url("https://huggingface.co").expect("endpoint");
        let file = https_url("https://huggingface.co/a/b/resolve/main/f").expect("file");
        assert!(same_origin(&file, &endpoint));
        for other in [
            "https://huggingface.co.evil.test/a",
            "https://evil.test/a",
            "https://huggingface.co:8443/a",
        ] {
            assert!(!same_origin(&https_url(other).expect("url"), &endpoint));
        }
    }

    #[test]
    fn artifact_ranges_require_coherent_pinned_totals() {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_RANGE,
            header::HeaderValue::from_static("bytes 5-9/10"),
        );
        assert_eq!(parse_content_range(&headers, 10), Ok(5));
        assert!(matches!(
            parse_content_range(&headers, 11),
            Err(ArtifactDownloadError::InvalidResponse { .. })
        ));
        headers.insert(
            header::CONTENT_RANGE,
            header::HeaderValue::from_static("bytes 9-5/10"),
        );
        assert!(matches!(
            parse_content_range(&headers, 10),
            Err(ArtifactDownloadError::InvalidResponse { .. })
        ));
    }

    #[tokio::test]
    async fn account_headers_override_auth_and_static_headers_like_legacy() {
        let (endpoint, request) =
            test_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").await;
        let secret = |name: &str, value: &str| JsonSecretHeader {
            name: HeaderName::new(name).expect("header"),
            value: SecretValue::new(value).expect("secret"),
        };
        client()
            .post_json(
                &endpoint,
                "/chat?api-version=2024-10-21",
                b"{}".to_vec(),
                &[
                    JsonStaticHeader {
                        name: "accept",
                        value: "application/json",
                    },
                    JsonStaticHeader {
                        name: "user-agent",
                        value: "LettuceAI",
                    },
                ],
                JsonAuth::Bearer(SecretValue::new("key").expect("secret")),
                vec![
                    secret("User-Agent", "rp-proxy"),
                    secret("Authorization", "Basic abc"),
                    secret("X-Title", "Mine"),
                    secret("Content-Type", "text/plain"),
                ],
                RequestPolicy::GENERATION,
            )
            .await
            .expect("request");
        let raw = String::from_utf8(request.await.expect("request")).expect("utf8");
        let head = raw.to_ascii_lowercase();
        assert!(
            head.starts_with("post /chat?api-version=2024-10-21 "),
            "{raw}"
        );
        assert!(head.contains("user-agent: rp-proxy"));
        assert!(!head.contains("user-agent: lettuceai"));
        assert!(head.contains("authorization: basic abc"));
        assert!(!head.contains("bearer key"));
        assert!(head.contains("x-title: mine"));
        assert_eq!(head.matches("x-title:").count(), 1);
        assert!(head.contains("content-type: application/json"));
        assert!(head.contains("accept: application/json"));

        let error = client()
            .post_json(
                "http://127.0.0.1:1",
                "/chat",
                b"{}".to_vec(),
                &[],
                JsonAuth::Header {
                    name: HeaderName::new("Content-Length").expect("header"),
                    value: SecretValue::new("x").expect("secret"),
                },
                Vec::new(),
                RequestPolicy::GENERATION,
            )
            .await
            .expect_err("transport header as auth");
        assert!(matches!(error, JsonClientError::InvalidRequest { .. }));
    }
}
