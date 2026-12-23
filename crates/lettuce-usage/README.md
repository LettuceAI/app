# lettuce-usage

Immutable inference usage ledgers, cost records, request cost calculation, usage reporting/CSV export, and daily app-time counters.

`lettuce-database` implements the repository traits here, `lettuce-app` records events from chat turns and background jobs, and `lettuce-conversations` defines the raw `InferenceUsage` counter struct.

A few rules hold everywhere in this crate:
- Usage events, job dispatches, and cost bases are write-once. Exact retries replay; changed evidence conflicts.
- Missing counters stay `None` and are never turned into `0`.
- Raw provider counters and calculated USD costs are stored separately. `UsageCostBasis` freezes the exact prices used when a cost was computed so historical reports never recalculate from live prices.

`UsageLedger` stores one terminal `UsageEvent` per generation attempt (carrying an immutable `live` or `legacy_import` origin and optional frozen display metadata). `JobUsageLedger` stores one `JobInferenceUsage` per actual provider call made by background jobs, admitted before dispatch and settled before response validation so retries and failures are all accounted for.

`pricing.rs` and `openrouter.rs` compute USD costs from model pricing and OpenRouter generation/endpoint metadata. `UsageReportRepository` queries all charges in one snapshot without double-counting overlapping conversation aggregates and job dispatches, computes timezone-aware daily stats, and writes the 30-column CSV export. Clearing usage writes `UsageTombstone` proofs so sync and backups keep valid references without keeping cleared counters.

`AppUsageRepository` tracks active app time per local calendar day (`YYYY-MM-DD`). It stays device-local (included in backups, not synced).
