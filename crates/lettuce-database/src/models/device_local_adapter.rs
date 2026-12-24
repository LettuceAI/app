use std::path::Path;

use lettuce_settings::GlobalSettingsStoreError;
use rusqlite::{OptionalExtension, TransactionBehavior};

use crate::{Database, DatabaseError};

const DEVICE_LOCAL_TABLES: &[&str] = &["installed_whisper_models", "backups_index"];

impl Database {
    /// Copies device-local state from the previous database file: installed
    /// Whisper model manifests; the models folder unless the new file names
    /// one; the local LoRA library,
    /// the local generation metrics, the app shell's install state and the
    /// device settings unless the new file already has them (an imported
    /// legacy install's); each day of app usage, keeping the larger active
    /// time where both files have the day, as the legacy import does; and the
    /// discovered voices and
    /// llama.cpp runtime reports of audio providers and models that exist in
    /// this database. On desktop a backup without stable-diffusion.cpp
    /// also keeps the device's local image model registrations.
    ///
    /// A LoRA path both files have keeps the more recently updated row, the
    /// rule the legacy import uses; a previous metrics row is skipped when the new file has one with its id
    /// or with the same `created_at`, `model_path` and `summary_json` (the
    /// same legacy generation imported again under an attempt id derived from
    /// a different source fingerprint).
    ///
    /// The sync device identity, journal, frontiers and conflicts stay
    /// behind: the restored file joins sync as a new device whose first scan
    /// journals its state as inserts stamped with each snapshot's own
    /// `updated_at`, so peers never receive the restore as deletes and keep
    /// their newer edits over older restored versions.
    pub fn carry_device_local_state_from(&self, previous: &Path) -> Result<(), DatabaseError> {
        let previous = previous
            .to_str()
            .ok_or_else(|| rusqlite::Error::InvalidPath(previous.to_path_buf()))?;
        let mut connection = self.connection()?;
        connection.execute("ATTACH DATABASE ?1 AS previous", [read_only_uri(previous)])?;
        let copied = (|| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for table in DEVICE_LOCAL_TABLES {
                transaction.execute(
                    &format!("INSERT INTO main.{table} SELECT * FROM previous.{table}"),
                    [],
                )?;
            }
            transaction.execute(
                "INSERT INTO main.image_loras (
                    path, filename, bytes_on_disk, modified_at, sha256, keywords,
                    keyword_source, architecture, architecture_source, created_at, updated_at
                 )
                 SELECT path, filename, bytes_on_disk, modified_at, sha256, keywords,
                        keyword_source, architecture, architecture_source, created_at, updated_at
                   FROM previous.image_loras WHERE true
                 ON CONFLICT(path) DO UPDATE SET
                    filename = excluded.filename,
                    bytes_on_disk = excluded.bytes_on_disk,
                    modified_at = excluded.modified_at,
                    sha256 = excluded.sha256,
                    keywords = excluded.keywords,
                    keyword_source = excluded.keyword_source,
                    architecture = excluded.architecture,
                    architecture_source = excluded.architecture_source,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at
                 WHERE excluded.updated_at > image_loras.updated_at",
                [],
            )?;
            transaction.execute(
                "INSERT OR IGNORE INTO main.llm_generation_metrics
                 SELECT carried.* FROM previous.llm_generation_metrics carried
                 WHERE NOT EXISTS (
                    SELECT 1 FROM main.llm_generation_metrics held
                    WHERE held.created_at = carried.created_at
                      AND held.model_path IS carried.model_path
                      AND held.summary_json = carried.summary_json
                 )",
                [],
            )?;
            let conflicting_receipt: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM previous.api_operation_receipts old JOIN main.api_operation_receipts held
                    ON old.command=held.command AND old.client_operation_id=held.client_operation_id
                    WHERE old.request_digest<>held.request_digest OR old.result_json<>held.result_json)", [], |row| row.get(0),
            )?;
            if conflicting_receipt {
                return Err(rusqlite::Error::InvalidQuery);
            }
            transaction.execute("INSERT OR IGNORE INTO main.api_operation_receipts SELECT * FROM previous.api_operation_receipts", [])?;
            transaction.execute(
                "INSERT OR IGNORE INTO main.device_ui_state SELECT * FROM previous.device_ui_state",
                [],
            )?;
            transaction.execute(
                "INSERT OR IGNORE INTO main.device_settings SELECT * FROM previous.device_settings",
                [],
            )?;
            transaction.execute(
                "UPDATE main.device_settings
                    SET settings_json = json_set(
                        settings_json,
                        '$.llm_models_dir',
                        (SELECT json_extract(settings_json, '$.llm_models_dir') FROM previous.device_settings WHERE id = 1)
                    )
                  WHERE id = 1
                    AND json_extract(settings_json, '$.llm_models_dir') IS NULL
                    AND (SELECT json_extract(settings_json, '$.llm_models_dir') FROM previous.device_settings WHERE id = 1) IS NOT NULL",
                [],
            )?;
            transaction.execute(
                "UPDATE main.device_settings SET settings_json=json_set(settings_json, '$.retained_model_roots',
                    json((SELECT json_extract(settings_json, '$.retained_model_roots') FROM previous.device_settings WHERE id=1)))
                 WHERE id=1 AND (SELECT json_extract(settings_json, '$.retained_model_roots') FROM previous.device_settings WHERE id=1) IS NOT NULL",
                [],
            )?;
            transaction.execute(
                "INSERT INTO main.app_usage_days (day, active_ms, updated_at)
                 SELECT day, active_ms, updated_at FROM previous.app_usage_days WHERE true
                 ON CONFLICT(day) DO UPDATE SET
                    active_ms = max(app_usage_days.active_ms, excluded.active_ms),
                    updated_at = max(app_usage_days.updated_at, excluded.updated_at)",
                [],
            )?;
            transaction.execute(
                "INSERT INTO main.discovered_tts_voices SELECT * FROM previous.discovered_tts_voices WHERE provider_id IN (SELECT id FROM main.audio_providers)",
                [],
            )?;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            carry_local_diffusion_registrations(&transaction)?;
            transaction.execute(
                "INSERT INTO main.llama_runtime_reports SELECT report.* FROM previous.llama_runtime_reports report JOIN main.model_profiles model ON model.id = report.model_profile_id AND model.external_model_id = report.model_path",
                [],
            )?;
            transaction.commit()
        })();
        connection.execute("DETACH DATABASE previous", [])?;
        copied.map_err(DatabaseError::from)
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn carry_local_diffusion_registrations(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let kind = lettuce_models::LOCAL_DIFFUSION_PROVIDER_KIND;
    let restored: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.provider_accounts WHERE provider_kind = ?1 AND protocol = 'stable_diffusion')",
        [kind],
        |row| row.get(0),
    )?;
    if restored {
        return Ok(());
    }

    transaction.execute(
        "INSERT INTO main.provider_accounts SELECT * FROM previous.provider_accounts
         WHERE provider_kind = ?1 AND protocol = 'stable_diffusion'
         ON CONFLICT DO NOTHING",
        [kind],
    )?;
    transaction.execute(
        "INSERT INTO main.model_profiles SELECT model.* FROM previous.model_profiles model
         JOIN main.provider_accounts account ON account.id = model.provider_account_id
         WHERE account.provider_kind = ?1 AND account.protocol = 'stable_diffusion'
         ON CONFLICT DO NOTHING",
        [kind],
    )?;
    Ok(())
}

fn read_only_uri(path: &str) -> String {
    let mut uri = String::from("file:");
    let drive_path = matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    if drive_path {
        uri.push('/');
    }
    // Encode backslashes in verbatim and UNC paths so SQLite receives the
    // native path without treating its leading separators as a URI authority.
    for byte in path.bytes() {
        if drive_path && byte == b'\\' {
            uri.push('/');
        } else if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
        {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro");
    uri
}

impl Database {
    /// Sets the patch's keys in this device's UI state in one transaction; a
    /// `null` value removes its key. Returns the state afterwards.
    pub fn patch_device_ui_state(
        &self,
        patch: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Map<String, serde_json::Value>, GlobalSettingsStoreError> {
        let mut connection =
            self.connection()
                .map_err(|error| GlobalSettingsStoreError::Storage {
                    reason: error.to_string(),
                })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT state_json FROM device_ui_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let mut state = match stored {
            Some(stored) => {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&stored)
                    .map_err(|error| GlobalSettingsStoreError::InvalidData {
                        reason: error.to_string(),
                    })?
            }
            None => serde_json::Map::new(),
        };
        for (key, value) in patch {
            if value.is_null() {
                state.remove(&key);
            } else {
                state.insert(key, value);
            }
        }
        crate::write_device_ui_state(&transaction, &state).map_err(|error| {
            GlobalSettingsStoreError::InvalidData {
                reason: error.to_string(),
            }
        })?;
        transaction
            .commit()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use lettuce_sync::LocalChangeJournal;
    use lettuce_types::{OperationId, TimestampMillis};

    use crate::Database;

    use super::read_only_uri;

    #[test]
    fn read_only_uris_encode_paths_and_normalize_windows_separators() {
        assert_eq!(
            read_only_uri("/home/a b/old.db"),
            "file:/home/a%20b/old.db?mode=ro"
        );
        assert_eq!(
            read_only_uri("C:\\Users\\a\\old.db"),
            "file:/C:/Users/a/old.db?mode=ro"
        );
        assert_eq!(
            read_only_uri(r"\\?\C:\Users\a b\old.db"),
            "file:%5C%5C%3F%5CC:%5CUsers%5Ca%20b%5Cold.db?mode=ro"
        );
        assert_eq!(
            read_only_uri(r"\\?\UNC\server\share\old.db"),
            "file:%5C%5C%3F%5CUNC%5Cserver%5Cshare%5Cold.db?mode=ro"
        );
        assert_eq!(
            read_only_uri(r"\\server\share\old.db"),
            "file:%5C%5Cserver%5Cshare%5Cold.db?mode=ro"
        );
    }

    #[test]
    fn a_ui_state_patch_sets_and_removes_keys_in_one_step() {
        use lettuce_settings::DeviceUiStateStore;
        let database = Database::open_in_memory().expect("database");
        let mut patch = serde_json::Map::new();
        patch.insert("a".into(), serde_json::json!(1));
        patch.insert("b".into(), serde_json::json!(2));
        database.patch_device_ui_state(patch).expect("first patch");
        let mut patch = serde_json::Map::new();
        patch.insert("a".into(), serde_json::Value::Null);
        patch.insert("c".into(), serde_json::json!(3));
        let state = database.patch_device_ui_state(patch).expect("second patch");
        assert_eq!(
            serde_json::Value::Object(state.clone()),
            serde_json::json!({"b": 2, "c": 3})
        );
        assert_eq!(database.load_device_ui_state().expect("state"), state);
    }

    #[test]
    fn install_ui_state_is_carried_unless_the_new_file_has_its_own() {
        use lettuce_settings::DeviceUiStateStore;
        let root = std::env::temp_dir().join(format!("device-ui-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        // The desktop host canonicalizes its data directory before opening it.
        let root = root.canonicalize().expect("canonical fixture root");
        let previous_path = root.join("previous.sqlite3");
        let previous = Database::open(&previous_path).expect("previous database");
        let state = |value: &str| {
            serde_json::json!({"lastSeenAppVersion": value})
                .as_object()
                .expect("state")
                .clone()
        };
        assert!(previous.load_device_ui_state().expect("empty").is_empty());
        previous
            .save_device_ui_state(state("1.0.0"))
            .expect("save previous state");
        use lettuce_usage::AppUsageRepository;
        previous
            .add_app_usage("2026-09-20", 1_000, TimestampMillis::new(1))
            .expect("usage");
        previous
            .add_app_usage("2026-09-20", 500, TimestampMillis::new(2))
            .expect("usage adds");
        assert_eq!(
            previous.add_app_usage("20-09-2026", 1, TimestampMillis::new(3)),
            Err(lettuce_usage::AppUsageError::InvalidDay)
        );
        let carried = Database::open(root.join("carried.sqlite3")).expect("carried database");
        carried
            .carry_device_local_state_from(&previous_path)
            .expect("carry");
        assert_eq!(
            carried.load_device_ui_state().expect("carried"),
            state("1.0.0")
        );
        assert_eq!(
            carried.app_usage_days().expect("carried usage"),
            vec![lettuce_usage::AppUsageDay {
                day: "2026-09-20".into(),
                active_ms: 1_500,
            }]
        );
        let imported = Database::open(root.join("imported.sqlite3")).expect("imported database");
        imported
            .save_device_ui_state(state("2.0.0"))
            .expect("imported state");
        imported
            .carry_device_local_state_from(&previous_path)
            .expect("carry");
        assert_eq!(
            imported.load_device_ui_state().expect("kept"),
            state("2.0.0")
        );

        use lettuce_settings::DeviceSettingsStore;
        let mut device = lettuce_settings::DeviceSettings {
            llm_models_dir: Some("/models".into()),
            retained_model_roots: lettuce_settings::RetainedModelRoots {
                whisper: Some("/moved/whisper".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        previous
            .update_device_settings(&|current| current.clone_from(&device))
            .expect("save device settings");
        device.llm_models_dir = Some("  ".into());
        assert!(
            previous
                .update_device_settings(&|current| current.clone_from(&device))
                .is_err()
        );
        let restored = Database::open(root.join("restored.sqlite3")).expect("restored database");
        restored
            .carry_device_local_state_from(&previous_path)
            .expect("carry");
        assert_eq!(
            restored
                .load_device_settings()
                .expect("retained roots")
                .retained_model_roots
                .whisper
                .as_deref(),
            Some("/moved/whisper")
        );
        assert_eq!(
            restored
                .load_device_settings()
                .expect("carried settings")
                .llm_models_dir
                .as_deref(),
            Some("/models")
        );
    }

    #[test]
    fn generation_metrics_the_new_file_already_has_are_kept() {
        let root = std::env::temp_dir().join(format!("device-metrics-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let previous_path = root.join("previous.sqlite3");
        let previous = Database::open(&previous_path).expect("previous database");
        for (id, summary) in [("gen-1", "previous"), ("gen-2", "previous")] {
            previous
                .record_llm_generation_metrics(
                    id,
                    None,
                    &serde_json::json!({ summary: true }),
                    &[],
                    1,
                )
                .expect("previous metrics");
        }
        let imported = Database::open(root.join("imported.sqlite3")).expect("imported database");
        imported
            .record_llm_generation_metrics(
                "gen-1",
                None,
                &serde_json::json!({"imported": true}),
                &[],
                1,
            )
            .expect("imported metrics");
        for (database, id) in [
            (&previous, "attempt-from-first-source"),
            (&imported, "attempt-from-second-source"),
        ] {
            database
                .record_llm_generation_metrics(
                    id,
                    Some("/models/a.gguf"),
                    &serde_json::json!({"completionTokens": 3}),
                    &[serde_json::json!({"t": 1})],
                    5,
                )
                .expect("the same legacy metric under a source-derived id");
        }
        imported
            .carry_device_local_state_from(&previous_path)
            .expect("carry");
        let mut ids = imported
            .llm_generation_metrics(None)
            .expect("list")
            .into_iter()
            .map(|metric| metric.id)
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["attempt-from-second-source", "gen-1", "gen-2"]);
        assert_eq!(
            imported
                .llm_generation_metric("gen-1")
                .expect("read")
                .expect("kept metric")
                .summary,
            serde_json::json!({"imported": true})
        );
        drop((previous, imported));
        std::fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn lora_paths_both_files_have_keep_the_more_recently_updated_row() {
        use lettuce_image_generation::sd_runtime::lora_library::{
            LoraArchitectureSource, LoraKeywordSource, LoraLibraryRepository, LoraRecord,
        };
        let root = std::env::temp_dir().join(format!("device-loras-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let lora = |path: &str, keyword: &str| LoraRecord {
            path: path.to_owned(),
            filename: "style.safetensors".to_owned(),
            bytes_on_disk: 1,
            modified_at: 1,
            sha256: None,
            keywords: vec![keyword.to_owned()],
            keyword_source: LoraKeywordSource::Manual,
            architecture: None,
            architecture_source: LoraArchitectureSource::None,
        };
        let previous_path = root.join("previous.sqlite3");
        let previous = Database::open(&previous_path).expect("previous database");
        for record in [
            lora("/loras/style.safetensors", "previous"),
            lora("/loras/ink.safetensors", "ink"),
        ] {
            previous
                .save_lora(&record, TimestampMillis::new(1))
                .expect("previous lora");
        }
        previous
            .save_lora(
                &lora("/loras/edited.safetensors", "edited later"),
                TimestampMillis::new(5),
            )
            .expect("previous edited lora");
        let imported = Database::open(root.join("imported.sqlite3")).expect("imported database");
        imported
            .save_lora(
                &lora("/loras/style.safetensors", "imported"),
                TimestampMillis::new(2),
            )
            .expect("imported lora");
        imported
            .save_lora(
                &lora("/loras/edited.safetensors", "stale"),
                TimestampMillis::new(2),
            )
            .expect("imported stale lora");
        imported
            .carry_device_local_state_from(&previous_path)
            .expect("carry");
        assert_eq!(
            imported
                .lora("/loras/style.safetensors")
                .expect("read")
                .expect("kept lora")
                .keywords,
            vec!["imported".to_owned()]
        );
        assert_eq!(
            imported
                .lora("/loras/edited.safetensors")
                .expect("read")
                .expect("edited lora")
                .keywords,
            vec!["edited later".to_owned()]
        );
        assert!(
            imported
                .lora("/loras/ink.safetensors")
                .expect("read")
                .is_some()
        );
        drop((previous, imported));
        std::fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn restored_database_joins_sync_as_a_new_device_with_an_empty_journal() {
        let root = std::env::temp_dir().join(format!("device-local-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let previous_path = root.join("previous.sqlite3");
        let previous = Database::open(&previous_path).expect("previous database");
        let device = previous
            .local_device_id(TimestampMillis::new(1))
            .expect("previous device");
        let changes = previous
            .journal_current_state(TimestampMillis::new(1))
            .expect("previous journal");
        assert!(changes > 0);
        let restored = Database::open(root.join("restored.sqlite3")).expect("restored database");
        restored
            .carry_device_local_state_from(&previous_path)
            .expect("carry device-local state");
        let journal_rows = |database: &Database| -> i64 {
            database
                .connection()
                .expect("database lock")
                .query_row("SELECT COUNT(*) FROM sync_changes", [], |row| row.get(0))
                .expect("journal rows")
        };
        assert_eq!(journal_rows(&restored), 0);
        assert_ne!(
            restored
                .local_device_id(TimestampMillis::new(2))
                .expect("restored device"),
            device
        );
        drop((previous, restored));
        std::fs::remove_dir_all(root).expect("remove fixture");
    }
}
