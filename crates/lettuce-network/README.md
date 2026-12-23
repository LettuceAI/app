# lettuce-network

All outbound HTTP in the workspace goes through this crate. It is the only crate allowed to depend on `reqwest`, keeping timeouts, size caps, redirects, TLS, and credential handling in one place.

The crate doesn't know anything about AI providers. Callers pass an endpoint, path, headers, and `JsonAuth`, and interpret the status and response body themselves.

There are three clients:
- `JsonClient` for provider APIs (buffered GET/POST/DELETE and streamed POST). Timeouts and retries are chosen via `RequestTimeout` (`Generation`, `GenerationOnce`, `Probe`, `Browse`, `Transfer`). Streamed POSTs only retry before headers arrive; once a `JsonResponseStream` is returned, chunks are pulled on demand with socket backpressure and dropping the stream cancels the request.
- `BulkHttpClient` for image generation (64 MiB requests, 256 MiB responses, 30-minute timeout, no retries).
- `ArtifactDownloadClient` for large resumable downloads (`open_hugging_face`, `open_https`, `probe_https_size`, `read_hugging_face_prefix`, `download_avatar`). Pinned artifact calls require HTTPS, validate `Content-Range` and expected size, and keep Hugging Face and CivitAI tokens scoped to their hosts.

`build_url` rejects path traversal, encoded separators, userinfo, and fragments; plain HTTP is allowed for LAN servers. Credentials live in `SecretValue`, are applied per request, and are never forwarded across host redirects or HTTPS-to-HTTP downgrades.

TLS combines OS roots, webpki roots, and user-imported PEM bundles from `TlsPolicy`. `reload_tls` swaps the underlying clients atomically across clones. Invalid stored certificates are skipped at runtime while new imports are strictly rejected. `Debug` output and stream-error logs never include bodies, URLs, or credentials.
