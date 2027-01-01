use lettuce_models::{ModelRepositoryError, ProviderAccount};
use lettuce_settings::{DeviceSettings, SecretOwnerId, SecretRecord, TrustedCertificate};
use lettuce_speech::{AudioProvider, AudioProviderConfig};
use lettuce_types::{
    AudioProviderId, ModelProfileId, ProviderAccountId, Revision, TimestampMillis,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{ApiOperationError, ApiOperationTransaction, Database};

/// Derives a deterministic linked audio provider id from a provider account id
/// so every synced device computes the same identity.
#[must_use]
pub fn linked_audio_provider_id(account_id: ProviderAccountId) -> AudioProviderId {
    AudioProviderId::from_uuid(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("lettuce-linked-audio-provider:{account_id}").as_bytes(),
    ))
}

fn linked_audio_secret_owner_id(account_id: ProviderAccountId) -> SecretOwnerId {
    SecretOwnerId::from_uuid(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("lettuce-linked-audio-owner:{account_id}").as_bytes(),
    ))
}

fn linked_audio_provider_spec(account: &ProviderAccount) -> Option<(AudioProviderConfig, String)> {
    match account.provider_kind.to_ascii_lowercase().as_str() {
        "openrouter" => Some((
            AudioProviderConfig::OpenRouter {
                provider_account_id: account.id,
            },
            account.label.clone(),
        )),
        "nanogpt" => Some((
            AudioProviderConfig::NanoGpt {
                provider_account_id: account.id,
            },
            account.label.clone(),
        )),
        "gemini" | "google" | "google-gemini" => Some((
            AudioProviderConfig::GeminiAudio {
                provider_account_id: account.id,
            },
            if ["gemini", "google gemini", "google ai studio (gemini)"]
                .iter()
                .any(|label| account.label.eq_ignore_ascii_case(label))
            {
                "Google AI Studio TTS".to_owned()
            } else {
                account.label.clone()
            },
        )),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CertificateImportError {
    #[error(transparent)]
    Model(#[from] ModelRepositoryError),
    #[error("certificate is already imported")]
    AlreadyImported { certificate_id: uuid::Uuid },
}

impl From<ApiOperationError> for ModelRepositoryError {
    fn from(error: ApiOperationError) -> Self {
        match error {
            ApiOperationError::Conflict => Self::StaleRevision,
            ApiOperationError::InvalidData { reason } => Self::InvalidData {
                reason: reason.to_owned(),
            },
            ApiOperationError::Storage { reason } => Self::Storage {
                reason: reason.to_owned(),
            },
        }
    }
}

impl Database {
    pub fn stage_provider_secret(&self, record: &SecretRecord) -> Result<(), ModelRepositoryError> {
        self.connection().map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?.execute(
            "INSERT OR IGNORE INTO provider_secret_gc(reference,purpose_json,state) VALUES (?1,?2,'staged')",
            params![record.reference.to_string(), serde_json::to_string(&record.purpose).map_err(|error| ModelRepositoryError::InvalidData { reason: error.to_string() })?],
        ).map_err(crate::model_error)?;
        Ok(())
    }

    pub fn provider_secret_cleanup(&self) -> Result<Vec<SecretRecord>, ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let rows = connection.prepare("SELECT reference,purpose_json FROM provider_secret_gc WHERE state != 'live' ORDER BY reference").map_err(crate::model_error)?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).map_err(crate::model_error)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(crate::model_error)?;
        let accounts =
            crate::sync_ids(&connection, "provider_accounts").map_err(crate::model_error)?;
        let mut live = std::collections::BTreeSet::new();
        for id in accounts {
            if let Some(account) = crate::sync_load_provider_account(&connection, &id)? {
                live.extend(
                    account_secret_records(&account)
                        .into_iter()
                        .map(|record| record.reference),
                );
            }
        }
        rows.into_iter()
            .map(|(reference, purpose)| {
                Ok(SecretRecord::new(
                    crate::secret_ref_from_text(reference).map_err(crate::model_error)?,
                    serde_json::from_str(&purpose).map_err(|error| {
                        ModelRepositoryError::InvalidData {
                            reason: error.to_string(),
                        }
                    })?,
                ))
            })
            .filter_map(|record| match record {
                Ok(record) if live.contains(&record.reference) => None,
                value => Some(value),
            })
            .collect()
    }

    pub fn provider_secret_is_retired(
        &self,
        record: &SecretRecord,
    ) -> Result<bool, ModelRepositoryError> {
        self.connection().map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?.query_row("SELECT EXISTS(SELECT 1 FROM provider_secret_gc WHERE reference=?1 AND state='retired')", [record.reference.to_string()], |row| row.get(0)).map_err(crate::model_error)
    }

    pub fn provider_secret_cleanup_done(
        &self,
        record: &SecretRecord,
    ) -> Result<(), ModelRepositoryError> {
        self.connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?
            .execute(
                "DELETE FROM provider_secret_gc WHERE reference=?1 AND state != 'live'",
                [record.reference.to_string()],
            )
            .map_err(crate::model_error)?;
        Ok(())
    }

    pub fn certificates_with_revision(
        &self,
    ) -> Result<(Vec<TrustedCertificate>, Revision), ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let (settings, revision) = device_in(&connection)?;
        Ok((settings.trusted_certificates, revision))
    }
}

pub fn account_secret_records(account: &ProviderAccount) -> Vec<SecretRecord> {
    use lettuce_settings::SecretPurpose;
    let mut result = Vec::new();
    if let Some(reference) = account.api_key_ref {
        result.push(SecretRecord::new(
            reference,
            SecretPurpose::ProviderApiKey {
                owner: account.secret_owner_id,
            },
        ));
    }
    for header in &account.secret_headers {
        result.push(SecretRecord::new(
            header.secret_ref,
            SecretPurpose::ProviderSecretHeader {
                owner: account.secret_owner_id,
                name: header.name.clone(),
            },
        ));
    }
    if let lettuce_models::ProviderConfig::Ollama(config) = &account.config
        && let Some(reference) = config.sprout.as_ref().and_then(|sprout| sprout.api_key_ref)
    {
        result.push(SecretRecord::new(
            reference,
            SecretPurpose::SproutApiKey {
                owner: account.secret_owner_id,
            },
        ));
    }
    result
}

fn retire(connection: &Connection, account: &ProviderAccount) -> Result<(), ModelRepositoryError> {
    for record in account_secret_records(account) {
        connection.execute("INSERT INTO provider_secret_gc(reference,purpose_json,state) VALUES (?1,?2,'retired') ON CONFLICT(reference) DO UPDATE SET state='retired'", params![record.reference.to_string(), serde_json::to_string(&record.purpose).map_err(|error| ModelRepositoryError::InvalidData { reason: error.to_string() })?]).map_err(crate::model_error)?;
    }
    Ok(())
}

impl ApiOperationTransaction<'_, '_> {
    pub fn save_provider_account(
        &self,
        mut account: ProviderAccount,
        expected: Option<Revision>,
    ) -> Result<ProviderAccount, ModelRepositoryError> {
        let stored = crate::sync_load_provider_account(self.transaction, &account.id.to_string())?;
        match (&stored, expected) {
            (None, None) => {}
            (Some(stored), Some(expected))
                if stored.revision == expected
                    && stored.secret_owner_id == account.secret_owner_id =>
            {
                account.revision =
                    expected
                        .next()
                        .map_err(|error| ModelRepositoryError::Storage {
                            reason: error.to_string(),
                        })?;
                account.created_at = stored.created_at;
                retire(self.transaction, stored)?;
            }
            _ => return Err(ModelRepositoryError::StaleRevision),
        }
        crate::sync_upsert_provider_account(self.transaction, &account)?;
        if let Some((config, default_label)) = linked_audio_provider_spec(&account) {
            let audio_id = linked_audio_provider_id(account.id);
            let exists = self
                .transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
                    [audio_id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(crate::model_error)?;
            if !exists {
                let provider = AudioProvider {
                    id: audio_id,
                    secret_owner_id: linked_audio_secret_owner_id(account.id),
                    label: default_label,
                    api_key_ref: None,
                    config,
                    revision: Revision::INITIAL,
                    created_at: account.created_at,
                    updated_at: account.updated_at,
                };
                crate::media::tts_adapter::insert_audio_provider(self.transaction, &provider)
                    .map_err(|error| ModelRepositoryError::Storage {
                        reason: error.to_string(),
                    })?;
            }
        }
        for record in account_secret_records(&account) {
            self.transaction
                .execute(
                    "UPDATE provider_secret_gc SET state='live' WHERE reference=?1",
                    [record.reference.to_string()],
                )
                .map_err(crate::model_error)?;
        }
        Ok(account)
    }

    pub fn delete_provider_account(
        &self,
        id: ProviderAccountId,
        expected: Revision,
        delete_models: bool,
        at: TimestampMillis,
    ) -> Result<(Vec<String>, Vec<String>), ModelRepositoryError> {
        self.changes.settings_section("models");
        let account = crate::sync_load_provider_account(self.transaction, &id.to_string())?
            .ok_or(ModelRepositoryError::NotFound)?;
        if account.revision != expected {
            return Err(ModelRepositoryError::StaleRevision);
        }
        let ids = self
            .transaction
            .prepare(
                "SELECT id FROM model_profiles WHERE provider_account_id=?1 ORDER BY created_at,id",
            )
            .map_err(crate::model_error)?
            .query_map([id.to_string()], |row| {
                crate::parse_id::<ModelProfileId>(row.get(0)?)
            })
            .map_err(crate::model_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(crate::model_error)?;
        if !ids.is_empty() && !delete_models {
            return Err(ModelRepositoryError::AccountInUse(ids));
        }
        let mut characters = Vec::new();
        let mut groups = Vec::new();
        for model in ids {
            let (mut changed_characters, mut changed_groups) =
                delete_model_in(self.transaction, model, at)?;
            characters.append(&mut changed_characters);
            groups.append(&mut changed_groups);
        }
        if linked_audio_provider_spec(&account).is_some() {
            let audio_id = linked_audio_provider_id(account.id);
            let in_use_by_character = self
                .transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM characters WHERE voice_audio_provider_id=?1)",
                    [audio_id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(crate::model_error)?;
            if in_use_by_character {
                return Err(ModelRepositoryError::InUse(Vec::new()));
            }
            crate::catalog::character_adapter::clear_provider_voice_references_in(
                self.transaction,
                audio_id,
            )
            .map_err(crate::model_error)?;
            self.transaction
                .execute(
                    "DELETE FROM audio_providers WHERE id=?1",
                    [audio_id.to_string()],
                )
                .map_err(crate::model_error)?;
        }
        retire(self.transaction, &account)?;
        self.transaction
            .execute(
                "DELETE FROM provider_accounts WHERE id=?1",
                [id.to_string()],
            )
            .map_err(crate::model_error)?;
        characters.sort();
        characters.dedup();
        groups.sort();
        groups.dedup();
        Ok((characters, groups))
    }

    pub fn import_certificate(
        &self,
        certificate: TrustedCertificate,
    ) -> Result<(Vec<TrustedCertificate>, Revision), CertificateImportError> {
        let (mut settings, revision) = device_in(self.transaction)?;
        if let Some(existing) = settings
            .trusted_certificates
            .iter()
            .find(|held| held.pem.trim() == certificate.pem.trim())
        {
            return Err(CertificateImportError::AlreadyImported {
                certificate_id: existing.id,
            });
        }
        settings.trusted_certificates.push(certificate);
        self.changes.settings_section("device");
        write_certificates_in(self.transaction, &settings, revision)?;
        Ok((
            settings.trusted_certificates,
            revision
                .next()
                .map_err(|error| ModelRepositoryError::Storage {
                    reason: error.to_string(),
                })?,
        ))
    }

    pub fn remove_certificate(
        &self,
        id: uuid::Uuid,
        expected: Revision,
    ) -> Result<(Vec<TrustedCertificate>, Revision), ModelRepositoryError> {
        let (mut settings, revision) = device_in(self.transaction)?;
        if revision != expected {
            return Err(ModelRepositoryError::StaleRevision);
        }
        let before = settings.trusted_certificates.len();
        settings
            .trusted_certificates
            .retain(|certificate| certificate.id != id);
        if before == settings.trusted_certificates.len() {
            return Err(ModelRepositoryError::NotFound);
        }
        self.changes.settings_section("device");
        write_certificates_in(self.transaction, &settings, revision)?;
        Ok((
            settings.trusted_certificates,
            revision
                .next()
                .map_err(|error| ModelRepositoryError::Storage {
                    reason: error.to_string(),
                })?,
        ))
    }
}

fn device_in(connection: &Connection) -> Result<(DeviceSettings, Revision), ModelRepositoryError> {
    connection
        .query_row(
            "SELECT settings_json,revision FROM device_settings WHERE id=1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(crate::model_error)?
        .map(|(settings, revision)| {
            Ok((
                serde_json::from_str(&settings).map_err(|error| {
                    ModelRepositoryError::InvalidData {
                        reason: error.to_string(),
                    }
                })?,
                crate::to_revision(revision).map_err(crate::model_error)?,
            ))
        })
        .unwrap_or_else(|| Ok((DeviceSettings::default(), Revision::INITIAL)))
}

pub(crate) fn delete_model_in(
    connection: &Connection,
    id: ModelProfileId,
    at: TimestampMillis,
) -> Result<(Vec<String>, Vec<String>), ModelRepositoryError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM model_profiles WHERE id=?1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(crate::model_error)?;
    if !exists {
        return Err(ModelRepositoryError::NotFound);
    }
    let characters = connection
        .prepare("SELECT id FROM characters WHERE model_profile_id=?1 ORDER BY id")
        .map_err(crate::model_error)?
        .query_map([id.to_string()], |row| row.get::<_, String>(0))
        .map_err(crate::model_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(crate::model_error)?;
    let groups = connection.prepare("SELECT DISTINCT group_id FROM group_members WHERE model_profile_override_id=?1 ORDER BY group_id").map_err(crate::model_error)?.query_map([id.to_string()], |row| row.get::<_, String>(0)).map_err(crate::model_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(crate::model_error)?;
    connection.execute("UPDATE characters SET model_profile_id=NULL,defaults_json=json_set(defaults_json,'$.value.model_profile_id',NULL),revision=revision+1,updated_at=?2 WHERE model_profile_id=?1", params![id.to_string(), at.get()]).map_err(crate::model_error)?;
    for group in &groups {
        connection
            .execute(
                "UPDATE groups SET revision=revision+1,updated_at=?2 WHERE id=?1",
                params![group, at.get()],
            )
            .map_err(crate::model_error)?;
    }
    connection.execute("UPDATE group_members SET model_profile_override_id=NULL WHERE model_profile_override_id=?1", [id.to_string()]).map_err(crate::model_error)?;
    connection.execute("UPDATE app_settings SET default_model_profile_id=CASE WHEN default_model_profile_id=?1 THEN (SELECT id FROM model_profiles WHERE id!=?1 ORDER BY created_at,id LIMIT 1) ELSE default_model_profile_id END,dynamic_memory_model_profile_id=CASE WHEN dynamic_memory_model_profile_id=?1 THEN NULL ELSE dynamic_memory_model_profile_id END,group_speaker_model_profile_id=CASE WHEN group_speaker_model_profile_id=?1 THEN NULL ELSE group_speaker_model_profile_id END,revision=revision+1,updated_at=?2 WHERE default_model_profile_id=?1 OR dynamic_memory_model_profile_id=?1 OR group_speaker_model_profile_id=?1", params![id.to_string(), at.get()]).map_err(crate::model_error)?;
    crate::clear_deleted_settings_models(connection, |profile| profile == id)
        .map_err(crate::model_error)?;
    connection
        .execute("DELETE FROM model_profiles WHERE id=?1", [id.to_string()])
        .map_err(|error| match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.extended_code == 787 || code.extended_code == 1811 =>
            {
                ModelRepositoryError::InUse(Vec::new())
            }
            _ => crate::model_error(error),
        })?;
    Ok((characters, groups))
}

/// Records that deleting a model would detach or reassign.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelUsageRecord {
    pub characters: Vec<(String, String)>,
    pub groups: Vec<(String, String)>,
    pub default: bool,
    pub dynamic_memory: bool,
    pub group_speaker: bool,
}

impl Database {
    pub fn model_usage(
        &self,
        id: ModelProfileId,
    ) -> Result<ModelUsageRecord, ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let id = id.to_string();
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM model_profiles WHERE id=?1)",
                [&id],
                |row| row.get(0),
            )
            .map_err(crate::model_error)?;
        if !exists {
            return Err(ModelRepositoryError::NotFound);
        }
        let pairs = |sql: &str| -> Result<Vec<(String, String)>, ModelRepositoryError> {
            connection
                .prepare(sql)
                .map_err(crate::model_error)?
                .query_map([&id], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(crate::model_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(crate::model_error)
        };
        let characters =
            pairs("SELECT id,name FROM characters WHERE model_profile_id=?1 ORDER BY name,id")?;
        let groups = pairs(
            "SELECT g.id,g.name FROM groups g WHERE g.id IN (SELECT group_id FROM group_members WHERE model_profile_override_id=?1) ORDER BY g.name,g.id",
        )?;
        let (default, dynamic_memory, group_speaker) = connection
            .query_row(
                "SELECT COALESCE(default_model_profile_id=?1,0),COALESCE(dynamic_memory_model_profile_id=?1,0),COALESCE(group_speaker_model_profile_id=?1,0) FROM app_settings WHERE id=1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(crate::model_error)?
            .unwrap_or_default();
        Ok(ModelUsageRecord {
            characters,
            groups,
            default,
            dynamic_memory,
            group_speaker,
        })
    }
}

impl Database {
    pub fn remove_certificate_cas(
        &self,
        id: uuid::Uuid,
        expected: Revision,
    ) -> Result<(Vec<TrustedCertificate>, Revision), ModelRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(crate::model_error)?;
        let result = ApiOperationTransaction {
            command: "provider_certificate_remove",
            usage_delete_allowed: &self.usage_delete_allowed,
            changes: &self.changes,
            transaction: &transaction,
        }
        .remove_certificate(id, expected)?;
        transaction.commit().map_err(crate::model_error)?;
        Ok(result)
    }
}

fn write_certificates_in(
    connection: &Connection,
    settings: &DeviceSettings,
    expected: Revision,
) -> Result<(), ModelRepositoryError> {
    settings
        .validate()
        .map_err(|error| ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        })?;
    let encoded =
        serde_json::to_string(settings).map_err(|error| ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        })?;
    let changed = connection.execute("INSERT INTO device_settings(id,settings_json,updated_at,revision) VALUES (1,?1,?2,?3) ON CONFLICT(id) DO UPDATE SET settings_json=excluded.settings_json,updated_at=excluded.updated_at,revision=excluded.revision WHERE device_settings.revision=?4", params![encoded, crate::now().map_err(crate::model_error)?.get(), crate::to_i64(expected.next().map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?.get()).map_err(crate::model_error)?, crate::to_i64(expected.get()).map_err(crate::model_error)?]).map_err(crate::model_error)?;
    if changed != 1 {
        return Err(ModelRepositoryError::StaleRevision);
    }
    Ok(())
}

#[cfg(test)]
mod size_tests {
    #[test]
    fn oversized_device_settings_fail_the_foundation_constraint() {
        let database = crate::Database::open_in_memory().expect("database");
        assert!(database.connection().expect("connection").execute("INSERT INTO device_settings(id,settings_json,updated_at) VALUES(1,json_object('padding',hex(zeroblob(67108864))),0)", []).is_err());
    }
}
