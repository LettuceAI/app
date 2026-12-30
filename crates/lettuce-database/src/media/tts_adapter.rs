use std::{collections::BTreeMap, str::FromStr};

use lettuce_settings::{SecretOwnerId, SecretRef};
use lettuce_speech::{
    AudioProvider, AudioProviderConfig, AudioProviderKind, DiscoveredVoice,
    DiscoveredVoiceRepository, TtsConfigurationRepository, TtsConfigurationRepositoryError,
    UserVoice, VoiceDiscoveryRepositoryError,
};
use lettuce_types::{AudioProviderId, Revision, TimestampMillis, VoiceProfileId};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Database, decode_versioned, encode_versioned};

const AUDIO_PROVIDER_CONFIG_FORMAT_VERSION: u32 = 1;
const DISCOVERED_VOICE_LABELS_FORMAT_VERSION: u32 = 1;

fn storage(error: impl std::fmt::Debug) -> TtsConfigurationRepositoryError {
    tracing::warn!(?error, "tts adapter storage step failed");
    TtsConfigurationRepositoryError::Storage {
        reason: "tts adapter: a storage step failed",
    }
}

fn corrupt(error: impl std::fmt::Debug) -> TtsConfigurationRepositoryError {
    tracing::warn!(?error, "tts adapter storage step failed");
    TtsConfigurationRepositoryError::InvalidData {
        reason: "tts adapter: a storage step failed",
    }
}

fn kind_name(kind: AudioProviderKind) -> &'static str {
    match kind {
        AudioProviderKind::GeminiTts => "gemini_tts",
        AudioProviderKind::Elevenlabs => "elevenlabs",
        AudioProviderKind::FishTts => "fish_tts",
        AudioProviderKind::FishSpeech => "fish_speech",
        AudioProviderKind::OpenAiTts => "open_ai_tts",
        AudioProviderKind::OpenRouterTts => "openrouter_tts",
        AudioProviderKind::NanoGptTts => "nanogpt_tts",
        AudioProviderKind::GeminiAudio => "gemini_audio",
        AudioProviderKind::Kokoro => "kokoro",
    }
}

pub(crate) fn provider_from_row(row: &Row<'_>) -> rusqlite::Result<AudioProvider> {
    let id = row.get::<_, String>(0)?;
    let owner = row.get::<_, String>(1)?;
    let stored_kind = row.get::<_, String>(2)?;
    let label = row.get(3)?;
    let secret_ref = row.get::<_, Option<String>>(4)?;
    let config_json = row.get::<_, String>(5)?;
    let revision = row.get::<_, i64>(6)?;
    let created_at = row.get(7)?;
    let updated_at = row.get(8)?;
    let config =
        decode_versioned::<AudioProviderConfig>(&config_json, AUDIO_PROVIDER_CONFIG_FORMAT_VERSION)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let provider = AudioProvider {
        id: AudioProviderId::from_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?,
        secret_owner_id: SecretOwnerId::from_uuid(
            uuid::Uuid::parse_str(&owner).map_err(|_| rusqlite::Error::InvalidQuery)?,
        ),
        label,
        api_key_ref: secret_ref
            .map(|value| {
                uuid::Uuid::parse_str(&value)
                    .map(SecretRef::from_uuid)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            })
            .transpose()?,
        config,
        revision: Revision::new(
            u64::try_from(revision).map_err(|_| rusqlite::Error::InvalidQuery)?,
        ),
        created_at: TimestampMillis::new(created_at),
        updated_at: TimestampMillis::new(updated_at),
    };
    provider
        .validate()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if kind_name(provider.config.provider_kind()) != stored_kind {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(provider)
}

pub(crate) fn voice_from_row(row: &Row<'_>) -> rusqlite::Result<UserVoice> {
    let voice = UserVoice {
        id: VoiceProfileId::from_str(&row.get::<_, String>(0)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        provider_id: AudioProviderId::from_str(&row.get::<_, String>(1)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        name: row.get(2)?,
        model_id: row.get(3)?,
        voice_id: row.get(4)?,
        prompt: row.get(5)?,
        revision: Revision::new(
            u64::try_from(row.get::<_, i64>(6)?).map_err(|_| rusqlite::Error::InvalidQuery)?,
        ),
        created_at: TimestampMillis::new(row.get(7)?),
        updated_at: TimestampMillis::new(row.get(8)?),
    };
    voice
        .validate()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(voice)
}

pub(crate) const PROVIDER_SELECT: &str = "SELECT id, secret_owner_id, provider_kind, label,
    api_key_secret_ref, config_json, revision, created_at, updated_at FROM audio_providers";
pub(crate) const VOICE_SELECT: &str = "SELECT id, provider_id, name, model_id, voice_id, prompt,
    revision, created_at, updated_at FROM user_voices";

pub(crate) fn insert_audio_provider(
    connection: &rusqlite::Connection,
    provider: &AudioProvider,
) -> Result<(), TtsConfigurationRepositoryError> {
    if provider.revision != Revision::INITIAL {
        return Err(TtsConfigurationRepositoryError::InvalidData {
            reason: "insert audio provider: a value failed validation",
        });
    }
    insert_audio_provider_row(connection, provider)
}

pub(crate) fn insert_audio_provider_row(
    connection: &rusqlite::Connection,
    provider: &AudioProvider,
) -> Result<(), TtsConfigurationRepositoryError> {
    provider.validate().map_err(corrupt)?;
    let config_json = encode_versioned(&provider.config, AUDIO_PROVIDER_CONFIG_FORMAT_VERSION)
        .map_err(corrupt)?;
    let exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
            [provider.id.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if exists {
        return Err(TtsConfigurationRepositoryError::AlreadyExists);
    }
    connection
        .execute(
            "INSERT INTO audio_providers (
                id, secret_owner_id, provider_kind, label, api_key_secret_ref,
                config_json, revision, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                provider.id.to_string(),
                provider.secret_owner_id.as_uuid().to_string(),
                kind_name(provider.config.provider_kind()),
                provider.label,
                provider.api_key_ref.map(|value| value.to_string()),
                config_json,
                i64::try_from(provider.revision.get()).map_err(corrupt)?,
                provider.created_at.get(),
                provider.updated_at.get(),
            ],
        )
        .map_err(storage)?;
    Ok(())
}

pub(crate) fn insert_user_voice(
    connection: &rusqlite::Connection,
    voice: &UserVoice,
) -> Result<(), TtsConfigurationRepositoryError> {
    if voice.revision != Revision::INITIAL {
        return Err(TtsConfigurationRepositoryError::InvalidData {
            reason: "insert user voice: a value failed validation",
        });
    }
    insert_user_voice_row(connection, voice)
}

pub(crate) fn insert_user_voice_row(
    connection: &rusqlite::Connection,
    voice: &UserVoice,
) -> Result<(), TtsConfigurationRepositoryError> {
    voice.validate().map_err(corrupt)?;
    let provider_exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
            [voice.provider_id.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if !provider_exists {
        return Err(TtsConfigurationRepositoryError::ProviderMissing);
    }
    let exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM user_voices WHERE id=?1)",
            [voice.id.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if exists {
        return Err(TtsConfigurationRepositoryError::AlreadyExists);
    }
    connection
        .execute(
            "INSERT INTO user_voices (
                id, provider_id, name, model_id, voice_id, prompt,
                revision, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                voice.id.to_string(),
                voice.provider_id.to_string(),
                voice.name,
                voice.model_id,
                voice.voice_id,
                voice.prompt,
                i64::try_from(voice.revision.get()).map_err(corrupt)?,
                voice.created_at.get(),
                voice.updated_at.get(),
            ],
        )
        .map_err(storage)?;
    Ok(())
}

impl TtsConfigurationRepository for Database {
    fn upsert_audio_provider(
        &self,
        provider: AudioProvider,
        expected_revision: Option<Revision>,
    ) -> Result<AudioProvider, TtsConfigurationRepositoryError> {
        provider.validate().map_err(corrupt)?;
        let config_json = encode_versioned(&provider.config, AUDIO_PROVIDER_CONFIG_FORMAT_VERSION)
            .map_err(corrupt)?;
        let mut connection = self.connection().map_err(storage)?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        let previous_kind = transaction
            .query_row(
                "SELECT provider_kind FROM audio_providers WHERE id=?1",
                [provider.id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(storage)?;
        let changed = if let Some(expected) = expected_revision {
            if provider.revision != expected {
                return Err(TtsConfigurationRepositoryError::InvalidData {
                    reason: "upsert audio provider: a value failed validation",
                });
            }
            let next = expected.next().map_err(storage)?;
            transaction
                .execute(
                    "UPDATE audio_providers SET provider_kind=?2, label=?3,
                        api_key_secret_ref=?4, config_json=?5, revision=?6, updated_at=?7
                     WHERE id=?1 AND revision=?8 AND secret_owner_id=?9 AND created_at=?10",
                    params![
                        provider.id.to_string(),
                        kind_name(provider.config.provider_kind()),
                        provider.label,
                        provider.api_key_ref.map(|value| value.to_string()),
                        config_json,
                        i64::try_from(next.get()).map_err(corrupt)?,
                        provider.updated_at.get(),
                        i64::try_from(expected.get()).map_err(corrupt)?,
                        provider.secret_owner_id.as_uuid().to_string(),
                        provider.created_at.get(),
                    ],
                )
                .map_err(storage)?
        } else {
            insert_audio_provider(&transaction, &provider)?;
            1
        };
        if changed == 0 {
            return Err(TtsConfigurationRepositoryError::StaleRevision);
        }
        if previous_kind
            .as_deref()
            .is_some_and(|kind| kind != kind_name(provider.config.provider_kind()))
        {
            transaction
                .execute(
                    "DELETE FROM discovered_tts_voices WHERE provider_id=?1",
                    [provider.id.to_string()],
                )
                .map_err(storage)?;
        }
        transaction.commit().map_err(storage)?;
        drop(connection);
        self.get_audio_provider(provider.id)?
            .ok_or(TtsConfigurationRepositoryError::NotFound)
    }

    fn get_audio_provider(
        &self,
        id: AudioProviderId,
    ) -> Result<Option<AudioProvider>, TtsConfigurationRepositoryError> {
        self.connection()
            .map_err(storage)?
            .query_row(
                &format!("{PROVIDER_SELECT} WHERE id=?1"),
                [id.to_string()],
                provider_from_row,
            )
            .optional()
            .map_err(corrupt)
    }

    fn list_audio_providers(&self) -> Result<Vec<AudioProvider>, TtsConfigurationRepositoryError> {
        let connection = self.connection().map_err(storage)?;
        let mut statement = connection
            .prepare(&format!(
                "{PROVIDER_SELECT} ORDER BY created_at DESC, id DESC"
            ))
            .map_err(storage)?;
        statement
            .query_map([], provider_from_row)
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(corrupt)
    }

    fn delete_audio_provider(
        &self,
        id: AudioProviderId,
        expected_revision: Revision,
    ) -> Result<AudioProvider, TtsConfigurationRepositoryError> {
        let mut connection = self.connection().map_err(storage)?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        let provider = transaction
            .query_row(
                &format!("{PROVIDER_SELECT} WHERE id=?1"),
                [id.to_string()],
                provider_from_row,
            )
            .optional()
            .map_err(corrupt)?
            .ok_or(TtsConfigurationRepositoryError::NotFound)?;
        if provider.revision != expected_revision {
            return Err(TtsConfigurationRepositoryError::StaleRevision);
        }
        let characters = transaction
            .prepare(
                "SELECT id,name FROM characters WHERE voice_audio_provider_id=?1 ORDER BY name,id",
            )
            .map_err(storage)?
            .query_map([id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(storage)?
            .map(|row| {
                let (id, name) = row.map_err(storage)?;
                Ok(lettuce_speech::AudioProviderCharacterReference {
                    id: id.parse().map_err(corrupt)?,
                    name,
                })
            })
            .collect::<Result<Vec<_>, TtsConfigurationRepositoryError>>()?;
        if !characters.is_empty() {
            return Err(TtsConfigurationRepositoryError::InUse { characters });
        }

        crate::catalog::character_adapter::clear_provider_voice_references_in(&transaction, id)
            .map_err(storage)?;
        transaction
            .execute(
                "DELETE FROM audio_providers WHERE id=?1 AND revision=?2",
                params![
                    id.to_string(),
                    i64::try_from(expected_revision.get()).map_err(corrupt)?
                ],
            )
            .map_err(storage)?;
        transaction.commit().map_err(storage)?;
        Ok(provider)
    }

    fn upsert_user_voice(
        &self,
        voice: UserVoice,
        expected_revision: Option<Revision>,
    ) -> Result<UserVoice, TtsConfigurationRepositoryError> {
        voice.validate().map_err(corrupt)?;
        let connection = self.connection().map_err(storage)?;
        let provider_exists = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
                [voice.provider_id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(storage)?;
        if !provider_exists {
            return Err(TtsConfigurationRepositoryError::ProviderMissing);
        }
        let changed = if let Some(expected) = expected_revision {
            if voice.revision != expected {
                return Err(TtsConfigurationRepositoryError::InvalidData {
                    reason: "upsert user voice: a value failed validation",
                });
            }
            let next = expected.next().map_err(storage)?;
            connection
                .execute(
                    "UPDATE user_voices SET provider_id=?2, name=?3, model_id=?4,
                        voice_id=?5, prompt=?6, revision=?7, updated_at=?8
                     WHERE id=?1 AND revision=?9 AND created_at=?10",
                    params![
                        voice.id.to_string(),
                        voice.provider_id.to_string(),
                        voice.name,
                        voice.model_id,
                        voice.voice_id,
                        voice.prompt,
                        i64::try_from(next.get()).map_err(corrupt)?,
                        voice.updated_at.get(),
                        i64::try_from(expected.get()).map_err(corrupt)?,
                        voice.created_at.get(),
                    ],
                )
                .map_err(storage)?
        } else {
            insert_user_voice(&connection, &voice)?;
            1
        };
        if changed == 0 {
            return Err(TtsConfigurationRepositoryError::StaleRevision);
        }
        drop(connection);
        self.get_user_voice(voice.id)?
            .ok_or(TtsConfigurationRepositoryError::NotFound)
    }

    fn get_user_voice(
        &self,
        id: VoiceProfileId,
    ) -> Result<Option<UserVoice>, TtsConfigurationRepositoryError> {
        self.connection()
            .map_err(storage)?
            .query_row(
                &format!("{VOICE_SELECT} WHERE id=?1"),
                [id.to_string()],
                voice_from_row,
            )
            .optional()
            .map_err(corrupt)
    }

    fn list_user_voices(&self) -> Result<Vec<UserVoice>, TtsConfigurationRepositoryError> {
        let connection = self.connection().map_err(storage)?;
        let mut statement = connection
            .prepare(&format!("{VOICE_SELECT} ORDER BY created_at DESC, id DESC"))
            .map_err(storage)?;
        statement
            .query_map([], voice_from_row)
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(corrupt)
    }

    fn delete_user_voice(
        &self,
        id: VoiceProfileId,
        now: TimestampMillis,
    ) -> Result<(), TtsConfigurationRepositoryError> {
        let mut connection = self.connection().map_err(storage)?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        crate::catalog::character_adapter::clear_voice_profile_references_in(&transaction, id, now)
            .map_err(storage)?;
        let changed = transaction
            .execute("DELETE FROM user_voices WHERE id=?1", [id.to_string()])
            .map_err(storage)?;
        if changed == 0 {
            return Err(TtsConfigurationRepositoryError::NotFound);
        }
        transaction.commit().map_err(storage)?;
        Ok(())
    }
}

impl DiscoveredVoiceRepository for Database {
    fn replace_discovered_voices(
        &self,
        provider_id: AudioProviderId,
        voices: Vec<DiscoveredVoice>,
    ) -> Result<Vec<DiscoveredVoice>, VoiceDiscoveryRepositoryError> {
        for (ordinal, voice) in voices.iter().enumerate() {
            voice.validate().map_err(|error| {
                tracing::warn!(%error, "replace discovered voices failed");
                VoiceDiscoveryRepositoryError::InvalidData {
                    reason: "replace discovered voices: a value could not be read or converted",
                }
            })?;
            if voice.provider_id != provider_id || voice.ordinal as usize != ordinal {
                return Err(VoiceDiscoveryRepositoryError::InvalidData {
                    reason: "replace discovered voices: a value failed validation",
                });
            }
        }
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "replace discovered voices failed");
            VoiceDiscoveryRepositoryError::Storage {
                reason: "replace discovered voices: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| {
                tracing::warn!(%error, "replace discovered voices failed");
                VoiceDiscoveryRepositoryError::Storage {
                    reason: "replace discovered voices: a storage step failed",
                }
            })?;
        let exists = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
                [provider_id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| {
                tracing::warn!(%error, "replace discovered voices failed");
                VoiceDiscoveryRepositoryError::Storage {
                    reason: "replace discovered voices: a storage step failed",
                }
            })?;
        if !exists {
            return Err(VoiceDiscoveryRepositoryError::ProviderMissing);
        }
        transaction
            .execute(
                "DELETE FROM discovered_tts_voices WHERE provider_id=?1",
                [provider_id.to_string()],
            )
            .map_err(|error| {
                tracing::warn!(%error, "replace discovered voices failed");
                VoiceDiscoveryRepositoryError::Storage {
                    reason: "replace discovered voices: a storage step failed",
                }
            })?;
        for voice in &voices {
            let labels = encode_versioned(&voice.labels, DISCOVERED_VOICE_LABELS_FORMAT_VERSION)
                .map_err(|error| {
                    tracing::warn!(%error, "replace discovered voices failed");
                    VoiceDiscoveryRepositoryError::InvalidData {
                        reason: "replace discovered voices: a value could not be read or converted",
                    }
                })?;
            transaction
                .execute(
                    "INSERT INTO discovered_tts_voices (
                        provider_id, ordinal, voice_id, name, preview_url, labels_json, cached_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![
                        provider_id.to_string(),
                        i64::from(voice.ordinal),
                        voice.voice_id,
                        voice.name,
                        voice.preview_url,
                        labels,
                        voice.cached_at.get(),
                    ],
                )
                .map_err(|error| {
                    tracing::warn!(%error, "replace discovered voices failed");
                    VoiceDiscoveryRepositoryError::Storage {
                        reason: "replace discovered voices: a storage step failed",
                    }
                })?;
        }
        transaction.commit().map_err(|error| {
            tracing::warn!(%error, "replace discovered voices failed");
            VoiceDiscoveryRepositoryError::Storage {
                reason: "replace discovered voices: a storage step failed",
            }
        })?;
        Ok(voices)
    }

    fn list_discovered_voices(
        &self,
        provider_id: AudioProviderId,
    ) -> Result<Vec<DiscoveredVoice>, VoiceDiscoveryRepositoryError> {
        let connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "list discovered voices failed");
            VoiceDiscoveryRepositoryError::Storage {
                reason: "list discovered voices: a storage step failed",
            }
        })?;
        let mut statement = connection
            .prepare(
                "SELECT provider_id, ordinal, voice_id, name, preview_url, labels_json, cached_at
                 FROM discovered_tts_voices WHERE provider_id=?1 ORDER BY ordinal",
            )
            .map_err(|error| {
                tracing::warn!(%error, "list discovered voices failed");
                VoiceDiscoveryRepositoryError::Storage {
                    reason: "list discovered voices: a storage step failed",
                }
            })?;
        statement
            .query_map([provider_id.to_string()], |row| {
                let labels = decode_versioned::<BTreeMap<String, String>>(
                    &row.get::<_, String>(5)?,
                    DISCOVERED_VOICE_LABELS_FORMAT_VERSION,
                )
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
                let voice = DiscoveredVoice {
                    provider_id: AudioProviderId::from_str(&row.get::<_, String>(0)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    ordinal: u32::try_from(row.get::<_, i64>(1)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    voice_id: row.get(2)?,
                    name: row.get(3)?,
                    preview_url: row.get(4)?,
                    labels,
                    cached_at: TimestampMillis::new(row.get(6)?),
                };
                voice
                    .validate()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(voice)
            })
            .map_err(|error| {
                tracing::warn!(%error, "list discovered voices failed");
                VoiceDiscoveryRepositoryError::Storage {
                    reason: "list discovered voices: a storage step failed",
                }
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| {
                tracing::warn!(%error, "list discovered voices failed");
                VoiceDiscoveryRepositoryError::InvalidData {
                    reason: "list discovered voices: a value could not be read or converted",
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(now: i64) -> AudioProvider {
        AudioProvider {
            id: AudioProviderId::new(),
            secret_owner_id: SecretOwnerId::new(),
            label: "Primary".into(),
            api_key_ref: Some(SecretRef::new()),
            config: AudioProviderConfig::OpenAiCompatible {
                base_url: Some("https://audio.example".into()),
                request_path: Some("/v1/audio/speech".into()),
            },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(now),
            updated_at: TimestampMillis::new(now),
        }
    }

    fn voice(provider_id: AudioProviderId, now: i64) -> UserVoice {
        UserVoice {
            id: VoiceProfileId::new(),
            provider_id,
            name: "Narrator".into(),
            model_id: "voice-model".into(),
            voice_id: "voice-one".into(),
            prompt: Some("Warm and clear".into()),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(now),
            updated_at: TimestampMillis::new(now),
        }
    }

    #[test]
    fn provider_and_voice_round_trip_with_cas_and_cascade() {
        let database = Database::open_in_memory().expect("database");
        let mut provider = provider(10);
        let stored = database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider insert");
        assert_eq!(stored, provider);
        let mut voice = voice(provider.id, 11);
        database
            .upsert_user_voice(voice.clone(), None)
            .expect("voice insert");
        voice.prompt = Some("Calm and precise".into());
        voice.updated_at = TimestampMillis::new(12);
        let updated_voice = database
            .upsert_user_voice(voice.clone(), Some(Revision::INITIAL))
            .expect("voice update");
        assert_eq!(updated_voice.revision, Revision::new(2));
        assert_eq!(updated_voice.created_at, TimestampMillis::new(11));

        provider.label = "Updated".into();
        provider.updated_at = TimestampMillis::new(13);
        let mut updated = provider.clone();
        updated.revision = Revision::new(2);
        assert_eq!(
            database
                .upsert_audio_provider(provider.clone(), Some(Revision::INITIAL))
                .expect("provider update"),
            updated
        );
        assert_eq!(
            database.upsert_audio_provider(provider.clone(), Some(Revision::INITIAL)),
            Err(TtsConfigurationRepositoryError::StaleRevision)
        );
        let removed = database
            .delete_audio_provider(provider.id, Revision::new(2))
            .expect("provider delete");
        assert_eq!(removed, updated);
        assert_eq!(database.get_user_voice(voice.id).expect("voice get"), None);
        assert!(removed.api_key_ref.is_some());
    }

    #[test]
    fn voice_requires_an_existing_provider() {
        let database = Database::open_in_memory().expect("database");
        let voice = voice(AudioProviderId::new(), 1);
        assert_eq!(
            database.upsert_user_voice(voice, None),
            Err(TtsConfigurationRepositoryError::ProviderMissing)
        );
    }

    #[test]
    fn discovered_voice_replacement_is_ordered_atomic_and_cascades() {
        let database = Database::open_in_memory().expect("database");
        let provider = provider(1);
        database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider insert");
        let drafts = vec![
            lettuce_speech::DiscoveredVoiceDraft {
                voice_id: "voice-b".into(),
                name: "Second".into(),
                preview_url: None,
                labels: BTreeMap::from([("category".into(), "professional".into())]),
            },
            lettuce_speech::DiscoveredVoiceDraft {
                voice_id: "voice-a".into(),
                name: "First".into(),
                preview_url: Some("https://audio.example/first.mp3".into()),
                labels: BTreeMap::new(),
            },
        ];
        let voices = lettuce_speech::materialize_discovered_voices(
            provider.id,
            drafts,
            TimestampMillis::new(2),
        )
        .expect("materialize voices");
        assert_eq!(
            database
                .replace_discovered_voices(provider.id, voices.clone())
                .expect("replace voices"),
            voices
        );
        assert_eq!(
            database
                .list_discovered_voices(provider.id)
                .expect("list voices")
                .iter()
                .map(|voice| voice.voice_id.as_str())
                .collect::<Vec<_>>(),
            ["voice-b", "voice-a"]
        );
        let mut invalid = voices;
        invalid[0].ordinal = 1;
        assert!(matches!(
            database.replace_discovered_voices(provider.id, invalid),
            Err(VoiceDiscoveryRepositoryError::InvalidData { .. })
        ));
        assert_eq!(
            database
                .list_discovered_voices(provider.id)
                .expect("retained voices")
                .len(),
            2
        );
        database
            .delete_audio_provider(provider.id, Revision::INITIAL)
            .expect("provider delete");
        assert!(
            database
                .list_discovered_voices(provider.id)
                .expect("cascaded voices")
                .is_empty()
        );
    }

    #[test]
    fn corrupt_provider_kind_is_rejected_on_read() {
        let database = Database::open_in_memory().expect("database");
        let provider = provider(1);
        database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider insert");
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE audio_providers SET provider_kind='fish_tts', revision=2 WHERE id=?1",
                [provider.id.to_string()],
            )
            .expect("corrupt provider kind");
        assert!(matches!(
            database.get_audio_provider(provider.id),
            Err(TtsConfigurationRepositoryError::InvalidData { .. })
        ));
    }
}
