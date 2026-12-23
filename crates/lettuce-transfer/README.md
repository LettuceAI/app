# lettuce-transfer

Portable data formats, encrypted full backups, legacy app migration, and single-item import/export (UEC 3, Character Cards, World Info, JSONL chats, prompts, models).

This crate reads, validates, and plans transfers without owning live state. SQLite adapters live in `lettuce-database`, media storage in `lettuce-media`, secrets in `lettuce-settings`, and job/command orchestration in `lettuce-app`.

## Encrypted backup (v2)

`backup/` implements the version 2 streamed backup format (no compression, avoiding zip-bomb and path-traversal issues). A plaintext header holds magic, Argon2id params/salt (64 MiB, t=3, p=4), format version, creation time, and app version. Every section is encrypted in 1 MiB chunks with XChaCha20-Poly1305 bound to the header hash and section index, followed by an encrypted manifest and plaintext footer.

Backups capture every user-owned domain, encrypted secrets, ready media blobs, and protected conversation artifacts. On export, `lettuce-database` reads a consistent `ProviderBackupGraph`, `canonicalize_and_validate` checks cross-domain invariants, and blobs/artifacts stream one at a time while pinned against GC. On restore (`restore/`), the full archive is authenticated and validated before touching live data, blobs/artifacts stage into a confined workspace, provider secrets are rebound to fresh `SecretRef`s so previous databases keep their keys, and everything writes into a brand-new empty SQLite database before cutover.

## Legacy import and single-item files

`legacy/` handles migration from both live legacy SQLite databases (v92-v96) and legacy v1 encrypted ZIPs through a shared compatibility planner and seal. Damaged or orphaned legacy rows are repaired or skipped with explicit notices rather than failing the whole import, and materialization runs in idempotent stages with deterministic destination IDs.

`files/` reads and writes single items. UEC 3 (`schema.name = "UEC"`, `3.0`) handles characters, personas, lorebooks, prompts, standalone starters, and portable model profiles with a deduplicated BLAKE3 asset table and no chat-learned companion state. Compatibility readers also cover UEC v1/v2, Character Card V1/V2/V3 PNG/JSON, SillyTavern World Info, USC 1.0, and JSONL chat transcripts.
