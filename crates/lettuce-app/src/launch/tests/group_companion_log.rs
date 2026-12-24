use super::*;

use lettuce_companions::{
    EffectSource, GroupCompanionMemberState, GroupCompanionRepository, GroupCompanionTurnWriter,
    GroupHearing, GroupLogEventKind, GroupLogRow,
};
use lettuce_conversations::{BeginGeneration, ConversationRepositoryError, GenerationFinalization};

use crate::companion::companion_turn::{CompanionLogWrite, prepare_reply_log, prepare_tail_log};
use crate::companion::group_companion_turn::prepare_group_message;

fn feeling(label: &str) -> ScenarioEmotionEngine {
    ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        windows: vec![vec![EmotionLabelScore {
            label: label.into(),
            score: 1.0,
            threshold: 0.0,
        }]],
    })))
}

fn at(offset: i64) -> TimestampMillis {
    TimestampMillis::new(NOW.get() + offset)
}

fn operation(value: &str) -> OperationToken {
    OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("a1".repeat(32)).expect("digest"),
    }
}

struct Chat {
    database: Database,
    id: lettuce_types::ConversationId,
    ada: CharacterId,
    bea: CharacterId,
}

impl Chat {
    fn new(operation_key: &str, companion_mode: bool) -> Self {
        let (database, conversation, ada, bea) =
            launch_group_companion(operation_key, companion_mode);
        Self {
            database,
            id: conversation.id,
            ada,
            bea,
        }
    }

    fn current(&self) -> lettuce_conversations::Conversation {
        ConversationReader::get(&self.database, self.id)
            .expect("conversation")
            .conversation
    }

    fn rows(&self, message_id: MessageId) -> Vec<GroupLogRow> {
        self.database
            .group_log_rows(self.id, &[message_id])
            .expect("rows")
    }

    fn row(&self, message_id: MessageId, member: CharacterId) -> GroupLogRow {
        let mut rows = self.rows(message_id);
        assert!(rows.iter().all(|row| row.source == EffectSource::Turn));
        rows.retain(|row| row.character_id == member);
        assert_eq!(rows.len(), 1, "one calculation per message and member");
        rows.remove(0)
    }

    fn state(&self, member: CharacterId) -> GroupCompanionMemberState {
        self.database
            .group_member_states(self.id, self.current().active_branch_id)
            .expect("states")
            .remove(&member)
            .expect("member")
    }

    /// Sends a user message and cancels the reply it started.
    fn send(&self, text: &str, label: &str, now: i64) -> MessageId {
        let sent = CompanionTurnCoordinator::new(&self.database, Some(&feeling(label)))
            .begin_send(
                &direct_send_command(&self.current(), &format!("log-send-{now}"), text),
                at(now),
                &CancellationToken::new(),
            )
            .expect("send");
        cancel_started_group_turn(
            &self.database,
            &sent.value,
            &format!("log-send-{now}"),
            NOW.get() + now + 1,
        );
        group_companion_user_message_id(&sent.value)
    }

    fn begin_reply(&self, speaker: CharacterId, now: i64) -> BeginGeneration {
        let current = self.current();
        CompanionTurnCoordinator::<_, ScenarioEmotionEngine>::new(&self.database, None)
            .begin_continue(
                &group_companion_continue_command(
                    &current,
                    group_companion_participant(&current, speaker),
                    &format!("log-reply-{now}"),
                ),
                at(now),
            )
            .expect("continue")
            .value
    }

    /// Finishes a started turn the way the generation does: classify the reply, then write both together.
    fn finish(
        &self,
        started: &BeginGeneration,
        speaker: CharacterId,
        existing: Option<(MessageId, u16)>,
        text: &str,
        label: &str,
        now: i64,
    ) -> GenerationFinalization {
        let mut turn = started.turn.clone();
        for (sequence, status) in [
            GenerationTurnStatus::Preparing,
            GenerationTurnStatus::ContextPrepared,
            GenerationTurnStatus::Running,
        ]
        .into_iter()
        .enumerate()
        {
            turn = self
                .database
                .append_event(
                    turn.id,
                    turn.revision,
                    &operation(&format!("log-stage-{now}-{sequence}")),
                    GenerationCheckpointEnvelope {
                        turn_id: turn.id,
                        attempt_id: started.attempt.id,
                        job_id: None,
                        correlation_id: None,
                        sequence: u64::try_from(sequence + 1).expect("sequence"),
                        event: GenerationCheckpointEvent::Stage { status },
                    },
                    at(now),
                )
                .expect("advance turn")
                .value;
        }
        let conversation = self.current();
        let draft = FinalizationDraft {
            parts: vec![MessagePart::Text { text: text.into() }],
            ordinal: existing.map_or(0, |(_, ordinal)| ordinal + 1),
            model: group_companion_participant_model(
                &conversation,
                group_companion_participant(&conversation, speaker),
            ),
            replay: None,
            outcome: GenerationCheckpointEvent::Completed,
            scene_follow_up: None,
        };
        let prepared = prepare_reply_log(
            &self.database,
            Some(&feeling(label)),
            &conversation,
            existing.map(|(message_id, _)| message_id),
            text,
            &CancellationToken::new(),
            at(now),
        )
        .expect("classify reply");
        let finalize = operation(&format!("log-finalize-{now}"));
        match prepared {
            Some(CompanionLogWrite::Group(prepared)) => {
                self.database.finalize_group_companion_generation(
                    turn.id,
                    started.attempt.id,
                    conversation.revision,
                    turn.revision,
                    &finalize,
                    draft,
                    UsageEventId::new(),
                    &prepared,
                    at(now),
                )
            }
            Some(_) => panic!("expected a group write"),
            None => self.database.finalize_generation(
                turn.id,
                started.attempt.id,
                conversation.revision,
                turn.revision,
                &finalize,
                draft,
                UsageEventId::new(),
                at(now),
            ),
        }
        .expect("finalize")
        .value
    }

    fn reply(
        &self,
        speaker: CharacterId,
        text: &str,
        label: &str,
        now: i64,
    ) -> GenerationFinalization {
        let started = self.begin_reply(speaker, now);
        self.finish(&started, speaker, None, text, label, now + 1)
    }

    fn begin_regenerate(
        &self,
        reply: &GenerationFinalization,
        speaker: Option<CharacterId>,
        now: i64,
    ) -> BeginGeneration {
        let current = self.current();
        self.database
            .begin_regenerate(
                &lettuce_conversations::RegenerateCandidate {
                    conversation_id: self.id,
                    branch_id: current.active_branch_id,
                    message_id: reply.assistant_message.id,
                    turn_id: reply.turn.id,
                    expected_revision: current.revision,
                    expected_turn_revision: reply.turn.revision,
                    operation: operation(&format!("log-regenerate-{now}")),
                    active_candidate_id: reply.candidate.id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: speaker
                        .map(|speaker| group_companion_participant(&current, speaker)),
                    swap_roles: false,
                },
                at(now),
            )
            .expect("regenerate")
            .value
    }

    fn edit(
        &self,
        message_id: MessageId,
        role: MessageRole,
        text: &str,
        label: &str,
        now: i64,
    ) -> Result<(), ConversationRepositoryError> {
        let command = EditMessage {
            conversation_id: self.id,
            message_id,
            expected_revision: self.current().revision,
            operation: operation(&format!("log-edit-{now}")),
            draft: MessageEditDraft {
                parts: vec![MessagePart::Text { text: text.into() }],
                visibility: MessageVisibility::Visible,
                pinned: false,
                scene_edited: false,
            },
        };
        match prepare_tail_log(
            &self.database,
            Some(&feeling(label)),
            self.id,
            message_id,
            role,
            text,
            &CancellationToken::new(),
            at(now),
        )
        .expect("classify edit")
        {
            Some(CompanionLogWrite::Group(prepared)) => self
                .database
                .edit_message_with_group_companion(&command, &prepared, at(now))
                .map(drop),
            Some(_) => panic!("expected a group write"),
            None => self.database.edit_message(&command, at(now)).map(drop),
        }
    }

    fn delete(&self, message_id: MessageId, now: i64) -> Result<(), ConversationRepositoryError> {
        ConversationRepository::delete_message(
            &self.database,
            &lettuce_conversations::TombstoneMessage {
                conversation_id: self.id,
                message_id,
                expected_revision: self.current().revision,
                operation: operation(&format!("log-delete-{now}")),
                descendants: lettuce_conversations::DescendantPolicy::Preserve,
            },
            at(now),
        )
        .map(drop)
    }
}

#[test]
fn every_message_books_every_member_once_and_moves_only_the_feelings_of_its_speaker() {
    let chat = Chat::new("group-log-once", true);
    let user = chat.send("Hello Ada.", "love", 10);
    let first = chat.reply(chat.ada, "Bea, look at this.", "anger", 20);
    let second = chat.reply(chat.bea, "I see it.", "sadness", 30);
    let messages = [
        user,
        first.assistant_message.id,
        second.assistant_message.id,
    ];
    for member in [chat.ada, chat.bea] {
        let rows = messages.map(|message_id| chat.row(message_id, member));
        assert_eq!(
            rows[1].pre_state.emotional_state,
            rows[0].calculated_state.emotional_state
        );
        assert_eq!(
            rows[2].pre_state.emotional_state,
            rows[1].calculated_state.emotional_state
        );
        assert_eq!(
            chat.state(member).emotional_state,
            rows[2].calculated_state.emotional_state
        );
        for row in &rows {
            let spoke = row.event.kind
                == GroupLogEventKind::Message {
                    hearing: GroupHearing::Spoke,
                };
            assert_eq!(
                row.pre_state.emotional_state.levels != row.calculated_state.emotional_state.levels,
                spoke
            );
        }
    }
    let hearing = |message_id, member| match chat.row(message_id, member).event.kind {
        GroupLogEventKind::Message { hearing } => hearing,
        other => panic!("unexpected row {other:?}"),
    };
    assert_eq!(hearing(messages[0], chat.ada), GroupHearing::Addressed);
    assert_eq!(hearing(messages[0], chat.bea), GroupHearing::Witnessed);
    assert_eq!(hearing(messages[1], chat.ada), GroupHearing::Spoke);
    assert_eq!(hearing(messages[1], chat.bea), GroupHearing::Addressed);
    assert_eq!(hearing(messages[2], chat.ada), GroupHearing::Addressed);
    assert_eq!(hearing(messages[2], chat.bea), GroupHearing::Spoke);
}

#[test]
fn a_swipe_and_a_candidate_switch_replace_the_reply_from_the_same_state() {
    let chat = Chat::new("group-log-swipe", true);
    chat.send("Hello Ada.", "love", 10);
    let first = chat.reply(chat.ada, "Good to see you.", "love", 20);
    let message_id = first.assistant_message.id;
    let members = [chat.ada, chat.bea];
    let before = members.map(|member| chat.row(message_id, member));

    let started = chat.begin_regenerate(&first, None, 30);
    assert_eq!(
        members.map(|member| chat.row(message_id, member)),
        before,
        "a started swipe changes nothing"
    );
    chat.finish(
        &started,
        chat.ada,
        Some((message_id, 0)),
        "Go away.",
        "anger",
        31,
    );
    let swiped = members.map(|member| chat.row(message_id, member));
    for (old, new) in before.iter().zip(&swiped) {
        assert_eq!(new.pre_state, old.pre_state);
        // Only the speaker's own feelings follow the new text.
        assert_eq!(
            new.calculated_state.emotional_state.levels
                != old.calculated_state.emotional_state.levels,
            new.character_id == chat.ada
        );
        assert_eq!(
            new.calculated_state.relationship_state.interaction_count,
            old.calculated_state.relationship_state.interaction_count
        );
        assert_eq!(
            chat.state(new.character_id).emotional_state,
            new.calculated_state.emotional_state
        );
    }

    let Some(CompanionLogWrite::Group(prepared)) = prepare_tail_log(
        &chat.database,
        Some(&feeling("love")),
        chat.id,
        message_id,
        MessageRole::Assistant,
        "Good to see you.",
        &CancellationToken::new(),
        at(40),
    )
    .expect("classify candidate") else {
        panic!("the last reply is tracked");
    };
    chat.database
        .choose_candidate_with_group_companion(
            &lettuce_conversations::ChooseCandidate {
                conversation_id: chat.id,
                message_id,
                candidate_id: first.candidate.id,
                expected_revision: chat.current().revision,
                operation: operation("log-choose"),
            },
            &prepared,
            at(40),
        )
        .expect("choose the first candidate");
    for (old, member) in before.iter().zip(members) {
        let back = chat.row(message_id, member);
        assert_eq!(back.pre_state, old.pre_state);
        assert_eq!(
            back.calculated_state.emotional_state.levels,
            old.calculated_state.emotional_state.levels
        );
    }
}

#[test]
fn a_regenerate_by_another_speaker_books_the_new_speaker() {
    let chat = Chat::new("group-log-other-speaker", true);
    chat.send("Hello both.", "love", 10);
    let first = chat.reply(chat.ada, "I am Ada.", "love", 20);
    let message_id = first.assistant_message.id;
    let started = chat.begin_regenerate(&first, Some(chat.bea), 30);
    let second = chat.finish(
        &started,
        chat.bea,
        Some((message_id, 0)),
        "I am Bea.",
        "joy",
        31,
    );
    assert_eq!(second.assistant_message.id, message_id);
    assert_eq!(chat.rows(message_id).len(), 2);
    let spoke = |member| {
        chat.row(message_id, member).event.kind
            == GroupLogEventKind::Message {
                hearing: GroupHearing::Spoke,
            }
    };
    assert!(spoke(chat.bea));
    assert!(!spoke(chat.ada));
}

#[test]
fn a_cancelled_and_a_repeated_generation_never_stack() {
    let chat = Chat::new("group-log-cancelled", true);
    let engine = feeling("love");
    let command = direct_send_command(&chat.current(), "log-repeat-send", "Hello Ada.");
    let coordinator = CompanionTurnCoordinator::new(&chat.database, Some(&engine));
    let sent = coordinator
        .begin_send(&command, at(10), &CancellationToken::new())
        .expect("send");
    let user = group_companion_user_message_id(&sent.value);
    let rows = chat.rows(user);
    let replayed = coordinator
        .begin_send(&command, at(11), &CancellationToken::new())
        .expect("repeated send");
    assert_eq!(group_companion_user_message_id(&replayed.value), user);
    assert_eq!(chat.rows(user), rows);
    cancel_started_group_turn(
        &chat.database,
        &sent.value,
        "log-repeat-send",
        NOW.get() + 12,
    );

    let cancelled = chat.begin_reply(chat.ada, 20);
    cancel_started_group_turn(
        &chat.database,
        &cancelled,
        "log-repeat-reply",
        NOW.get() + 21,
    );
    assert_eq!(chat.rows(user), rows);
    let state = chat.state(chat.ada);
    assert_eq!(
        state.emotional_state,
        chat.row(user, chat.ada).calculated_state.emotional_state
    );

    let reply = chat.reply(chat.ada, "Here I am.", "love", 30);
    let started = chat.begin_regenerate(&reply, None, 40);
    let before = chat.rows(reply.assistant_message.id);
    cancel_started_group_turn(&chat.database, &started, "log-repeat-swipe", NOW.get() + 41);
    assert_eq!(chat.rows(reply.assistant_message.id), before);
    assert_eq!(before.len(), 2);
}

#[test]
fn only_the_last_message_of_a_companion_group_can_be_edited_or_deleted() {
    let chat = Chat::new("group-log-tail", true);
    let user = chat.send("Hello Ada.", "love", 10);
    let after_user = [chat.ada, chat.bea].map(|member| chat.state(member));
    let reply = chat
        .reply(chat.ada, "Hello.", "love", 20)
        .assistant_message
        .id;
    let stood = chat.rows(reply);

    assert_eq!(
        chat.edit(user, MessageRole::User, "Changed.", "anger", 30)
            .expect_err("an older message"),
        ConversationRepositoryError::Unsupported {
            reason: lettuce_conversations::COMPANION_EDIT_ONLY_LAST,
        }
    );
    assert_eq!(
        chat.delete(user, 31).expect_err("an older message"),
        ConversationRepositoryError::Unsupported {
            reason: lettuce_conversations::COMPANION_DELETE_ONLY_LAST,
        }
    );
    assert_eq!(chat.rows(reply), stood);

    chat.edit(
        reply,
        MessageRole::Assistant,
        "Leave me alone.",
        "anger",
        40,
    )
    .expect("edit the last message");
    for old in &stood {
        let new = chat.row(reply, old.character_id);
        assert_eq!(new.pre_state, old.pre_state);
        // Only the speaker's own feelings follow the new text.
        assert_eq!(
            new.calculated_state.emotional_state.levels
                != old.calculated_state.emotional_state.levels,
            new.character_id == chat.ada
        );
        assert_eq!(new.event.kind, old.event.kind);
    }
    chat.delete(reply, 50).expect("delete the last message");
    assert_eq!(
        [chat.ada, chat.bea].map(|member| chat.state(member)),
        after_user
    );
    chat.edit(user, MessageRole::User, "Hello Bea.", "love", 60)
        .expect("the user message is last again");
    assert_eq!(
        chat.row(user, chat.bea).event.kind,
        GroupLogEventKind::Message {
            hearing: GroupHearing::Addressed
        }
    );
    assert_eq!(
        group_companion_persona_relationship(&chat.database, chat.id, chat.bea)
            .expect("addressed")
            .interaction_count,
        1
    );
    assert_eq!(
        group_companion_persona_relationship(&chat.database, chat.id, chat.ada),
        None,
        "the first wording is gone"
    );
}

#[test]
fn deleting_from_here_returns_every_member_to_the_message_that_stays() {
    let chat = Chat::new("group-log-rewind", true);
    let user = chat.send("Hello Ada.", "love", 10);
    let stood = [chat.ada, chat.bea].map(|member| chat.state(member));
    chat.reply(chat.ada, "No.", "anger", 20);
    chat.reply(chat.bea, "Stop it.", "sadness", 30);
    assert_ne!([chat.ada, chat.bea].map(|member| chat.state(member)), stood);
    crate::DynamicMemoryDeleteAfterCoordinator::new(&chat.database)
        .delete_after(
            &crate::DeleteAfterMessages {
                conversation_id: chat.id,
                after_message_id: user,
                expected_revision: chat.current().revision,
                operation: operation("log-rewind"),
                summary_message_interval: 20,
            },
            at(40),
        )
        .expect("delete from here");
    assert_eq!([chat.ada, chat.bea].map(|member| chat.state(member)), stood);
}

#[test]
fn every_branch_shows_its_own_state() {
    let chat = Chat::new("group-log-branches", true);
    let user = chat.send("Hello Ada.", "love", 10);
    let after_user = chat.state(chat.ada);
    chat.reply(chat.ada, "No.", "anger", 20);
    let on_root = chat.state(chat.ada);
    let root = chat.current();
    chat.database
        .fork_branch(
            &lettuce_conversations::ForkBranch {
                conversation_id: chat.id,
                source_branch_id: root.active_branch_id,
                at_message_id: Some(user),
                expected_revision: root.revision,
                operation: operation("log-fork"),
            },
            at(30),
        )
        .expect("fork");
    assert_eq!(chat.state(chat.ada), after_user);
    let other = chat.reply(chat.ada, "Yes.", "joy", 40).assistant_message.id;
    assert_eq!(
        chat.row(other, chat.ada).pre_state.emotional_state,
        after_user.emotional_state
    );
    let on_fork = chat.state(chat.ada);
    assert_ne!(on_fork, on_root);
    let fork = chat.current();
    for (branch_id, name, expected) in [
        (root.active_branch_id, "log-select-root", &on_root),
        (fork.active_branch_id, "log-select-fork", &on_fork),
    ] {
        chat.database
            .select_branch(
                &lettuce_conversations::SelectBranch {
                    conversation_id: chat.id,
                    branch_id,
                    expected_revision: chat.current().revision,
                    operation: operation(name),
                },
                at(60),
            )
            .expect("select branch");
        assert_eq!(&chat.state(chat.ada), expected);
    }
}

#[test]
fn a_new_persona_starts_its_own_relationship_and_leaves_the_old_one_standing() {
    let chat = Chat::new("group-log-persona", true);
    chat.send("Hello Ada.", "love", 10);
    let default_persona = group_companion_persona_relationship(&chat.database, chat.id, chat.ada)
        .expect("relationship");
    let persona = seed_persona(&chat.database, "Robin");
    let current = chat.current();
    let mut prepared = prepare_group_message(
        &chat.database,
        Some(&feeling("anger")),
        &current,
        "Hello Ada, I am Robin.",
        at(20),
        &CancellationToken::new(),
    )
    .expect("prepare")
    .expect("companion group");
    prepared.persona_id = Some(persona);
    let sent = chat
        .database
        .begin_group_companion_send(
            &direct_send_command(&current, "log-persona-send", "Hello Ada, I am Robin."),
            &prepared,
            at(20),
        )
        .expect("send as Robin");
    let message_id = group_companion_user_message_id(&sent.value);
    cancel_started_group_turn(&chat.database, &sent.value, "log-persona", NOW.get() + 21);
    let row = chat.row(message_id, chat.ada);
    assert_eq!(row.persona_id, Some(persona));
    assert_eq!(row.calculated_state.relationship_state.interaction_count, 1);
    assert_eq!(
        group_companion_persona_relationship(&chat.database, chat.id, chat.ada),
        Some(default_persona.clone())
    );

    // The answer to Robin belongs to Robin, though the chat shows the default persona again.
    let reply = chat
        .reply(chat.ada, "Hello Robin.", "love", 30)
        .assistant_message
        .id;
    assert_eq!(chat.row(reply, chat.ada).persona_id, Some(persona));
    assert_eq!(
        group_companion_persona_relationship(&chat.database, chat.id, chat.ada),
        Some(default_persona)
    );
}

#[test]
fn a_reply_naming_the_persona_is_about_the_persona_even_after_another_member_spoke() {
    let chat = Chat::new("group-log-names-persona", true);
    chat.send("Hello both.", "love", 10);
    chat.reply(chat.bea, "Nice weather.", "joy", 20);
    let unnamed = chat
        .reply(chat.ada, "It is.", "joy", 30)
        .assistant_message
        .id;
    assert_eq!(chat.row(unnamed, chat.ada).counterpart, Some(chat.bea));
    let without_persona = chat
        .reply(chat.ada, "Tell me, Robin.", "joy", 40)
        .assistant_message
        .id;
    assert_eq!(
        chat.row(without_persona, chat.ada).counterpart,
        Some(chat.bea)
    );
    let persona = seed_persona(&chat.database, "Robin");
    let revision = PersonaRepository::get_default_snapshot(&chat.database)
        .expect("default")
        .state
        .revision;
    PersonaRepository::set_default(&chat.database, persona, revision, NOW).expect("set default");
    let named = chat
        .reply(chat.ada, "Tell me, Robin.", "joy", 50)
        .assistant_message
        .id;
    let row = chat.row(named, chat.ada);
    assert_eq!(row.counterpart, None);
    assert!(
        row.calculated_state.relationship_state.closeness
            > row.pre_state.relationship_state.closeness
    );
    assert_eq!(
        chat.row(named, chat.bea).event.kind,
        GroupLogEventKind::Message {
            hearing: GroupHearing::Witnessed
        }
    );
}

#[test]
fn a_message_naming_only_an_absent_member_addresses_nobody() {
    let chat = Chat::new("group-log-absent", true);
    let user = chat.send("Hello both.", "love", 10);
    let branch_id = chat.current().active_branch_id;
    chat.database
        .commit_api_operation(
            "group_message_audience_set",
            "log-away",
            "digest",
            at(20),
            |scope| {
                scope
                    .apply_group_audience_correction(
                        chat.id,
                        branch_id,
                        &lettuce_companions::GroupAudienceCorrection {
                            message_id: user,
                            character_id: chat.bea,
                            heard: false,
                            scope: lettuce_memory::AudienceScope::Onward,
                        },
                        at(20),
                    )
                    .map(|_| ())
            },
        )
        .expect("Bea leaves");
    let message_id = chat.send("Bea, where are you?", "love", 30);
    let rows = chat.rows(message_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].character_id, chat.ada);
    assert_eq!(
        rows[0].event.kind,
        GroupLogEventKind::Message {
            hearing: GroupHearing::Witnessed
        }
    );
}

#[test]
fn a_group_without_companion_mode_keeps_no_log_and_no_lock() {
    let chat = Chat::new("group-log-plain", false);
    let user = chat.send("Hello Ada.", "love", 10);
    let reply = chat
        .reply(chat.ada, "Hello.", "love", 20)
        .assistant_message
        .id;
    assert!(chat.rows(user).is_empty());
    assert!(chat.rows(reply).is_empty());
    chat.edit(user, MessageRole::User, "Hello again.", "love", 30)
        .expect("an older message stays editable");
    chat.delete(user, 40)
        .expect("an older message stays deletable");
    assert!(chat.rows(user).is_empty());
}

#[test]
fn messages_sent_while_companion_mode_was_off_are_heard_but_never_booked() {
    let chat = Chat::new("group-log-mode", true);
    chat.send("Hello Ada.", "love", 10);
    let stood = chat.state(chat.ada);
    set_group_companion_mode(
        &chat.database,
        chat.id,
        false,
        "log-mode-off",
        NOW.get() + 20,
    );
    let unbooked = chat.send("Hello Ada.", "anger", 30);
    set_group_companion_mode(&chat.database, chat.id, true, "log-mode-on", NOW.get() + 40);
    let next = chat.send("Hello Ada.", "joy", 50);
    assert!(chat.rows(unbooked).is_empty());
    assert_eq!(
        chat.row(next, chat.ada).pre_state.emotional_state,
        stood.emotional_state
    );
    let audience = chat
        .database
        .branch_audience(chat.id, chat.current().active_branch_id)
        .expect("audience");
    assert_eq!(
        audience.audience[&unbooked],
        std::collections::BTreeSet::from([chat.ada, chat.bea])
    );
}
