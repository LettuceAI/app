# lettuce-media

Content-addressed storage for user media: physical blobs, logical assets, header sniffing on ingest, sync chunk transfer, backup installation, and garbage collection.

Callers only ever see `AssetId`, `MediaBlobId`, and descriptor-backed readers. Disk access goes through `lettuce-platform` and catalog rows live in `lettuce-database`.

Physical content (`MediaBlob`) and user-facing records (`MediaAsset`) are separate. A blob is deduplicated by BLAKE3 `ContentHash` and tracks whether its bytes are `Staged`, `Ready`, `Quarantined`, or `Missing`. Multiple assets can point at the same blob with their own `AssetKind`, `AssetOrigin`, `RetentionClass` (`Persistent`, `Library`, or `Temporary { expires_at }`), and bounded provenance.

Files live under `objects/<hex[0..2]>/<hex[2..4]>/<hash>`. Sync and backup partials use separate `sync/` and `restore/` directories so they don't step on each other. Existing objects are never overwritten.

On ingest (`LocalMediaBlobStore::ingest`, `ingest_with_id`, `ingest_with_commit`), input is capped at 2 GiB and sniffed from bounded headers without full decoding (PNG, JPEG, GIF, WebP up to 100M pixels, WAV, Ogg, FLAC, M4A, MP3, PDF 1.0-1.7/2.0, or valid UTF-8 text). After checking MIME agreement, bytes are hashed, committed create-new under the lifecycle lock, and registered in the catalog.

`release_blob`, `remove_released_objects`, and `sweep_orphan_objects` handle cleanup under the same lifecycle lock. `pin_media_objects` holds a `MediaObjectPin` during backup export and restore so objects aren't deleted mid-operation. `LocalSyncMediaStore` serves 1 MiB chunks by hash and reassembles resumable partials with hash verification.
