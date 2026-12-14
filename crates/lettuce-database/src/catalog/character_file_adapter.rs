use std::str::FromStr;

use lettuce_characters::{CharacterDetails, RepositoryError};
use lettuce_companions::CompanionScheduledNoteError;
use lettuce_context::LorebookRepositoryError;
use lettuce_transfer::{
    CharacterExportRecord, CharacterFileImport, CharacterFileReferences, CharacterFileRepository,
    CharacterFileRepositoryError,
};
use lettuce_types::{
    CharacterId, LorebookId, ModelProfileId, PersonaId, VoiceProfileId,
};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::Database;

impl CharacterFileRepository for Database {
    fn character_file_references(
        &self,
    ) -> Result<CharacterFileReferences, CharacterFileRepositoryError> {
        let connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "character file references failed");
            CharacterFileRepositoryError::Storage {
                reason: "character file references: a storage step failed",
            }
        })?;
        load_references(&connection).map_err(|error| {
            tracing::warn!(%error, "character file references failed");
            CharacterFileRepositoryError::Storage {
                reason: "character file references: a storage step failed",
            }
        })
    }

    fn import_character_file(
        &self,
        import: &CharacterFileImport,
    ) -> Result<CharacterDetails, CharacterFileRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "import character file failed");
            CharacterFileRepositoryError::Storage {
                reason: "import character file: a storage step failed",
            }
        })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                tracing::warn!(%error, "import character file failed");
                CharacterFileRepositoryError::Storage {
                    reason: "import character file: a storage step failed",
                }
            })?;
        let details = import_character_file_in(&tx, import)?;
        tx.commit().map_err(|error| {
            tracing::warn!(%error, "import character file failed");
            CharacterFileRepositoryError::Storage {
                reason: "import character file: a storage step failed",
            }
        })?;
        Ok(details)
    }

    fn character_export_record(
        &self,
        id: CharacterId,
    ) -> Result<Option<CharacterExportRecord>, CharacterFileRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "character export record failed");
            CharacterFileRepositoryError::Storage {
                reason: "character export record: a storage step failed",
            }
        })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|error| {
                tracing::warn!(%error, "character export record failed");
                CharacterFileRepositoryError::Storage {
                    reason: "character export record: a storage step failed",
                }
            })?;
        let record = load_export_record(&tx, id).map_err(|error| {
            tracing::warn!(%error, "character export record failed");
            CharacterFileRepositoryError::Storage {
                reason: "character export record: a storage step failed",
            }
        })?;
        tx.commit().map_err(|error| {
            tracing::warn!(%error, "character export record failed");
            CharacterFileRepositoryError::Storage {
                reason: "character export record: a storage step failed",
            }
        })?;
        Ok(record)
    }
}

impl crate::ApiOperationTransaction<'_, '_> {
    pub fn character_file_references(
        &self,
    ) -> Result<CharacterFileReferences, CharacterFileRepositoryError> {
        load_references(self.transaction).map_err(|error| {
            tracing::warn!(%error, "character file references failed");
            CharacterFileRepositoryError::Storage {
                reason: "character file references: a storage step failed",
            }
        })
    }

    pub fn import_character_file(
        &self,
        import: &CharacterFileImport,
    ) -> Result<CharacterDetails, CharacterFileRepositoryError> {
        import_character_file_in(self.transaction, import)
    }
}

fn import_character_file_in(
    tx: &rusqlite::Transaction<'_>,
    import: &CharacterFileImport,
) -> Result<CharacterDetails, CharacterFileRepositoryError> {
    lettuce_context::validate_bindings(&import.lorebook_bindings).map_err(|error| {
        tracing::warn!(%error, "import character file in failed");
        CharacterFileRepositoryError::InvalidInput {
            reason: "import character file in: a value could not be read or converted",
        }
    })?;
    for lorebook in &import.lorebooks {
        crate::lorebook::lorebook_adapter::insert_lorebook_details(tx, lorebook).map_err(
            |error| match error {
                LorebookRepositoryError::Invalid(_) => CharacterFileRepositoryError::InvalidInput {
                    reason: "import character file in: a stored value is not recognised",
                },
                LorebookRepositoryError::Failure(_) => CharacterFileRepositoryError::Storage {
                    reason: "import character file in: a stored value is not recognised",
                },
                _ => CharacterFileRepositoryError::Conflict,
            },
        )?;
    }
    crate::catalog::character_adapter::insert_character_plan(tx, &import.character).map_err(
        |error| match error {
            RepositoryError::Storage { .. } => CharacterFileRepositoryError::Storage {
                reason: "import character file in: a stored value is not recognised",
            },
            RepositoryError::Invalid(_) => CharacterFileRepositoryError::InvalidInput {
                reason: "import character file in: a stored value is not recognised",
            },
            _ => CharacterFileRepositoryError::Conflict,
        },
    )?;
    let character_id = import.character.character.id.to_string();
    for binding in &import.lorebook_bindings {
        let revision = i64::try_from(binding.revision.get()).map_err(|error| {
            tracing::warn!(%error, "import character file in failed");
            CharacterFileRepositoryError::InvalidInput {
                reason: "import character file in: a value could not be read or converted",
            }
        })?;
        tx.execute(
                "INSERT INTO character_lorebook_bindings (character_id,lorebook_id,enabled,ordinal,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    character_id,
                    binding.lorebook_id.to_string(),
                    binding.enabled,
                    i64::from(binding.ordinal),
                    revision,
                    binding.created_at.get(),
                    binding.updated_at.get()
                ],
            )
            .map_err(|error| match error.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    CharacterFileRepositoryError::Conflict
                }
                _ => CharacterFileRepositoryError::Storage { reason: "import character file in: a stored value is not recognised" },
            })?;
    }
    for note in &import.scheduled_notes {
        crate::memory::scheduled_note_adapter::insert_note_in(tx, note).map_err(
            |error| match error {
                CompanionScheduledNoteError::Failure { .. }
                | CompanionScheduledNoteError::Corrupt { .. } => {
                    CharacterFileRepositoryError::Storage {
                        reason: "import character file in: stored data failed a consistency check",
                    }
                }
                CompanionScheduledNoteError::Conflict => CharacterFileRepositoryError::Conflict,
                _ => CharacterFileRepositoryError::InvalidInput {
                    reason: "import character file in: a stored value is not recognised",
                },
            },
        )?;
    }
    let details =
        crate::catalog::character_adapter::load_details(tx, import.character.character.id)
            .map_err(|error| {
                tracing::warn!(%error, "import character file in failed");
                CharacterFileRepositoryError::Storage {
                    reason: "import character file in: a storage step failed",
                }
            })?
            .ok_or(CharacterFileRepositoryError::Storage {
                reason: "import character file in: a required value is missing",
            })?;
    Ok(details)
}

fn load_export_record(
    connection: &rusqlite::Transaction<'_>,
    id: CharacterId,
) -> rusqlite::Result<Option<CharacterExportRecord>> {
    let Some(details) = crate::catalog::character_adapter::load_details(connection, id)? else {
        return Ok(None);
    };
    let mut bindings = connection.prepare(
        "SELECT lorebook_id FROM character_lorebook_bindings
         WHERE character_id = ?1 AND enabled = 1 ORDER BY ordinal",
    )?;
    let mut lorebooks = Vec::new();
    for lorebook_id in bindings.query_map([id.to_string()], |row| row.get::<_, String>(0))? {
        let Ok(lorebook_id) = LorebookId::from_str(&lorebook_id?) else {
            continue;
        };
        if let Some(lorebook) =
            crate::lorebook::lorebook_adapter::load_details(connection, lorebook_id)?
        {
            lorebooks.push(lorebook);
        }
    }
    let mut notes = connection.prepare(
        "SELECT id, character_id, label, content, available_at, expires_at, recurrence,
                recurrence_window_ms, enabled, created_at, updated_at
           FROM companion_scheduled_notes WHERE character_id = ?1
           ORDER BY available_at ASC, id ASC",
    )?;
    let scheduled_notes = notes
        .query_map([id.to_string()], |row| {
            crate::memory::scheduled_note_adapter::from_row(row)
                .map_err(|_| rusqlite::Error::InvalidQuery)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    // What a companion learned belongs to its chats and stays with them.
    let companion_memory = None;
    Ok(Some(CharacterExportRecord {
        details,
        lorebooks,
        scheduled_notes,
        companion_memory,
    }))
}

fn load_references(connection: &Connection) -> rusqlite::Result<CharacterFileReferences> {
    let mut references = CharacterFileReferences::default();
    let mut models = connection.prepare("SELECT id, kind FROM model_profiles")?;
    for row in models.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, kind) = row?;
        let Ok(id) = ModelProfileId::from_str(&id) else {
            continue;
        };
        references.model_ids.insert(id);
        if kind == "chat" {
            references.chat_model_ids.insert(id);
        }
    }
    let mut prompts =
        connection.prepare("SELECT id, purpose FROM prompt_documents WHERE status = 'active'")?;
    for row in prompts.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, purpose) = row?;
        references.prompt_purposes.insert(
            id,
            crate::catalog::prompt_adapter::purpose_from_name(&purpose)?,
        );
    }
    let mut lorebooks = connection.prepare("SELECT id FROM lorebooks")?;
    for id in lorebooks.query_map([], |row| row.get::<_, String>(0))? {
        if let Ok(id) = LorebookId::from_str(&id?) {
            references.lorebook_ids.insert(id);
        }
    }
    let mut personas = connection.prepare("SELECT id FROM personas")?;
    for id in personas.query_map([], |row| row.get::<_, String>(0))? {
        if let Ok(id) = PersonaId::from_str(&id?) {
            references.persona_ids.insert(id);
        }
    }
    let mut voices = connection.prepare("SELECT id FROM user_voices")?;
    for id in voices.query_map([], |row| row.get::<_, String>(0))? {
        if let Ok(id) = VoiceProfileId::from_str(&id?) {
            references.voice_ids.insert(id);
        }
    }
    let mut providers = connection.prepare("SELECT id FROM audio_providers")?;
    for id in providers.query_map([], |row| row.get::<_, String>(0))? {
        if let Ok(id) = lettuce_types::AudioProviderId::from_str(&id?) {
            references.audio_provider_ids.insert(id);
        }
    }
    Ok(references)
}

#[cfg(test)]
mod tests {
    use lettuce_transfer::{CharacterFileAssets, CharacterFileRepository, CharacterPackage};
    use serde_json::json;
    use uuid::Uuid;

    use crate::Database;

    #[test]
    fn a_companion_file_brings_no_learned_state_with_the_character() {
        let database = Database::open_in_memory().expect("database");
        let package: CharacterPackage = serde_json::from_value(json!({
            "version": 1,
            "character": {
                "name": "Ada",
                "description": "Keeper",
                "rules": [],
                "scenes": [],
                "defaultSceneId": null,
                "defaultModelId": null,
                "mode": "companion",
                "companion": {"soul": {"essence": "Warm"}},
                "companionSharedMemory": {
                    "memories": ["Ada loves tea", "Ada fears storms"],
                    "soulGrowth": [{
                        "id": "fact-1", "category": "traits", "value": "Patient",
                        "kind": "add", "policy": "adaptive", "slot": "temperament",
                        "confidence": 0.9, "evidenceCount": 2, "weight": 0.8,
                        "validFrom": 10, "locked": false, "createdAt": 10
                    }],
                    "relationshipStates": {
                        "__default__": {"closeness": 0.6, "trust": 0.5, "affection": 0.3, "tension": 0.1, "stability": 0.6, "interactionCount": 3, "lastInteractionAt": 90}
                    },
                    "createdAt": 20,
                    "updatedAt": 30
                },
                "promptTemplateId": null,
                "systemPrompt": null,
                "voiceConfig": null,
                "voiceAutoplay": null,
                "disableAvatarGradient": false,
                "avatarCrop": null,
                "customGradientEnabled": null,
                "customGradientColors": null,
                "customTextColor": null,
                "customTextSecondary": null
            },
            "avatarData": null,
            "backgroundImageData": null
        }))
        .expect("package");
        let references = database.character_file_references().expect("references");
        let plan = lettuce_transfer::plan_character_file(&package, &references, 50, Uuid::new_v4)
            .expect("plan");
        let import = plan
            .import(
                &references,
                &CharacterFileAssets::default(),
                50,
                Uuid::new_v4,
            )
            .expect("import plan");
        let details = database.import_character_file(&import).expect("import");
        let id = details.character.id.to_string();
        let connection = database.connection().expect("connection");
        let learned: (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM memory_items item
                           JOIN companion_memory_pools pool ON pool.space_id = item.space_id
                          WHERE pool.character_id = ?1),
                        (SELECT count(*) FROM companion_relationship_states WHERE character_id = ?1)",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("learned state");
        assert_eq!(learned, (0, 0));
    }
}
