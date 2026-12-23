# lettuce-inference

Provider-neutral runtime pieces shared during active generations: the in-process stream and cancellation registry, Pure Mode content filtering, and inline thinking-tag parsing.

Nothing here touches SQLite, prompts, or HTTP. Wire codecs live in `lettuce-providers`, and durable turn/job state lives in `lettuce-conversations` and `lettuce-jobs`.

`InferenceRuntime` implements `InferenceRuntimePort`. `register_stream` opens a bounded 64-event channel that validates strictly increasing sequence numbers and applies backpressure directly to the provider adapter. `register_cancellation` maps a live `JobId` to its `CancellationToken` so `request_cancel` and `cancel_all` abort in-flight work.

`ContentFilter` (`content_filter.rs`, `content_lexicons.rs`, `pure_mode.rs`) implements Pure Mode. It normalizes text (homoglyphs/leet) and scores against the bundled English dictionary plus 24 LDNOOBW language lexicons auto-selected via `whatlang`. `PureModeRuntime` scans a rolling 500-byte window during streaming, and `PureModeInference` re-checks the complete final answer so nothing slips across window boundaries. When developer mode is on, redacted hits go into a volatile 200-entry ring buffer.

`thinking.rs` splits inline reasoning from visible text (`ThinkingTagParser` for streams, `split_thinking_tags` for complete text). It handles `<think>`, `<thinking>`, `<reason>`, `<reasoning>`, Gemma channel markers (`<|channel>thought ... <channel|>`), and Muse recipient messages (`to=self`).
