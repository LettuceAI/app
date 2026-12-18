use lettuce_companions::{
    CompanionStateOwner, EffectSource, EmotionClassification, EmotionLabelScore,
    GroupAudienceChange, GroupCompanionRepository, GroupLogRow, GroupSocialEvent,
    GroupSocialEventCatalog, PreparedGroupMessage, group_audience_row, group_social_rows,
    signals_from_classification,
};
use lettuce_sync::{IncomingChangeRepository, LocalChangeJournal};
use lettuce_types::{DynamicMemoryRunId, TimestampMillis};
use rusqlite::Transaction;

use crate::Database;
use crate::backup::restore_writer::tests::{SharedGroupState, shared_group_state};
use crate::conversation::group_companion_log as log;

fn sync_to(from: &Database, to: &Database, at: i64) {
    from.journal_current_state(TimestampMillis::new(at)).expect("scan");
    let batch = from
        .outbound_changes(
            &to.local_frontier().expect("target frontier"),
            lettuce_sync::MAX_OUTBOUND_CHANGES,
            lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
        )
        .expect("outbound");
    let id = lettuce_types::OperationId::new();
    to.stage_incoming_batch(
        lettuce_sync::SyncDeviceId::new(),
        id,
        &lettuce_sync::canonical_batch_hash(&batch.changes),
        &batch.changes,
        TimestampMillis::new(at),
    )
    .expect("stage");
    let result = to
        .apply_incoming_batch(id, TimestampMillis::new(at + 1))
        .expect("apply");
    assert_eq!(result.state, lettuce_sync::IncomingBatchState::Committed);
}

fn write(database: &Database, work: impl FnOnce(&Transaction<'_>)) {
    let mut connection = database.connection().expect("connection");
    let tx = connection.transaction().expect("transaction");
    work(&tx);
    tx.commit().expect("commit");
}

fn say(database: &Database, chat: &SharedGroupState, label: &str) {
    let prepared = PreparedGroupMessage {
        conversation_id: chat.conversation_id,
        persona_id: None,
        members: vec![chat.character_id],
        named: Vec::new(),
        names_persona: false,
        signals: signals_from_classification(&EmotionClassification {
            labels: vec![EmotionLabelScore { label: label.into(), score: 0.9, threshold: 0.0 }],
            confidence: 0.9,
        }),
        at: TimestampMillis::new(10),
    };
    write(database, |tx| {
        log::write_group_message_in(tx, &prepared, chat.message_id, TimestampMillis::new(20))
            .expect("turn");
    });
}

fn rows(database: &Database, chat: &SharedGroupState) -> Vec<GroupLogRow> {
    let mut rows =
        database.group_log_rows(chat.conversation_id, &[chat.message_id]).expect("rows");
    for row in &mut rows {
        row.updated_at = row.created_at;
    }
    rows
}

#[test]
fn every_kind_of_group_row_reaches_the_other_device_and_later_changes_replace_it() {
    let source = shared_group_state();
    let target = Database::open_in_memory().expect("target");
    let now = TimestampMillis::new(30);
    say(&source.database, &source, "anger");
    write(&source.database, |tx| {
        let chat = source.conversation_id;
        let mut brought = lettuce_companions::initial_runtime_state(
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        brought.relationship_state.trust = 0.75;
        let branch: String = tx
            .query_row("SELECT active_branch_id FROM conversations WHERE id = ?1", [chat.to_string()], |row| row.get(0))
            .expect("branch");
        tx.execute(
            "UPDATE conversation_branches SET head_message_id = ?2 WHERE id = ?1",
            [&branch, &source.message_id.to_string()],
        )
        .expect("branch head");
        log::carry_into_group_in(
            tx,
            chat,
            branch.parse().expect("branch id"),
            CompanionStateOwner {
                conversation_id: chat,
                character_id: source.character_id,
                persona_id: None,
            },
            brought,
            now,
        )
        .expect("carry");
        let catalog = GroupSocialEventCatalog::from_json(
            r#"{"version":1,"kinds":[{"kind":"apology","emotion":{"hurt":-0.1},
                "relationship":{"closeness":0.0,"trust":0.1,"affection":0.0,"tension":-0.1,"stability":0.0},
                "witness_emotion":null}]}"#,
        )
        .expect("catalog");
        let stored = log::group_log_rows_in(tx, chat, &[source.message_id]).expect("rows");
        let found = group_social_rows(
            &[source.character_id],
            &[source.message_id],
            &Default::default(),
            &[(source.message_id, [source.character_id].into())].into(),
            &stored,
            None,
            &[GroupSocialEvent {
                kind: "apology".into(),
                from: None,
                to: source.character_id,
                source_message_id: source.message_id,
            }],
            &catalog,
            Some(DynamicMemoryRunId::new()),
            now,
        );
        assert_eq!(found.rows.len(), 1);
        let mut added = found.rows;
        added.push(group_audience_row(
            source.message_id,
            None,
            source.character_id,
            None,
            GroupAudienceChange::LeftAudience,
            true,
            None,
            now,
        ));
        log::add_group_log_rows_in(tx, chat, added, now).expect("events");
    });
    let sent = rows(&source.database, &source);
    for kind in [EffectSource::Turn, EffectSource::Social, EffectSource::Audience, EffectSource::Carry] {
        assert_eq!(sent.iter().filter(|row| row.source == kind).count(), 1, "{kind:?}");
    }

    sync_to(&source.database, &target, 100);

    let states = |database: &Database| {
        database.group_member_states_at(source.conversation_id, source.message_id).expect("states")
    };
    assert_eq!(rows(&target, &source), sent);
    assert_eq!(states(&target), states(&source.database));

    // The other device books the message again; its rows replace the ones here instead of adding to them.
    say(&target, &source, "love");
    let changed = rows(&target, &source);
    assert_ne!(changed, sent);
    sync_to(&target, &source.database, 200);
    assert_eq!(rows(&source.database, &source), changed);
    assert_eq!(states(&source.database), states(&target));
}

#[test]
fn no_device_offers_checkpoints_of_group_chats_any_more() {
    let source = shared_group_state();
    say(&source.database, &source, "anger");
    source.database.journal_current_state(TimestampMillis::new(50)).expect("scan");
    let kinds: i64 = source
        .database
        .connection()
        .expect("connection")
        .query_row(
            "SELECT count(*) FROM sync_changes WHERE entity_kind = 'group_companion_message'",
            [],
            |row| row.get(0),
        )
        .expect("kinds");
    assert_eq!(kinds, 0);
}
