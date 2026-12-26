-- An image the user deleted keeps its asset over a stand-in blob, so the proof
-- of its import no longer matches it when a backup is restored.
DROP TRIGGER legacy_import_media_completion_guard;

CREATE TRIGGER legacy_import_media_completion_guard
BEFORE INSERT ON legacy_import_media_completions
WHEN NOT EXISTS (
    SELECT 1
    FROM legacy_import_assignments AS assignment
    JOIN legacy_import_runs AS run ON run.id = assignment.run_id
    JOIN media_assets AS asset ON asset.id = NEW.destination_asset_id
    JOIN media_blobs AS blob ON blob.id = NEW.blob_id
    WHERE assignment.run_id = NEW.run_id
      AND assignment.source_kind = 'media'
      AND assignment.source_key = NEW.relative_path
      AND assignment.destination_id = NEW.destination_asset_id
      AND assignment.expected_byte_len = NEW.byte_len
      AND assignment.expected_content_hash = NEW.content_hash
      AND run.status IN ('admitted','importing')
      AND asset.blob_id = NEW.blob_id
      AND blob.content_hash = NEW.content_hash
      AND blob.byte_size = NEW.byte_len
      AND blob.state = 'ready'
)
AND NOT (
    legacy_media_proof_restore_allowed() = 1
    AND EXISTS (
        SELECT 1 FROM legacy_import_assignments AS assignment
        JOIN legacy_import_runs AS run ON run.id = assignment.run_id
        WHERE assignment.run_id = NEW.run_id
          AND assignment.source_kind = 'media'
          AND assignment.source_key = NEW.relative_path
          AND assignment.destination_id = NEW.destination_asset_id
          AND assignment.expected_byte_len = NEW.byte_len
          AND assignment.expected_content_hash = NEW.content_hash
          AND run.status IN ('admitted','importing')
    )
    AND NOT EXISTS (
        SELECT 1 FROM media_assets
        WHERE id = NEW.destination_asset_id AND blob_id <> NEW.blob_id
          AND blob_id NOT IN (
              SELECT id FROM media_blobs
              WHERE content_hash = '5a4b80f6b6b0a047b38e500b0670c76ad719a112ece351352c4ba793b9bc8501'
          )
    )
    AND NOT EXISTS (
        SELECT 1 FROM media_blobs WHERE id = NEW.blob_id
        AND (content_hash <> NEW.content_hash OR byte_size <> NEW.byte_len)
    )
)
BEGIN
    SELECT RAISE(ABORT, 'legacy import media completion is invalid');
END;
