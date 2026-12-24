use lettuce_characters::{ChatAppearanceV1, FontSize, GroupRepository};
use lettuce_conversations::{
    BranchStatus, CharacterLaunchSnapshot, Conversation, ConversationBranch, ConversationKind,
    ConversationParticipant, ConversationReader, CurrentConversationSettings,
    GroupChatModeSnapshot, GroupConversationDetails, GroupLaunchSnapshot,
    GroupMemberLaunchSnapshot, GroupParticipantPolicyDocument, GroupParticipantPolicySnapshot,
    GroupSpeakerSelectionSnapshot, ParticipantRole, ParticipantSource, ProtectedSnapshotRef,
    SnapshotSelection, SnapshotSource, TrustedArtifactDescriptor,
};
use lettuce_types::{
    CharacterId, ContentHash, ConversationBranchId, ConversationId, ConversationParticipantId,
    DynamicMemoryAttemptId, DynamicMemoryRunId, GroupId, JobId, MemorySpaceId, Revision,
    SnapshotArtifactId, TimestampMillis,
};
use rusqlite::{Connection, params};

use super::{Database, MIGRATIONS, Migration, apply_migrations, configure, migration_checksum};

#[test]
fn migration_checksums_match_append_only_history() {
    let actual: String = MIGRATIONS
        .iter()
        .map(|migration| {
            format!(
                "{} {}\n",
                migration.id,
                migration_checksum(migration.checksum_source())
            )
        })
        .collect();
    assert_eq!(
        actual,
        include_str!("../migrations/checksums.txt"),
        "existing migration SQL and checksum entries are immutable; append a new migration and its checksum entry"
    );
}

fn recorded_migrations(connection: &Connection) -> Vec<(u32, String, i64)> {
    connection
        .prepare("SELECT id,checksum,applied_at FROM schema_migrations ORDER BY id")
        .expect("prepare history")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("read history")
        .collect::<Result<_, _>>()
        .expect("migration rows")
}

#[test]
fn migration_43_adds_optional_intro_to_existing_personas() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    apply_migrations(&mut connection, &MIGRATIONS[..42]).expect("previous schema");
    let id = lettuce_types::PersonaId::new().to_string();
    connection.execute(
        "INSERT INTO personas (id,status,title,normalized_title,description,revision,created_at,updated_at) VALUES (?1,'active','Writer','writer','Persona description',1,1,1)",
        [&id],
    ).expect("old persona");
    let history = recorded_migrations(&connection);

    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade");
    assert_eq!(
        &recorded_migrations(&connection)[..history.len()],
        history.as_slice()
    );
    let (description, intro): (String, Option<String>) = connection
        .query_row(
            "SELECT description,intro FROM personas WHERE id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("migrated persona");
    assert_eq!(description, "Persona description");
    assert_eq!(intro, None);
}

#[test]
fn migration_26_preserves_existing_content_and_database_guards() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 25)
        .collect();
    apply_migrations(&mut connection, &old).expect("old schema");
    connection
        .execute(
            "INSERT INTO device_ui_state VALUES (1, '{\"theme\":\"dark\"}', 42)",
            [],
        )
        .expect("existing settings");
    let history = recorded_migrations(&connection);
    let objects = |connection: &Connection| -> Vec<(String, String)> {
        connection.prepare("SELECT type,name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").expect("schema")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?))).expect("objects")
            .collect::<Result<_, _>>().expect("schema objects")
    };
    let before = objects(&connection);
    let through_26 = &MIGRATIONS[..26];
    apply_migrations(&mut connection, through_26).expect("upgrade");
    assert_eq!(objects(&connection), before);
    assert_eq!(
        &recorded_migrations(&connection)[..history.len()],
        history.as_slice()
    );
    let settings: (String, i64) = connection
        .query_row(
            "SELECT state_json,updated_at FROM device_ui_state WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("settings");
    assert_eq!(settings, ("{\"theme\":\"dark\"}".into(), 42));
    let large = serde_json::json!({"saved_presets": "x".repeat(512 * 1024)}).to_string();
    connection
        .execute(
            "UPDATE device_ui_state SET state_json=?1 WHERE id=1",
            [&large],
        )
        .expect("preferences above the former limit");
    assert!(
        connection
            .execute("UPDATE device_ui_state SET state_json='[]' WHERE id=1", [])
            .is_err()
    );
    assert!(connection.execute("INSERT INTO user_voices(id,provider_id,name,model_id,voice_id,revision,created_at,updated_at) VALUES ('00000000-0000-0000-0000-000000000001','00000000-0000-0000-0000-000000000002','Voice','model','voice',1,0,0)", []).is_err());
    assert_eq!(
        connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))
            .expect("enforcement"),
        1
    );
    assert!(
        connection
            .prepare("PRAGMA foreign_key_check")
            .expect("check")
            .query([])
            .expect("rows")
            .next()
            .expect("next")
            .is_none()
    );
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .expect("integrity"),
        "ok"
    );
    let upgraded = recorded_migrations(&connection);
    apply_migrations(&mut connection, through_26).expect("repeat startup");
    assert_eq!(recorded_migrations(&connection), upgraded);
}

#[test]
fn migration_29_consolidates_group_prompts() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 28)
        .collect();
    apply_migrations(&mut connection, &old).expect("old schema");
    connection
        .execute_batch(
            "BEGIN;
             INSERT INTO prompt_documents (id,status,name,purpose,condense,behavior_version,provenance_kind,built_in_key,provenance_json,revision,created_at,updated_at) VALUES
                ('conv-builtin','active','Group Chat (Conversation)','group_chat_conversational',0,'legacy_v1','built_in','prompt_app_group_chat','{}',1,0,0),
                ('roleplay-builtin','active','Group Chat (Roleplay)','group_chat_roleplay',0,'legacy_v1','built_in','prompt_app_group_chat_roleplay','{}',1,0,0),
                ('user-conv','active','Custom group prompt','group_chat_conversational',0,'legacy_v1','user',NULL,'{}',1,0,0);
             INSERT INTO prompt_entries (id,prompt_id,name,role,content,enabled,injection_position,depth,system_prompt,ordinal,revision,created_at,updated_at) VALUES
                ('entry-conv','conv-builtin','Task','system','hello',1,'relative',0,1,0,1,0,0);
             INSERT INTO characters (id,status,name,nickname,normalized_name,normalized_nickname,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,model_profile_id,default_scene_id,default_starter_id,direct_prompt_id,group_conversation_prompt_id,group_roleplay_prompt_id,voice_profile_id,voice_legacy_locator,voice_autoplay,presentation_json,image_recommendation_json,revision,created_at,updated_at) VALUES
                ('char-1','active','Character',NULL,'character',NULL,'{}','{}','{\"format_version\":1,\"value\":{\"interaction_mode\":\"roleplay\",\"memory_policy\":\"manual\",\"model_profile_id\":null,\"default_scene_id\":null,\"default_starter_id\":null,\"direct_prompt_id\":\"conv-builtin\",\"group_conversation_prompt_id\":\"user-conv\",\"group_roleplay_prompt_id\":null,\"voice\":null,\"voice_autoplay\":false}}','roleplay','manual',NULL,NULL,NULL,'conv-builtin','user-conv',NULL,NULL,NULL,0,'{}',NULL,1,0,0);
             INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,persona_id,speaker_selection,memory_policy,disable_character_lorebooks,group_conversation_prompt_id,group_roleplay_prompt_id,presentation_json,background_asset_id,background_blob_kind,starting_scene_id,revision,created_at,updated_at) VALUES
                ('group-1','active','Group','group','conversation','inherit',NULL,'llm','manual',0,'conv-builtin',NULL,'{}',NULL,'image',NULL,1,0,0);
             INSERT INTO conversations (id,kind,lifecycle,title,active_branch_id,kind_json,revision,created_at,updated_at) VALUES
                ('conv-group','group','active','Group','branch-group','{\"format_version\":1,\"value\":{}}',1,0,0);
             INSERT INTO conversation_branches (conversation_id,id,parent_branch_id,status,revision,created_at,updated_at) VALUES
                ('conv-group','branch-group',NULL,'active',1,0,0);
             INSERT INTO conversation_settings (conversation_id,revision,author_note_provenance,memory_provenance,model_provenance,voice_provenance,prompt_json,prompt_provenance,lorebooks_provenance,persona_provenance,scene_provenance,roleplay_prompt_json,roleplay_prompt_provenance,created_at,updated_at) VALUES
                ('conv-group',1,'launch_inherited','launch_inherited','launch_inherited','launch_inherited','{\"format_version\":1,\"value\":{\"purpose\":\"group_conversational\"}}','current_override','launch_inherited','launch_inherited','launch_inherited','{\"format_version\":1,\"value\":{\"purpose\":\"group_roleplay\"}}','current_override',0,0);
             COMMIT;",
        )
        .expect("old content");
    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade");
    assert_eq!(
        connection
            .query_row(
                "SELECT purpose FROM prompt_documents WHERE id='user-conv'",
                [],
                |row| row.get::<_, String>(0)
            )
            .expect("user document"),
        "group_chat_roleplay"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM prompt_documents WHERE built_in_key='prompt_app_group_chat'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("conversational built-in"),
        0
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM prompt_entries WHERE prompt_id='conv-builtin'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("dependent entries"),
        0
    );
    let character: (Option<String>, Option<String>, String) = connection
        .query_row(
            "SELECT direct_prompt_id,group_roleplay_prompt_id,defaults_json FROM characters WHERE id='char-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("character");
    assert_eq!(character.0.as_deref(), Some("roleplay-builtin"));
    assert_eq!(character.1.as_deref(), Some("user-conv"));
    assert!(!character.2.contains("group_conversation_prompt_id"));
    assert_eq!(
        connection
            .query_row("SELECT group_conversation_prompt_id,group_roleplay_prompt_id FROM groups WHERE id='group-1'", [], |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)))
            .expect("group"),
        (None, Some("roleplay-builtin".to_owned()))
    );
    let settings: (Option<String>, String, Option<String>, String) = connection
        .query_row(
            "SELECT prompt_json,prompt_provenance,roleplay_prompt_json,roleplay_prompt_provenance FROM conversation_settings WHERE conversation_id='conv-group'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("settings");
    assert_eq!(
        settings,
        (
            None,
            "launch_inherited".into(),
            None,
            "launch_inherited".into()
        )
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT revision FROM conversations WHERE id='conv-group'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("change feed revision"),
        2
    );
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .expect("integrity"),
        "ok"
    );
}

#[test]
fn migration_30_makes_stored_groups_roleplay_only() {
    let path = std::env::temp_dir().join(format!("lettuce-migration-30-{}.db", GroupId::new()));
    let group_id = GroupId::new();
    let conversation_id = ConversationId::new();
    let branch_id = ConversationBranchId::new();
    let first = CharacterId::new();
    let second = CharacterId::new();
    let user_participant = ConversationParticipantId::new();
    let first_participant = ConversationParticipantId::new();
    let second_participant = ConversationParticipantId::new();
    {
        let mut connection = Connection::open(&path).expect("old file");
        configure(&connection, false).expect("configure");
        let old: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.id <= 32 || migration.id == 77)
            .collect();
        apply_migrations(&mut connection, &old).expect("old schema");
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("transaction");
        let artifact = |source: SnapshotSource| -> ProtectedSnapshotRef {
            let payload = format!("{source:?}").into_bytes();
            let digest =
                ContentHash::parse(blake3::hash(&payload).to_hex().to_string()).expect("digest");
            let reference = ProtectedSnapshotRef {
                source,
                source_revision: Revision::INITIAL,
                artifact_id: SnapshotArtifactId::new(),
                digest,
                schema_version: 1,
                byte_size: u64::try_from(payload.len()).expect("size"),
            };
            crate::conversation::conversation_artifact_adapter::insert_trusted_artifact_in(
                &transaction,
                &TrustedArtifactDescriptor::Snapshot(reference.clone()),
                &payload,
                TimestampMillis::new(0),
            )
            .expect("artifact");
            reference
        };
        let group_ref = artifact(SnapshotSource::Group(group_id));
        let first_ref = artifact(SnapshotSource::Character(first));
        let second_ref = artifact(SnapshotSource::Character(second));
        transaction
            .execute(
                "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Group','group','conversation','inherit','round_robin','manual',0,'{}',1,0,0)",
                params![group_id.to_string()],
            )
            .expect("group");
        let member = |character: CharacterId, snapshot_ref: ProtectedSnapshotRef, ordinal: u32| {
            GroupMemberLaunchSnapshot {
                character: CharacterLaunchSnapshot {
                    snapshot_ref,
                    source_id: character,
                    source_revision: Revision::INITIAL,
                    name: format!("Member {ordinal}"),
                    nickname: None,
                },
                ordinal,
                enabled: true,
                muted: false,
                model_override: SnapshotSelection::Disabled,
                lorebooks: SnapshotSelection::Explicit(Vec::new()),
                prompt: SnapshotSelection::Disabled,
            }
        };
        let kind = ConversationKind::Group(GroupConversationDetails {
            format_version: 1,
            group: GroupLaunchSnapshot {
                snapshot_ref: group_ref,
                source_id: group_id,
                source_revision: Revision::INITIAL,
                name: "Group".into(),
                members: vec![member(first, first_ref, 0), member(second, second_ref, 1)],
                chat_mode: GroupChatModeSnapshot::Conversation,
                speaker_selection: GroupSpeakerSelectionSnapshot::RoundRobin,
                speaker_selection_model: None,
                memory: SnapshotSelection::Disabled,
                disable_character_lorebook: false,
                persona: SnapshotSelection::Disabled,
                scene: SnapshotSelection::Disabled,
                prompt: SnapshotSelection::Disabled,
                lorebooks: SnapshotSelection::Explicit(Vec::new()),
                model: SnapshotSelection::Disabled,
            },
            initial_participant_policy: GroupParticipantPolicyDocument {
                members: vec![
                    GroupParticipantPolicySnapshot {
                        participant_id: first_participant,
                        enabled: true,
                        muted: false,
                        model_override: SnapshotSelection::Disabled,
                    },
                    GroupParticipantPolicySnapshot {
                        participant_id: second_participant,
                        enabled: true,
                        muted: false,
                        model_override: SnapshotSelection::Disabled,
                    },
                ],
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(0),
                updated_at: TimestampMillis::new(0),
            },
        });
        let participant = |id, ordinal, role, source, name: &str| ConversationParticipant {
            id,
            role,
            ordinal,
            enabled: true,
            muted: false,
            source,
            display_name: name.to_owned(),
            authored_description: None,
            model_selection: SnapshotSelection::Disabled,
            member_snapshot: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(0),
            updated_at: TimestampMillis::new(0),
        };
        let conversation = Conversation {
            id: conversation_id,
            lifecycle: lettuce_conversations::ConversationLifecycle::Active,
            title: "Group launch".into(),
            origin_conversation_id: None,
            origin_message_id: None,
            kind,
            active_branch_id: branch_id,
            participants: vec![
                participant(
                    user_participant,
                    0,
                    ParticipantRole::User,
                    ParticipantSource::User,
                    "User",
                ),
                participant(
                    first_participant,
                    1,
                    ParticipantRole::Character,
                    ParticipantSource::Character(first),
                    "Member 0",
                ),
                participant(
                    second_participant,
                    2,
                    ParticipantRole::Character,
                    ParticipantSource::Character(second),
                    "Member 1",
                ),
            ],
            current_settings: Some(CurrentConversationSettings::inherited(Revision::INITIAL)),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(0),
            updated_at: TimestampMillis::new(0),
        };
        crate::conversation::conversation_vertical_slice::save_conversation(
            &transaction,
            &conversation,
        )
        .expect("conversation");
        crate::conversation::conversation_vertical_slice::save_branch(
            &transaction,
            &ConversationBranch {
                label: None,
                label_updated_at: None,
                id: branch_id,
                conversation_id,
                parent_branch_id: None,
                fork_message_id: None,
                head_message_id: None,
                status: BranchStatus::Active,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(0),
                updated_at: TimestampMillis::new(0),
            },
        )
        .expect("branch");
        for reference in lettuce_conversations::conversation_snapshot_references(&conversation.kind)
        {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                    params![conversation_id.to_string(), reference.artifact_id.to_string()],
                )
                .expect("snapshot ref");
        }
        transaction
            .execute(
                "UPDATE conversation_settings SET chat_mode='conversation' WHERE conversation_id=?1",
                [conversation_id.to_string()],
            )
            .expect("legacy override");
        transaction.commit().expect("commit");
        connection
            .execute_batch(
                MIGRATIONS
                    .iter()
                    .find(|migration| migration.id == 30)
                    .expect("migration 30")
                    .checksum_source(),
            )
            .expect("migration 30");
    }
    let database = Database::open(&path).expect("upgrade");
    let connection = database.connection().expect("connection");
    assert_eq!(
        connection
            .query_row(
                "SELECT chat_mode FROM groups WHERE id=?1",
                [group_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .expect("group mode"),
        "roleplay"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT chat_mode FROM conversation_settings WHERE conversation_id=?1",
                [conversation_id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("settings mode"),
        None
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT json_extract(kind_json,'$.value.details.group.chat_mode') FROM conversations WHERE id=?1",
                [conversation_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .expect("launch mode"),
        "roleplay"
    );
    drop(connection);
    let aggregate = ConversationReader::get(&database, conversation_id).expect("load");
    let ConversationKind::Group(details) = &aggregate.conversation.kind else {
        panic!("group conversation");
    };
    assert_eq!(details.group.chat_mode, GroupChatModeSnapshot::Roleplay);
    drop(database);
    std::fs::remove_file(path).expect("remove test database");
}

#[test]
fn failed_table_rebuild_rolls_back_and_restores_foreign_keys() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 25)
        .collect();
    apply_migrations(&mut connection, &old).expect("old schema");
    connection
        .execute("INSERT INTO device_ui_state VALUES (1, '{}', 42)", [])
        .expect("settings");
    let failed = super::Migration {
        id: 26,
        step: super::MigrationStep::Sql("DROP TABLE device_ui_state; SELECT * FROM missing_table;"),
    };
    assert!(apply_migrations(&mut connection, &[failed]).is_err());
    assert_eq!(
        connection
            .query_row(
                "SELECT updated_at FROM device_ui_state WHERE id=1",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("rolled back row"),
        42
    );
    assert_eq!(
        connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))
            .expect("enforcement restored"),
        1
    );
    assert_eq!(recorded_migrations(&connection).len(), 25);
}

/// A Rust migration runs inside the migration transaction, may execute SQL for
/// data manipulation, is recorded in the ledger (so it runs once), and is locked
/// by its version tag exactly like an SQL migration's text.
#[test]
fn a_rust_migration_runs_sql_is_recorded_and_is_checksum_locked() {
    fn seed(transaction: &rusqlite::Transaction<'_>) -> Result<(), super::DatabaseError> {
        transaction.execute_batch(
            "CREATE TABLE widget (id INTEGER PRIMARY KEY, doubled INTEGER NOT NULL) STRICT;",
        )?;
        // Stand-in for real data manipulation: compute a value in Rust, write it.
        let base: i64 = 21;
        transaction.execute(
            "INSERT INTO widget (id, doubled) VALUES (1, ?1)",
            [base * 2],
        )?;
        Ok(())
    }
    let migration = super::Migration {
        id: 1,
        step: super::MigrationStep::Rust {
            tag: "widget-seed-v1",
            run: seed,
        },
    };

    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    apply_migrations(&mut connection, &[migration]).expect("rust migration");
    assert_eq!(
        connection
            .query_row("SELECT doubled FROM widget WHERE id = 1", [], |row| row
                .get::<_, i64>(0))
            .expect("row"),
        42,
        "the Rust migration computed and wrote the row via SQL"
    );
    let recorded = recorded_migrations(&connection);
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].0, 1,
        "the Rust migration is recorded in the ledger"
    );

    // Re-running is a no-op: the ledger already holds it.
    apply_migrations(&mut connection, &[migration]).expect("idempotent re-run");
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM widget", [], |row| row
                .get::<_, i64>(0))
            .expect("count"),
        1,
        "the recorded Rust migration does not run twice"
    );

    // Bumping the version tag is a checksum break, like editing an SQL migration.
    let retagged = super::Migration {
        id: 1,
        step: super::MigrationStep::Rust {
            tag: "widget-seed-v2",
            run: seed,
        },
    };
    assert!(matches!(
        apply_migrations(&mut connection, &[retagged]),
        Err(super::DatabaseError::MigrationChecksum { id: 1 })
    ));
}

#[test]
fn migration_23_upgrades_a_file_without_rewriting_existing_groups_or_checksums() {
    let path = std::env::temp_dir().join(format!("lettuce-migration-23-{}.db", GroupId::new()));
    let group_id = GroupId::new();
    let presentation = ChatAppearanceV1 {
        font_size: FontSize::Large,
        ..Default::default()
    };
    let encoded = serde_json::json!({ "format_version": 1, "value": presentation }).to_string();
    let history = {
        let mut connection = Connection::open(&path).expect("old file");
        configure(&connection, true).expect("configure old file");
        let old: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.id <= 22)
            .collect();
        apply_migrations(&mut connection, &old).expect("schema through migration 22");
        connection.execute(
            "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Existing group','existing group','roleplay','inherit','heuristic','manual',0,?2,17,100,200)",
            params![group_id.to_string(), encoded],
        ).expect("existing group with historical appearance");
        recorded_migrations(&connection)
    };
    let database = Database::open(&path).expect("automatically upgrade existing file");
    let existing = GroupRepository::get(&database, group_id)
        .expect("read group")
        .expect("preserved group");
    assert_eq!(existing.group.name, "Existing group");
    assert_eq!(existing.group.revision.get(), 17);
    assert_eq!(existing.group.created_at.get(), 100);
    assert_eq!(existing.group.updated_at.get(), 200);
    assert_eq!(existing.group.presentation, presentation);
    assert_eq!(existing.group.presentation_overrides, None);
    let upgraded = {
        let connection = database.connection().expect("connection");
        let upgraded = recorded_migrations(&connection);
        assert_eq!(&upgraded[..history.len()], history.as_slice());
        assert_eq!(upgraded.iter().filter(|entry| entry.0 == 23).count(), 1);
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity");
        assert_eq!(integrity, "ok");
        upgraded
    };
    drop(database);
    let reopened = Database::open(&path).expect("repeat startup");
    assert_eq!(
        recorded_migrations(&reopened.connection().expect("connection")),
        upgraded
    );
    assert_eq!(
        GroupRepository::get(&reopened, group_id).expect("read again"),
        Some(existing)
    );
    drop(reopened);
    std::fs::remove_file(path).expect("remove test database");
}

#[test]
fn migration_25_upgrades_a_file_without_rewriting_existing_groups_or_checksums() {
    let path = std::env::temp_dir().join(format!("lettuce-migration-25-{}.db", GroupId::new()));
    let group_id = GroupId::new();
    let history = {
        let mut connection = Connection::open(&path).expect("old file");
        configure(&connection, true).expect("configure old file");
        let old: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.id <= 24)
            .collect();
        apply_migrations(&mut connection, &old).expect("schema through migration 24");
        connection.execute(
            "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Existing group','existing group','roleplay','inherit','heuristic','manual',1,'{\"format_version\":1,\"value\":{}}',17,100,200)",
            params![group_id.to_string()],
        ).expect("existing group");
        recorded_migrations(&connection)
    };
    let database = Database::open(&path).expect("automatically upgrade existing file");
    {
        let connection = database.connection().expect("connection");
        let row: (i64, i64, i64, i64, i64, i64) = connection
            .query_row(
                "SELECT time_awareness, disable_character_notes, disable_character_lorebooks, revision, created_at, updated_at FROM groups WHERE id = ?1",
                [group_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )
            .expect("existing group row");
        assert_eq!(row, (0, 0, 1, 17, 100, 200));
        let notes: i64 = connection
            .query_row("SELECT count(*) FROM group_scheduled_notes", [], |row| {
                row.get(0)
            })
            .expect("notes table");
        assert_eq!(notes, 0);
        let override_column: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('conversation_settings') WHERE name = 'disable_character_notes'",
                [],
                |row| row.get(0),
            )
            .expect("override column");
        assert_eq!(override_column, 1);
        let upgraded = recorded_migrations(&connection);
        assert_eq!(&upgraded[..history.len()], history.as_slice());
        assert_eq!(upgraded.iter().filter(|entry| entry.0 == 25).count(), 1);
    }
    drop(database);
    std::fs::remove_file(path).expect("remove test database");
}

#[test]
fn migration_31_defaults_existing_group_companion_mode_off() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 30)
        .collect();
    apply_migrations(&mut connection, &old).expect("schema through migration 30");
    let group_id = GroupId::new();
    connection
        .execute(
            "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Existing group','existing group','roleplay','inherit','heuristic','manual',1,'{\"format_version\":1,\"value\":{}}',17,100,200)",
            params![group_id.to_string()],
        )
        .expect("existing group");
    apply_migrations(&mut connection, &MIGRATIONS[..31]).expect("schema through migration 31");
    let companion_mode: i64 = connection
        .query_row(
            "SELECT companion_mode FROM groups WHERE id = ?1",
            [group_id.to_string()],
            |row| row.get(0),
        )
        .expect("existing group companion mode");
    assert_eq!(companion_mode, 0);
    let override_column: i64 = connection
        .query_row(
            "SELECT count(*) FROM pragma_table_info('conversation_settings') WHERE name = 'companion_mode'",
            [],
            |row| row.get(0),
        )
        .expect("override column");
    assert_eq!(override_column, 1);
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 31).count(), 1);
}

#[test]
fn migration_32_defaults_existing_group_companion_memory_on() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 31)
        .collect();
    apply_migrations(&mut connection, &old).expect("schema through migration 31");
    let group_id = GroupId::new();
    connection
        .execute(
            "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Existing group','existing group','roleplay','inherit','heuristic','manual',1,'{\"format_version\":1,\"value\":{}}',17,100,200)",
            params![group_id.to_string()],
        )
        .expect("existing group");
    apply_migrations(&mut connection, &MIGRATIONS[..32]).expect("schema through migration 32");
    let memories: i64 = connection
        .query_row(
            "SELECT companion_personal_memories FROM groups WHERE id = ?1",
            [group_id.to_string()],
            |row| row.get(0),
        )
        .expect("existing group personal memories");
    assert_eq!(memories, 1);
    let write_back: i64 = connection
        .query_row(
            "SELECT companion_memory_write_back FROM groups WHERE id = ?1",
            [group_id.to_string()],
            |row| row.get(0),
        )
        .expect("existing group memory write-back");
    assert_eq!(write_back, 1);
    for column in ["companion_personal_memories", "companion_memory_write_back"] {
        let override_column: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('conversation_settings') WHERE name = ?1",
                [column],
                |row| row.get(0),
            )
            .expect("override column");
        assert_eq!(override_column, 1);
    }
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 32).count(), 1);
}

#[test]
fn migration_33_adds_group_companion_memory_spaces() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 32)
        .collect();
    apply_migrations(&mut connection, &old).expect("schema through migration 32");
    apply_migrations(&mut connection, &MIGRATIONS[..33]).expect("schema through migration 33");
    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('group_companion_memory_spaces') ORDER BY cid")
        .expect("columns")
        .query_map([], |row| row.get(0))
        .expect("column rows")
        .collect::<Result<_, _>>()
        .expect("columns");
    assert_eq!(
        columns,
        vec!["conversation_id", "branch_id", "character_id", "space_id",]
    );
    let index: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND name = 'group_companion_memory_spaces_space_idx'",
            [],
            |row| row.get(0),
        )
        .expect("index");
    assert_eq!(index, 1);
    let foreign_key_tables: std::collections::BTreeSet<String> = connection
        .prepare("SELECT \"table\" FROM pragma_foreign_key_list('group_companion_memory_spaces')")
        .expect("foreign keys")
        .query_map([], |row| row.get(0))
        .expect("foreign key rows")
        .collect::<Result<_, _>>()
        .expect("foreign keys");
    assert_eq!(
        foreign_key_tables,
        [
            "characters",
            "conversation_branches",
            "conversations",
            "memory_spaces"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 33).count(), 1);
}

#[test]
fn migration_35_allows_one_growth_run_per_member_of_a_memory_run() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let old: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 34)
        .collect();
    apply_migrations(&mut connection, &old).expect("schema through migration 34");
    connection
        .execute_batch("BEGIN")
        .expect("begin growth fixture");

    let conversation_id = ConversationId::new();
    let branch_id = ConversationBranchId::new();
    let space_id = MemorySpaceId::new();
    let run_id = DynamicMemoryRunId::new();
    let attempt_id = DynamicMemoryAttemptId::new();
    let first = CharacterId::new();
    let second = CharacterId::new();
    let growth_job = JobId::new();
    let other_growth_job = JobId::new();
    let duplicate_growth_job = JobId::new();
    let consolidation_job = JobId::new();
    let memory_job = JobId::new();

    for (character, name) in [(&first, "Ada"), (&second, "Bea")] {
        connection
            .execute(
                "INSERT INTO characters (id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at) VALUES (?1,'active',?2,?3,'{}','{}','{}','companion','manual',0,'{}',1,1,1)",
                params![character.to_string(), name, name.to_lowercase()],
            )
            .expect("character");
    }
    connection
        .execute(
            "INSERT INTO conversations (id,kind,lifecycle,title,active_branch_id,kind_json,revision,created_at,updated_at) VALUES (?1,'direct','active','Growth',?2,'{\"format_version\":1,\"value\":{\"kind\":\"direct\"}}',1,1,1)",
            params![conversation_id.to_string(), branch_id.to_string()],
        )
        .expect("conversation");
    connection
        .execute(
            "INSERT INTO conversation_branches (conversation_id,id,status,revision,created_at,updated_at) VALUES (?1,?2,'active',1,1,1)",
            params![conversation_id.to_string(), branch_id.to_string()],
        )
        .expect("branch");
    connection
        .execute(
            "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
            [space_id.to_string()],
        )
        .expect("memory space");
    connection
        .execute(
            "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id,pooled) VALUES (?1,?2,?3,0)",
            params![
                conversation_id.to_string(),
                branch_id.to_string(),
                space_id.to_string()
            ],
        )
        .expect("memory binding");
    connection
        .execute(
            "INSERT INTO dynamic_memory_runs (id,conversation_id,branch_id,space_id,time_awareness_enabled,supersession_enabled,structured_fallback_format,summary_message_interval,summary_window_start,summary_window_end,starting_memory_json,profile_json,tool_request_json,created_at) VALUES (?1,?2,?3,?4,0,0,'xml',1,0,1,'{\"format_version\":1,\"value\":{}}','{\"format_version\":1,\"value\":{}}','{\"format_version\":1,\"value\":{\"definitions\":[]}}',1)",
            params![
                run_id.to_string(),
                conversation_id.to_string(),
                branch_id.to_string(),
                space_id.to_string()
            ],
        )
        .expect("memory run");
    connection
        .execute(
            "INSERT INTO dynamic_memory_run_attempts (job_attempt,run_id,id,ordinal,retry_parent_id,job_id,status,failure,revision,created_at,started_at,finished_at,updated_at) VALUES (NULL,?1,?2,0,NULL,?3,'succeeded',NULL,1,1,2,3,3)",
            params![
                run_id.to_string(),
                attempt_id.to_string(),
                memory_job.to_string()
            ],
        )
        .expect("memory attempt");
    for job in [&growth_job, &other_growth_job, &duplicate_growth_job] {
        connection
            .execute(
                "INSERT INTO jobs (id,idempotency_key,kind,subject_kind,subject_id,state,priority,parent_id,lease_expires_at,created_at,updated_at,spec_json,snapshot_json) VALUES (?1,NULL,'companion_growth','conversation',?2,'queued','background',NULL,NULL,1,1,'{}','{}')",
                params![job.to_string(), conversation_id.to_string()],
            )
            .expect("growth job");
    }
    connection
        .execute(
            "INSERT INTO jobs (id,idempotency_key,kind,subject_kind,subject_id,state,priority,parent_id,lease_expires_at,created_at,updated_at,spec_json,snapshot_json) VALUES (?1,NULL,'companion_consolidation','conversation',?2,'queued','background',NULL,NULL,1,1,'{}','{}')",
            params![consolidation_job.to_string(), conversation_id.to_string()],
        )
        .expect("consolidation job");
    fn insert_growth(
        connection: &Connection,
        job: &JobId,
        character: CharacterId,
        operation: &str,
        conversation_id: ConversationId,
        run_id: DynamicMemoryRunId,
        attempt_id: DynamicMemoryAttemptId,
    ) -> rusqlite::Result<usize> {
        connection.execute(
            "INSERT INTO companion_growth_runs (job_id,conversation_id,character_id,memory_run_id,memory_attempt_id,operation_id,expected_soul_revision,created_at,run_json,proposal_checkpoint_json,reduced_at) VALUES (?1,?2,?3,?4,?5,?6,1,1,'{}',NULL,NULL)",
            params![
                job.to_string(),
                conversation_id.to_string(),
                character.to_string(),
                run_id.to_string(),
                attempt_id.to_string(),
                operation
            ],
        )
    }
    insert_growth(
        &connection,
        &growth_job,
        first,
        "growth-operation-one",
        conversation_id,
        run_id,
        attempt_id,
    )
    .expect("existing growth run");
    connection
        .execute(
            "INSERT INTO companion_consolidation_runs (job_id,growth_job_id,conversation_id,character_id,operation_id,expected_soul_revision,created_at,run_json,proposal_checkpoint_json,reduced_at) VALUES (?1,?2,?3,?4,'consolidation-operation',1,1,'{}',NULL,NULL)",
            params![
                consolidation_job.to_string(),
                growth_job.to_string(),
                conversation_id.to_string(),
                first.to_string()
            ],
        )
        .expect("consolidation run");
    connection
        .execute_batch("COMMIT")
        .expect("commit growth fixture");

    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade");
    let surviving: (String, String, String) = connection
        .query_row(
            "SELECT character_id,memory_run_id,memory_attempt_id FROM companion_growth_runs WHERE job_id = ?1",
            [growth_job.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("existing growth run survived");
    assert_eq!(
        surviving,
        (
            first.to_string(),
            run_id.to_string(),
            attempt_id.to_string()
        )
    );
    let consolidation_growth: String = connection
        .query_row(
            "SELECT growth_job_id FROM companion_consolidation_runs WHERE job_id = ?1",
            [consolidation_job.to_string()],
            |row| row.get(0),
        )
        .expect("consolidation run still references its growth run");
    assert_eq!(consolidation_growth, growth_job.to_string());

    insert_growth(
        &connection,
        &other_growth_job,
        second,
        "growth-operation-two",
        conversation_id,
        run_id,
        attempt_id,
    )
    .expect("a second member may grow from the same memory run");
    assert!(
        insert_growth(
            &connection,
            &duplicate_growth_job,
            first,
            "growth-operation-three",
            conversation_id,
            run_id,
            attempt_id,
        )
        .is_err(),
        "one member may not grow twice from the same memory run"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM companion_growth_runs WHERE memory_run_id = ?1",
                [run_id.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .expect("growth run count"),
        2
    );
    assert!(
        connection
            .prepare("PRAGMA foreign_key_check")
            .expect("foreign key check")
            .query([])
            .expect("foreign key rows")
            .next()
            .expect("next")
            .is_none()
    );
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .expect("integrity"),
        "ok"
    );
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 35).count(), 1);
}

#[test]
fn migration_38_raises_only_the_old_default_duplicate_threshold() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let before: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 37)
        .collect();
    apply_migrations(&mut connection, &before).expect("old schema");
    let payload = serde_json::json!({
        "dynamic_memory": {"duplicate_threshold_basis_points": 7800, "max_entries": 200},
        "group_dynamic_memory": {"duplicate_threshold_basis_points": 8500}
    });
    connection
        .execute(
            "INSERT INTO app_settings(id,format_version,payload_json,revision,created_at,updated_at) VALUES (1,1,?1,1,1,1)",
            [payload.to_string()],
        )
        .expect("settings");
    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade");
    let stored: String = connection
        .query_row(
            "SELECT payload_json FROM app_settings WHERE id=1",
            [],
            |row| row.get(0),
        )
        .expect("payload");
    let stored: serde_json::Value = serde_json::from_str(&stored).expect("json");
    assert_eq!(
        stored["dynamic_memory"]["duplicate_threshold_basis_points"],
        9300
    );
    assert_eq!(stored["dynamic_memory"]["max_entries"], 200);
    assert_eq!(
        stored["group_dynamic_memory"]["duplicate_threshold_basis_points"],
        8500
    );
}

#[test]
fn migration_39_gives_existing_lorebook_entries_no_secondary_condition() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let before: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 38)
        .collect();
    apply_migrations(&mut connection, &before).expect("old schema");
    let book = lettuce_types::LorebookId::new();
    let entry = lettuce_types::LorebookEntryId::new();
    connection
        .execute(
            "INSERT INTO lorebooks(id,status,name,detection_policy,behavior_version,revision,created_at,updated_at) VALUES (?1,'active','Harbour','recent_message_window','legacy_v1',1,1,1)",
            [book.to_string()],
        )
        .expect("lorebook");
    connection
        .execute(
            "INSERT INTO lorebook_entries(id,lorebook_id,title,enabled,always_active,keywords_json,case_sensitive,match_mode,content,priority,ordinal,revision,created_at,updated_at) VALUES (?1,?2,'Lamp',1,0,?3,0,'literal','A lamp',0,0,1,1,1)",
            params![
                entry.to_string(),
                book.to_string(),
                r#"{"format_version":1,"value":["lamp"]}"#
            ],
        )
        .expect("entry");
    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade");
    let stored: (String, String) = connection
        .query_row(
            "SELECT secondary_keywords_json,secondary_logic FROM lorebook_entries WHERE id=?1",
            [entry.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored entry");
    assert_eq!(stored.0, r#"{"format_version":1,"value":[]}"#);
    assert_eq!(stored.1, "and_any");
    let details = crate::lorebook::lorebook_adapter::load_details(&connection, book)
        .expect("load")
        .expect("lorebook");
    assert_eq!(details.entries[0].keywords, vec!["lamp".to_owned()]);
    assert!(details.entries[0].secondary_keywords.is_empty());
    assert_eq!(
        details.entries[0].secondary_logic,
        lettuce_context::SecondaryKeywordLogic::AndAny
    );
    assert!(
        connection
            .execute(
                "UPDATE lorebook_entries SET secondary_logic='sometimes' WHERE id=?1",
                [entry.to_string()],
            )
            .is_err()
    );
}

#[test]
fn migration_51_preserves_existing_embeddings_and_allows_384_and_1024_dimensions() {
    let mut connection = Connection::open_in_memory().expect("in-memory connection");
    apply_migrations(&mut connection, &MIGRATIONS[..50]).expect("v50 schema");
    let space_id = lettuce_types::MemorySpaceId::new().to_string();
    let memory_id = lettuce_types::MemoryId::new().to_string();
    connection
        .execute(
            "INSERT INTO memory_spaces(id, revision) VALUES (?1, 1)",
            [&space_id],
        )
        .expect("space");
    let v5_blob = vec![0u8; 768 * 4];
    connection
        .execute(
            "INSERT INTO memory_embedding_projections(space_id, memory_id, source_revision, dimensions, source_text, status, vector, updated_at)
             VALUES (?1, ?2, 'v5', 768, 'existing memory', 'ready', ?3, 1)",
            params![&space_id, &memory_id, &v5_blob],
        )
        .expect("v5 row");
    // Before migration 51, 1024d is rejected by the CHECK constraint.
    let pro_blob = vec![0u8; 1024 * 4];
    assert!(
        connection
            .execute(
                "INSERT INTO memory_embedding_projections(space_id, memory_id, source_revision, dimensions, source_text, status, vector, updated_at)
                 VALUES (?1, ?2, 'v6-pro', 1024, 'existing memory', 'ready', ?3, 2)",
                params![&space_id, &memory_id, &pro_blob],
            )
            .is_err()
    );

    apply_migrations(&mut connection, MIGRATIONS).expect("upgrade to v51");

    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM memory_embedding_projections WHERE space_id = ?1 AND source_revision = 'v5' AND dimensions = 768",
            [&space_id],
            |row| row.get(0),
        )
        .expect("v5 preserved");
    assert_eq!(count, 1);

    let d384_blob = vec![0u8; 384 * 4];
    connection
        .execute(
            "INSERT INTO memory_embedding_projections(space_id, memory_id, source_revision, dimensions, source_text, status, vector, updated_at)
             VALUES (?1, ?2, 'v6', 384, 'existing memory', 'ready', ?3, 2)",
            params![&space_id, &memory_id, &d384_blob],
        )
        .expect("384d row");
    connection
        .execute(
            "INSERT INTO memory_embedding_projections(space_id, memory_id, source_revision, dimensions, source_text, status, vector, updated_at)
             VALUES (?1, ?2, 'v6-pro', 1024, 'existing memory', 'ready', ?3, 3)",
            params![&space_id, &memory_id, &pro_blob],
        )
        .expect("1024d row");
}

/// The schema that still has the checkpoint tables of group chats.
fn before_migration_76() -> &'static [Migration] {
    &MIGRATIONS[..MIGRATIONS
        .iter()
        .take_while(|migration| migration.id < 76)
        .count()]
}

#[test]
fn migration_69_gives_existing_group_checkpoints_no_persona_relationships() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let before: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 68)
        .collect();
    apply_migrations(&mut connection, &before).expect("old schema");
    connection
        .pragma_update(None, "foreign_keys", false)
        .expect("foreign keys off");
    connection
        .execute(
            "INSERT INTO group_companion_checkpoints (
               conversation_id, message_id, character_id, emotional_state_json,
               member_relationships_json, created_at
             ) VALUES ('conversation', 'message', 'character', '{}', '[]', 1)",
            [],
        )
        .expect("checkpoint");
    apply_migrations(&mut connection, before_migration_76()).expect("upgrade");
    let stored: String = connection
        .query_row(
            "SELECT persona_relationships_json FROM group_companion_checkpoints",
            [],
            |row| row.get(0),
        )
        .expect("stored checkpoint");
    assert_eq!(stored, "[]");
    assert!(
        connection
            .execute(
                "UPDATE group_companion_checkpoints SET persona_relationships_json = '{}'",
                [],
            )
            .is_err()
    );
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 69).count(), 1);
}

#[test]
fn migration_70_recomputes_the_persona_relationships_of_existing_group_checkpoints() {
    let mut connection = Connection::open_in_memory().expect("database");
    configure(&connection, false).expect("configure");
    let before: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.id <= 69)
        .collect();
    apply_migrations(&mut connection, &before).expect("old schema");
    connection
        .pragma_update(None, "foreign_keys", false)
        .expect("foreign keys off");
    connection
        .execute_batch(
            "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json, revision, created_at, updated_at)
             VALUES ('conversation', 'group', 'active', 'Group', 'branch', '{\"format_version\":1}', 1, 1, 1);
             INSERT INTO conversation_messages (conversation_id, id, branch_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, revision, created_at, updated_at)
             VALUES ('conversation', 'message', 'branch', 'system', 1, 1, 1, 'visible', 0, 0, 'revision', 1, 1, 1);
             INSERT INTO group_companion_checkpoints (conversation_id, message_id, character_id, emotional_state_json, member_relationships_json, created_at)
             VALUES ('conversation', 'message', 'character', '{}', '[]', 1);
             INSERT INTO group_companion_effects (conversation_id, message_id, character_id, ordinal, effect_json)
             VALUES ('conversation', 'message', 'character', 0,
                     '{\"reason\":\"social_event\",\"social_event\":\"apology\",\"relationship_change\":{\"target\":{\"kind\":\"persona\",\"persona_id\":null},\"delta\":{\"closeness\":0.0,\"trust\":0.25,\"affection\":0.0,\"tension\":0.0,\"stability\":0.0}}}');",
        )
        .expect("older group chat");
    apply_migrations(&mut connection, before_migration_76()).expect("upgrade");
    let (persona, trust): (Option<String>, f64) = connection
        .query_row(
            "SELECT json_extract(persona_relationships_json, '$[0].persona_id'),
                    json_extract(persona_relationships_json, '$[0].state.trust')
               FROM group_companion_checkpoints",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored checkpoint");
    assert_eq!(persona, None);
    assert!((trust - 0.35).abs() < 1e-9);
    let upgraded = recorded_migrations(&connection);
    assert_eq!(upgraded.iter().filter(|entry| entry.0 == 70).count(), 1);
}
