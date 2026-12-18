use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use lettuce_companions::{
    GroupBranchAudience, GroupCompanionMemberState, GroupCompanionRepository,
    GroupCompanionRepositoryError, GroupCompanionTurnWriter, GroupLogRow,
    GroupMessageAudienceMember, PreparedGroupMessage,
};
use lettuce_conversations::{
    ChooseCandidate, ChooseCandidateResult, ConversationRepositoryError, EditMessage,
    EditMessageResult, FinalizationDraft, GenerationFinalizationResult, OperationToken,
    SendConversation, SendConversationResult,
};
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, GenerationAttemptId, GenerationTurnId,
    MemorySpaceId, MessageId, Revision, TimestampMillis, UsageEventId,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::{conversation_mutations as mutations, group_companion_log as log};
use crate::Database;

type Error = GroupCompanionRepositoryError;

pub(crate) fn failure(error: impl std::fmt::Debug) -> Error {
    Error::Failure {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn corrupt(error: impl std::fmt::Debug) -> Error {
    Error::Corrupt {
        reason: format!("{error:?}"),
    }
}


impl GroupCompanionRepository for Database {
    fn group_member_states(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
        self.read_group_log(|tx| log::group_member_states_in(tx, conversation_id, branch_id))
    }

    fn group_member_states_at(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
        self.read_group_log(|tx| log::group_member_states_at_in(tx, conversation_id, message_id))
    }

    fn group_logged_members(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<BTreeSet<CharacterId>, Error> {
        self.read_group_log(|tx| log::group_logged_members_in(tx, conversation_id, branch_id))
    }

    fn group_log_rows(
        &self,
        conversation_id: ConversationId,
        message_ids: &[MessageId],
    ) -> Result<Vec<GroupLogRow>, Error> {
        self.read_group_log(|tx| log::group_log_rows_in(tx, conversation_id, message_ids))
    }

    fn branch_audience(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<GroupBranchAudience, Error> {
        self.read_group_log(|tx| log::group_branch_audience_in(tx, conversation_id, branch_id))
    }

    fn perspective_space(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        character_id: CharacterId,
    ) -> Result<Option<MemorySpaceId>, Error> {
        let connection = self.connection().map_err(failure)?;
        connection
            .query_row(
                "SELECT space_id FROM group_companion_memory_spaces
                 WHERE conversation_id = ?1 AND branch_id = ?2 AND character_id = ?3",
                params![
                    conversation_id.to_string(),
                    branch_id.to_string(),
                    character_id.to_string()
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(failure)?
            .map(|value| MemorySpaceId::from_str(&value).map_err(corrupt))
            .transpose()
    }

    fn ensure_perspective_space(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        character_id: CharacterId,
    ) -> Result<MemorySpaceId, Error> {
        let mut connection = self.connection().map_err(failure)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let existing = transaction
            .query_row(
                "SELECT space_id FROM group_companion_memory_spaces
                 WHERE conversation_id = ?1 AND branch_id = ?2 AND character_id = ?3",
                params![
                    conversation_id.to_string(),
                    branch_id.to_string(),
                    character_id.to_string()
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(failure)?;
        if let Some(value) = existing {
            return MemorySpaceId::from_str(&value).map_err(corrupt);
        }
        let space_id = crate::memory::memory_adapter::create_perspective_space_in(
            &transaction,
            conversation_id,
            branch_id,
            character_id,
        )
        .map_err(failure)?;
        transaction.commit().map_err(failure)?;
        Ok(space_id)
    }
}

impl Database {
    fn read_group_log<T>(
        &self,
        read: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let connection = self.connection().map_err(failure)?;
        let transaction = connection.unchecked_transaction().map_err(failure)?;
        read(&transaction)
    }

    pub fn group_message_audience(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        message_id: MessageId,
    ) -> Result<Vec<GroupMessageAudienceMember>, GroupCompanionRepositoryError> {
        self.read_group_log(|tx| {
            log::group_message_audience_in(tx, conversation_id, branch_id, message_id)
        })
    }
}

pub(crate) fn ensure_perspective_space_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    character_id: CharacterId,
) -> Result<MemorySpaceId, Error> {
    let existing = transaction
        .query_row(
            "SELECT space_id FROM group_companion_memory_spaces
             WHERE conversation_id = ?1 AND branch_id = ?2 AND character_id = ?3",
            params![
                conversation_id.to_string(),
                branch_id.to_string(),
                character_id.to_string()
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(failure)?;
    if let Some(value) = existing {
        return MemorySpaceId::from_str(&value).map_err(corrupt);
    }
    crate::memory::memory_adapter::create_perspective_space_in(
        transaction,
        conversation_id,
        branch_id,
        character_id,
    )
    .map_err(failure)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudienceCorrectionOutcome {
    Applied,
    AlreadyApplied,
    Invalid,
    UserSet,
}

fn conversation_error(error: Error) -> ConversationRepositoryError {
    match error {
        Error::Conflict => ConversationRepositoryError::Conflict,
        Error::Invalid { reason } | Error::Corrupt { reason } | Error::Failure { reason } => {
            ConversationRepositoryError::Storage { reason }
        }
    }
}

impl GroupCompanionTurnWriter for Database {
    fn begin_group_companion_send(
        &self,
        command: &SendConversation,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<SendConversationResult, ConversationRepositoryError> {
        mutations::begin_send_with_hook(self, command, now, |tx, _turn_id, message_id| {
            book(tx, prepared, message_id, now)
        })
    }

    fn finalize_group_companion_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError> {
        self.finalize_generation_with_hook(
            turn_id,
            attempt_id,
            expected_conversation_revision,
            expected_turn_revision,
            operation,
            draft,
            usage_event_id,
            now,
            |tx, _turn_id, message_id| book(tx, prepared, message_id, now),
        )
    }

    fn edit_message_with_group_companion(
        &self,
        command: &EditMessage,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError> {
        mutations::edit_message_with_hook(self, command, now, |tx, message_id| {
            book(tx, prepared, message_id, now)
        })
    }

    fn choose_candidate_with_group_companion(
        &self,
        command: &ChooseCandidate,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, ConversationRepositoryError> {
        mutations::choose_candidate_with_hook(self, command, now, |tx, message_id| {
            book(tx, prepared, message_id, now)
        })
    }
}

fn book(
    tx: &Transaction<'_>,
    prepared: &PreparedGroupMessage,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    log::write_group_message_in(tx, prepared, message_id, now).map_err(conversation_error)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::dynamic_memory_run_adapter::tests::profile;
    use lettuce_companions::{
        AudienceCorrectionOrigin, CompanionSoulConfig, EffectSource,
        GroupAudienceChange, GroupLogEventKind,
        GroupCompanionMemoryRoundWriter,
        GroupCompanionRoundOutputs,
        GroupPerspectiveMemory, GroupSocialEvent, GroupSocialEventCatalog,
    };
    use lettuce_conversations::{
        AppendMessage, ArtifactCodec, ArtifactRetention, CharacterLaunchSnapshot,
        ConversationCreator, ConversationKind, ConversationParticipantDraft,
        ConversationRepository, CreateConversationPlan, GroupChatModeSnapshot,
        GroupConversationDetails, GroupLaunchSnapshot, GroupMemberLaunchSnapshot,
        GroupParticipantPolicyDocument, GroupParticipantPolicySnapshot,
        GroupSpeakerSelectionSnapshot, InitialTimelineDraft, MessageDraft, MessagePart,
        MessageRenderSource, MessageRole, MessageVisibility, OperationToken, ParticipantRole,
        ParticipantSource, PreparedConversationLaunch, ProposedToolCall, ProtectedArtifactBytes,
        ProtectedSnapshotRef, SnapshotArtifactDraft, SnapshotSelection, SnapshotSource,
    };
    use lettuce_memory::{
        AudienceScope,
        DynamicMemoryAttemptStatus, DynamicMemoryBackgroundRoundCommit,
        DynamicMemoryRoundFinishReason, DynamicMemoryRoundKind, DynamicMemoryRunRepository,
        DynamicMemorySourceMessage, DynamicMemoryStructuredFallbackFormat, MemoryCategory,
        MemoryChangeSet, MemoryCycleRevert, MemoryFieldChange, MemoryItem, MemoryManualEdit,
        MemoryManualMutation, MemoryRepository, MemoryRepositoryError, MemorySpaceSnapshot,
        MemoryToolOutcome, MemoryToolResult, MemoryToolSkipReason, NewDynamicMemoryInferenceRound,
        NewDynamicMemoryRunAttempt, NewDynamicMemoryToolCall, Score,
    };
    use lettuce_types::{
        CharacterId, ContentHash, ConversationBranchId, ConversationParticipantId,
        DynamicMemoryAttemptId, DynamicMemoryRunId, GroupId, JobId, MemoryId, MessageRevisionId,
        Revision, SnapshotArtifactId, ToolExecutionId,
    };
    use rusqlite::TransactionBehavior;
    use serde_json::json;

    struct Fixture {
        database: Database,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        user_participant: ConversationParticipantId,
        character_participants: [ConversationParticipantId; 2],
        characters: [CharacterId; 2],
    }

    impl Fixture {
        fn new() -> Self {
            let database = Database::open_in_memory().expect("database");
            let conversation_id = ConversationId::new();
            let branch_id = ConversationBranchId::new();
            let user_participant = ConversationParticipantId::new();
            let first_character = CharacterId::new();
            let second_character = CharacterId::new();
            let first_participant = ConversationParticipantId::new();
            let second_participant = ConversationParticipantId::new();
            {
                let mut connection = database.connection().expect("connection");
                let tx = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .expect("transaction");
                for (character_id, name) in
                    [(first_character, "First"), (second_character, "Second")]
                {
                    tx.execute(
                        "INSERT INTO characters (
                           id, status, name, normalized_name, profile_json,
                           provenance_json, defaults_json, interaction_mode,
                           memory_policy, voice_autoplay, presentation_json, revision,
                           created_at, updated_at
                         ) VALUES (?1, 'active', ?2, ?3, '{}', '{}', '{}',
                                   'companion', 'manual', 0, '{}', 1, 1, 1)",
                        params![character_id.to_string(), name, name.to_ascii_lowercase()],
                    )
                    .expect("character");
                }
                tx.execute(
                    "INSERT INTO conversations (
                       id, kind, lifecycle, title, active_branch_id, kind_json,
                       revision, created_at, updated_at
                     ) VALUES (?1, 'group', 'active', 'Group', ?2,
                               '{\"format_version\":1}', 1, 1, 1)",
                    params![conversation_id.to_string(), branch_id.to_string()],
                )
                .expect("conversation");
                tx.execute(
                    "INSERT INTO conversation_branches (
                       conversation_id, id, status, revision, created_at, updated_at
                     ) VALUES (?1, ?2, 'active', 1, 1, 1)",
                    params![conversation_id.to_string(), branch_id.to_string()],
                )
                .expect("branch");
                tx.execute(
                    "INSERT INTO conversation_participants (
                       conversation_id, id, role, ordinal, source_kind, source_id,
                       enabled, muted, display_name, model_selection_json, revision,
                       created_at, updated_at
                     ) VALUES (?1, ?2, 'user', 0, 'user', NULL, 1, 0, 'User',
                               '{\"format_version\":1}', 1, 1, 1)",
                    params![conversation_id.to_string(), user_participant.to_string()],
                )
                .expect("user participant");
                for (ordinal, (participant, character, name)) in [
                    (first_participant, first_character, "First"),
                    (second_participant, second_character, "Second"),
                ]
                .into_iter()
                .enumerate()
                {
                    tx.execute(
                        "INSERT INTO conversation_participants (
                           conversation_id, id, role, ordinal, source_kind, source_id,
                           enabled, muted, display_name, model_selection_json, revision,
                           created_at, updated_at
                         ) VALUES (?1, ?2, 'character', ?3, 'character', ?4, 1, 0, ?5,
                                   '{\"format_version\":1}', 1, 1, 1)",
                        params![
                            conversation_id.to_string(),
                            participant.to_string(),
                            i64::try_from(ordinal + 1).expect("ordinal"),
                            character.to_string(),
                            name
                        ],
                    )
                    .expect("character participant");
                }
                tx.commit().expect("commit");
            }
            Self {
                database,
                conversation_id,
                branch_id,
                user_participant,
                character_participants: [first_participant, second_participant],
                characters: [first_character, second_character],
            }
        }

        fn append_message(&self, assistant: bool, ordinal: i64, now: i64) -> MessageId {
            let message_id = MessageId::new();
            let revision_id = MessageRevisionId::new();
            let (role, author) = if assistant {
                ("assistant", self.character_participants[0])
            } else {
                ("user", self.user_participant)
            };
            let mut connection = self.database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            tx.execute(
                "INSERT INTO conversation_messages (
                   conversation_id, id, branch_id, author_participant_id, role,
                   timeline_ordinal, logical_time, effective_time, visibility, pinned,
                   scene_edited, active_revision_id, revision, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 'visible', 0, 0, ?8, 1, ?7, ?7)",
                params![
                    self.conversation_id.to_string(),
                    message_id.to_string(),
                    self.branch_id.to_string(),
                    author.to_string(),
                    role,
                    ordinal,
                    now,
                    revision_id.to_string()
                ],
            )
            .expect("message");
            tx.execute(
                "UPDATE conversation_branches SET head_message_id = ?3
                 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    self.conversation_id.to_string(),
                    self.branch_id.to_string(),
                    message_id.to_string()
                ],
            )
            .expect("branch head");
            tx.execute(
                "INSERT INTO conversation_message_revisions (
                   conversation_id, id, message_id, branch_id, sequence, parts_json,
                   authored_at
                 ) VALUES (?1, ?2, ?3, ?4, 1, '{\"format_version\":1}', ?5)",
                params![
                    self.conversation_id.to_string(),
                    revision_id.to_string(),
                    message_id.to_string(),
                    self.branch_id.to_string(),
                    now
                ],
            )
            .expect("revision");
            tx.commit().expect("commit");
            message_id
        }
    }

    #[test]
    fn perspective_space_is_created_once() {
        let fixture = Fixture::new();
        let character = fixture.characters[0];
        let first = fixture
            .database
            .ensure_perspective_space(fixture.conversation_id, fixture.branch_id, character)
            .expect("first perspective space");
        let second = fixture
            .database
            .ensure_perspective_space(fixture.conversation_id, fixture.branch_id, character)
            .expect("idempotent perspective space");
        assert_eq!(first, second);
        assert_eq!(
            fixture
                .database
                .perspective_space(fixture.conversation_id, fixture.branch_id, character)
                .expect("perspective space"),
            Some(first)
        );
    }

    fn round_call(
        id: ToolExecutionId,
        name: &str,
        arguments: serde_json::Value,
    ) -> NewDynamicMemoryToolCall {
        NewDynamicMemoryToolCall {
            id,
            definition_version: 1,
            call: ProposedToolCall {
                provider_call_id: None,
                name: name.into(),
                arguments,
                raw_arguments: None,
                provider_replay: None,
            },
        }
    }

    fn social_catalog() -> GroupSocialEventCatalog {
        GroupSocialEventCatalog::from_json(
            r#"{"version":1,"kinds":[{"kind":"support","emotion":{"warmth":0.1,"trust":0.0,"calm":0.0,"vulnerability":0.0,"longing":0.0,"hurt":0.0,"tension":0.0,"irritation":0.0,"affectionIntensity":0.0,"reassuranceNeed":0.0},"relationship":{"closeness":0.1,"trust":0.0,"affection":0.0,"tension":0.0,"stability":0.0},"witness_emotion":null}]}"#,
        )
        .expect("social catalog")
    }

    fn shared_item(text: &str, source_message_id: MessageId) -> MemoryItem {
        let id = MemoryId::new();
        MemoryItem {
            id,
            short_id: lettuce_memory::MemoryShortId::derived(id),
            text: text.into(),
            origin: lettuce_memory::MemoryOrigin::Model,
            category: Some(MemoryCategory::PlotEvent),
            source_message_id: Some(source_message_id),
            source_role: Some(MessageRole::User),
            observed_at: Some(TimestampMillis::new(10)),
            observed_time_precision: Some("turn".into()),
            superseded_by: None,
            superseded_at: None,
            supersedes: Vec::new(),
            token_count: Some(4),
            is_cold: false,
            is_pinned: false,
            importance: Score::FULL,
            persistence_importance: Score::FULL,
            prompt_importance: Score::FULL,
            volatility: Score::LEGACY_VOLATILITY,
            access_count: 0,
            created_at: TimestampMillis::new(10),
            last_accessed_at: TimestampMillis::new(10),
        }
    }

    #[test]
    fn companion_memory_round_commits_perspective_items() {
        let fixture = Fixture::new();
        let [first, second] = fixture.characters;
        let message_id = fixture.append_message(false, 1, 10);
        let shared = MemorySpaceId::new();
        MemoryRepository::create(
            &fixture.database,
            MemorySpaceSnapshot {
                id: shared,
                revision: Revision::INITIAL,
                items: Vec::new(),
            },
        )
        .expect("shared space");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_memory_spaces
                 (conversation_id, branch_id, space_id, pooled)
                 VALUES (?1, ?2, ?3, 0)",
                params![
                    fixture.conversation_id.to_string(),
                    fixture.branch_id.to_string(),
                    shared.to_string()
                ],
            )
            .expect("shared binding");

        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        let revision_id = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT active_revision_id FROM conversation_messages
                 WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), message_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .expect("message revision")
            .parse::<MessageRevisionId>()
            .expect("revision id");
        let admission = NewDynamicMemoryRunAttempt {
            run_id,
            attempt_id,
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            space_id: shared,
            starting_memory: fixture
                .database
                .get(shared)
                .expect("memory")
                .expect("space"),
            cycle_start_change: None,
            source_messages: vec![DynamicMemorySourceMessage {
                message_id,
                role: MessageRole::User,
                render_source: MessageRenderSource::Revision(revision_id),
                effective_time: TimestampMillis::new(10),
            }],
            profile: profile(),
            time_awareness_enabled: false,
            supersession_enabled: false,
            group_companion_members: vec![("m1".into(), first), ("m2".into(), second)],
            structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Xml,
            summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                message_interval: 1,
                start: 0,
                end: 1,
            },
            tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                lettuce_memory::DynamicMemoryToolOptions {
                    group: true,
                    supersession_enabled: false,
                    require_source_message_id: false,
                    group_companion: Some(vec!["m1".into(), "m2".into()]),
                },
                &|key| key.to_owned(),
            ),
            job_id: JobId::new(),
            job_attempt: None,
            now: TimestampMillis::new(10),
        };
        fixture
            .database
            .admit_dynamic_memory_run_attempt(admission)
            .expect("admit run");
        fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                Revision::new(1),
                DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(10),
            )
            .expect("start attempt");

        let shared_call = ToolExecutionId::new();
        let perspective_call = ToolExecutionId::new();
        let round = NewDynamicMemoryInferenceRound {
            ordinal: 0,
            kind: DynamicMemoryRoundKind::Manager,
            request_context: lettuce_conversations::ProviderNeutralContext {
                messages: Vec::new(),
                attributions: Default::default(),
                budget: Default::default(),
            },
            parts: Vec::new(),
            provider_replay: None,
            usage: None,
            finish_reason: DynamicMemoryRoundFinishReason::Stop,
            provider_request_id: None,
            calls: vec![
                round_call(
                    shared_call,
                    "create_memory",
                    json!({"text":"The group agreed on tea","category":"plot_event","source_message_id":message_id.to_string()}),
                ),
                round_call(
                    perspective_call,
                    "create_perspective_memory",
                    json!({"member":"m1","text":"Ada thinks Bea was covering for Cole.","category":"relationship","source_message_id":message_id.to_string()}),
                ),
            ],
            admitted_at: TimestampMillis::new(10),
        };
        fixture
            .database
            .admit_dynamic_memory_inference_round(run_id, attempt_id, 0, 0, round)
            .expect("round");

        let commit = DynamicMemoryBackgroundRoundCommit {
            run_id,
            attempt_id,
            round_ordinal: 0,
            space_id: shared,
            expected_memory_revision: Revision::INITIAL,
            change: Some(MemoryChangeSet {
                space_id: shared,
                expected_revision: Revision::INITIAL,
                items: vec![shared_item("The group agreed on tea", message_id)],
            }),
            results: vec![
                MemoryToolResult {
                    execution_id: shared_call,
                    outcome: MemoryToolOutcome::Done { summary: None },
                },
                MemoryToolResult {
                    execution_id: perspective_call,
                    outcome: MemoryToolOutcome::Done { summary: None },
                },
            ],
        };
        let outputs = GroupCompanionRoundOutputs {
            members: vec![
                first,
                second,
            ],
            perspective_memories: vec![GroupPerspectiveMemory {
                execution_id: perspective_call,
                character_id: first,
                text: "Ada thinks Bea was covering for Cole.".into(),
                category: MemoryCategory::Relationship,
                important: false,
                source_message_id: message_id,
                observed_at: TimestampMillis::new(10),
            }],
            social_events: Vec::new(),
            audience_corrections: Vec::new(),
        };
        let settlement = fixture
            .database
            .commit_group_companion_memory_round(
                commit,
                outputs,
                &social_catalog(),
                TimestampMillis::new(11),
            )
            .expect("commit round");

        assert_eq!(
            fixture
                .database
                .get(shared)
                .expect("shared")
                .expect("space")
                .items
                .len(),
            1
        );
        let perspective = fixture
            .database
            .ensure_perspective_space(fixture.conversation_id, fixture.branch_id, first)
            .expect("perspective space");
        let perspective_items = fixture
            .database
            .get(perspective)
            .expect("perspective")
            .expect("space")
            .items;
        assert_eq!(perspective_items.len(), 1);
        assert_eq!(perspective_items[0].source_message_id, Some(message_id));
        assert_eq!(
            perspective_items[0].category,
            Some(MemoryCategory::Relationship)
        );
        assert!(matches!(
            settlement.results[1].outcome,
            MemoryToolOutcome::PerspectiveCreated { character_id, pool_id: None, .. }
                if character_id == first
        ));
    }

    #[test]
    fn companion_audience_correction_drops_later_perspective_and_social_events() {
        let fixture = hydrated_group_fixture();
        let [first, second] = fixture.characters;
        let aggregate = lettuce_conversations::ConversationReader::get(
            &fixture.database,
            fixture.conversation_id,
        )
        .expect("conversation");
        let user = aggregate
            .conversation
            .participants
            .iter()
            .find(|participant| participant.role == ParticipantRole::User)
            .expect("user participant");
        let appended = ConversationRepository::append_message(
            &fixture.database,
            &AppendMessage {
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                expected_revision: aggregate.conversation.revision,
                operation: OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new("audience-second").expect("key"),
                    request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
                },
                message: MessageDraft {
                    role: MessageRole::User,
                    author_participant_id: Some(user.id),
                    parts: vec![MessagePart::Text {
                        text: "Later".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(3),
        )
        .expect("second message")
        .value;
        let later_message_id = appended.id;
        log_message(&fixture, fixture.message_id);
        log_message(&fixture, later_message_id);
        let shared = MemorySpaceId::new();
        MemoryRepository::create(
            &fixture.database,
            MemorySpaceSnapshot {
                id: shared,
                revision: Revision::INITIAL,
                items: Vec::new(),
            },
        )
        .expect("shared space");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_memory_spaces
                 (conversation_id, branch_id, space_id, pooled)
                 VALUES (?1, ?2, ?3, 0)",
                params![
                    fixture.conversation_id.to_string(),
                    fixture.branch_id.to_string(),
                    shared.to_string()
                ],
            )
            .expect("shared binding");

        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        fixture
            .database
            .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
                run_id,
                attempt_id,
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                space_id: shared,
                starting_memory: fixture
                    .database
                    .get(shared)
                    .expect("memory")
                    .expect("space"),
                cycle_start_change: None,
                source_messages: vec![
                    DynamicMemorySourceMessage {
                        message_id: fixture.message_id,
                        role: MessageRole::User,
                        render_source: fixture.render_source,
                        effective_time: TimestampMillis::new(2),
                    },
                    DynamicMemorySourceMessage {
                        message_id: later_message_id,
                        role: MessageRole::User,
                        render_source: appended.active_render_source,
                        effective_time: TimestampMillis::new(3),
                    },
                ],
                profile: profile(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: vec![("m1".into(), first), ("m2".into(), second)],
                structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 2,
                    start: 0,
                    end: 2,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: true,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: Some(vec!["m1".into(), "m2".into()]),
                    },
                    &|key| key.to_owned(),
                ),
                job_id: JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(10),
            })
            .expect("admit run");
        let processing = fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                Revision::new(1),
                DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(10),
            )
            .expect("start attempt");

        let correction_call = ToolExecutionId::new();
        let perspective_call = ToolExecutionId::new();
        let social_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            0,
            0,
            vec![
                round_call(
                    correction_call,
                    "correct_audience",
                    json!({
                        "member": "m2",
                        "heard": false,
                        "scope": "onward",
                        "source_message_id": fixture.message_id.to_string()
                    }),
                ),
                round_call(
                    perspective_call,
                    "create_perspective_memory",
                    json!({
                        "member": "m2",
                        "text": "Bea missed this.",
                        "category": "relationship",
                        "source_message_id": later_message_id.to_string()
                    }),
                ),
                round_call(
                    social_call,
                    "record_social_event",
                    json!({
                        "kind": "support",
                        "from": "m1",
                        "to": "m2",
                        "source_message_id": later_message_id.to_string()
                    }),
                ),
            ],
            TimestampMillis::new(10),
        );
        let event = GroupSocialEvent {
            kind: "support".into(),
            from: Some(first),
            to: second,
            source_message_id: later_message_id,
        };
        let settlement = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 0,
                    space_id: shared,
                    expected_memory_revision: Revision::INITIAL,
                    change: None,
                    results: vec![
                        MemoryToolResult {
                            execution_id: correction_call,
                            outcome: MemoryToolOutcome::Done { summary: None },
                        },
                        MemoryToolResult {
                            execution_id: perspective_call,
                            outcome: MemoryToolOutcome::Done { summary: None },
                        },
                        MemoryToolResult {
                            execution_id: social_call,
                            outcome: MemoryToolOutcome::Done { summary: None },
                        },
                    ],
                },
                GroupCompanionRoundOutputs {
                    members: vec![
                        first,
                        second,
                    ],
                    perspective_memories: vec![GroupPerspectiveMemory {
                        execution_id: perspective_call,
                        character_id: second,
                        text: "Bea missed this.".into(),
                        category: MemoryCategory::Relationship,
                        important: false,
                        source_message_id: later_message_id,
                        observed_at: TimestampMillis::new(3),
                    }],
                    social_events: vec![(social_call, event)],
                    audience_corrections: vec![(
                        correction_call,
                        lettuce_companions::GroupAudienceCorrection {
                            character_id: second,
                            message_id: fixture.message_id,
                            heard: false,
                            scope: lettuce_memory::AudienceScope::Onward,
                        },
                    )],
                },
                &social_catalog(),
                TimestampMillis::new(11),
            )
            .expect("commit audience round");
        assert!(matches!(
            settlement.results[0].outcome,
            MemoryToolOutcome::AudienceCorrected {
                character_id,
                message_id,
                heard: false,
                scope: lettuce_memory::AudienceScope::Onward,
            } if character_id == second && message_id == fixture.message_id
        ));
        assert_eq!(
            settlement.results[1].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::MalformedArguments
            }
        );
        assert_eq!(
            settlement.results[2].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::MalformedArguments
            }
        );
        assert_eq!(
            corrections(&later_rows(&fixture, fixture.message_id, second)),
            [(GroupAudienceChange::LeftAudience, false)]
        );
        assert!(later_rows(&fixture, later_message_id, second).is_empty());
        let perspective = fixture
            .database
            .perspective_space(fixture.conversation_id, fixture.branch_id, second)
            .expect("perspective space");
        assert!(perspective.is_none());

        let replay_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            1,
            3,
            vec![round_call(
                replay_call,
                "correct_audience",
                json!({
                    "member": "m2",
                    "heard": false,
                    "scope": "onward",
                    "source_message_id": fixture.message_id.to_string()
                }),
            )],
            TimestampMillis::new(11),
        );
        let replay = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 1,
                    space_id: shared,
                    expected_memory_revision: settlement.resulting_memory_revision,
                    change: None,
                    results: vec![MemoryToolResult {
                        execution_id: replay_call,
                        outcome: MemoryToolOutcome::Done { summary: None },
                    }],
                },
                GroupCompanionRoundOutputs {
                    members: vec![
                        first,
                        second,
                    ],
                    perspective_memories: Vec::new(),
                    social_events: Vec::new(),
                    audience_corrections: vec![(
                        replay_call,
                        lettuce_companions::GroupAudienceCorrection {
                            character_id: second,
                            message_id: fixture.message_id,
                            heard: false,
                            scope: lettuce_memory::AudienceScope::Onward,
                        },
                    )],
                },
                &social_catalog(),
                TimestampMillis::new(12),
            )
            .expect("replay audience correction");
        assert_eq!(
            replay.results[0].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::AlreadyApplied
            }
        );
        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            let user_outcome = log::apply_audience_correction_in(
                &transaction,
                fixture.conversation_id,
                fixture.branch_id,
                &lettuce_companions::GroupAudienceCorrection {
                    message_id: fixture.message_id,
                    character_id: second,
                    heard: false,
                    scope: AudienceScope::Message,
                },
                AudienceCorrectionOrigin::User,
                None,
                TimestampMillis::new(13),
            )
            .expect("apply user correction");
            assert_eq!(user_outcome, AudienceCorrectionOutcome::Applied);
            transaction.commit().expect("commit");
        }
        let blocked_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            2,
            4,
            vec![round_call(
                blocked_call,
                "correct_audience",
                json!({
                    "member": "m2",
                    "heard": false,
                    "scope": "onward",
                    "source_message_id": fixture.message_id.to_string()
                }),
            )],
            TimestampMillis::new(13),
        );
        let blocked = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 2,
                    space_id: shared,
                    expected_memory_revision: replay.resulting_memory_revision,
                    change: None,
                    results: vec![MemoryToolResult {
                        execution_id: blocked_call,
                        outcome: MemoryToolOutcome::Done { summary: None },
                    }],
                },
                GroupCompanionRoundOutputs {
                    members: vec![
                        first,
                        second,
                    ],
                    perspective_memories: Vec::new(),
                    social_events: Vec::new(),
                    audience_corrections: vec![(
                        blocked_call,
                        lettuce_companions::GroupAudienceCorrection {
                            character_id: second,
                            message_id: fixture.message_id,
                            heard: false,
                            scope: lettuce_memory::AudienceScope::Onward,
                        },
                    )],
                },
                &social_catalog(),
                TimestampMillis::new(14),
            )
            .expect("commit blocked audience correction");
        assert_eq!(
            blocked.results[0].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::UserEdited
            }
        );
        assert_eq!(
            corrections(&later_rows(&fixture, fixture.message_id, second)),
            [
                (GroupAudienceChange::LeftAudience, false),
                (GroupAudienceChange::Unheard, true),
            ]
        );
        let away = fixture
            .database
            .branch_audience(fixture.conversation_id, fixture.branch_id)
            .expect("audience")
            .away;
        assert!(away.is_empty());
        fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                processing.revision,
                DynamicMemoryAttemptStatus::Succeeded,
                None,
                TimestampMillis::new(15),
            )
            .expect("finish attempt");
        revert_companion_round(
            &fixture,
            &CompanionMemoryRound {
                run_id,
                shared,
                message_id: fixture.message_id,
                perspective: MemorySpaceId::new(),
            },
            20,
        )
        .expect("revert audience round");
        assert_eq!(
            corrections(&later_rows(&fixture, fixture.message_id, second)),
            [(GroupAudienceChange::Unheard, true)]
        );
    }

    #[derive(Debug)]
    enum RevertFailure {
        Revert,
        Operation,
    }

    impl From<crate::ApiOperationError> for RevertFailure {
        fn from(_: crate::ApiOperationError) -> Self {
            Self::Operation
        }
    }

    impl From<lettuce_memory::MemoryCycleRevertError> for RevertFailure {
        fn from(_: lettuce_memory::MemoryCycleRevertError) -> Self {
            Self::Revert
        }
    }

    impl From<MemoryRepositoryError> for RevertFailure {
        fn from(_: MemoryRepositoryError) -> Self {
            Self::Operation
        }
    }

    struct CompanionMemoryRound {
        run_id: DynamicMemoryRunId,
        shared: MemorySpaceId,
        message_id: MessageId,
        perspective: MemorySpaceId,
    }

    fn companion_memory_round_with_social_event(fixture: &HydratedFixture) -> CompanionMemoryRound {
        let [first, second] = fixture.characters;
        let message_id = fixture.message_id;
        log_message(fixture, message_id);
        let shared = MemorySpaceId::new();
        MemoryRepository::create(
            &fixture.database,
            MemorySpaceSnapshot {
                id: shared,
                revision: Revision::INITIAL,
                items: Vec::new(),
            },
        )
        .expect("shared space");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_memory_spaces
                 (conversation_id, branch_id, space_id, pooled)
                 VALUES (?1, ?2, ?3, 0)",
                params![
                    fixture.conversation_id.to_string(),
                    fixture.branch_id.to_string(),
                    shared.to_string()
                ],
            )
            .expect("shared binding");

        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        fixture
            .database
            .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
                run_id,
                attempt_id,
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                space_id: shared,
                starting_memory: fixture
                    .database
                    .get(shared)
                    .expect("memory")
                    .expect("space"),
                cycle_start_change: None,
                source_messages: vec![DynamicMemorySourceMessage {
                    message_id,
                    role: MessageRole::User,
                    render_source: fixture.render_source,
                    effective_time: TimestampMillis::new(10),
                }],
                profile: profile(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: vec![("m1".into(), first), ("m2".into(), second)],
                structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 1,
                    start: 0,
                    end: 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: true,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: Some(vec!["m1".into(), "m2".into()]),
                    },
                    &|key| key.to_owned(),
                ),
                job_id: JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(10),
            })
            .expect("admit run");
        let processing = fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                Revision::new(1),
                DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(10),
            )
            .expect("start attempt");

        let shared_call = ToolExecutionId::new();
        let perspective_call = ToolExecutionId::new();
        let social_call = ToolExecutionId::new();
        fixture
            .database
            .admit_dynamic_memory_inference_round(
                run_id,
                attempt_id,
                0,
                0,
                NewDynamicMemoryInferenceRound {
                    ordinal: 0,
                    kind: DynamicMemoryRoundKind::Manager,
                    request_context: lettuce_conversations::ProviderNeutralContext {
                        messages: Vec::new(),
                        attributions: Default::default(),
                        budget: Default::default(),
                    },
                    parts: Vec::new(),
                    provider_replay: None,
                    usage: None,
                    finish_reason: DynamicMemoryRoundFinishReason::Stop,
                    provider_request_id: None,
                    calls: vec![
                        round_call(
                            shared_call,
                            "create_memory",
                            json!({"text":"The group agreed on tea","category":"plot_event","source_message_id":message_id.to_string()}),
                        ),
                        round_call(
                            perspective_call,
                            "create_perspective_memory",
                            json!({"member":"m1","text":"Ada thinks Bea was covering for Cole.","category":"relationship","source_message_id":message_id.to_string()}),
                        ),
                        round_call(
                            social_call,
                            "record_social_event",
                            json!({"kind":"support","from":"m1","to":"m2","source_message_id":message_id.to_string()}),
                        ),
                    ],
                    admitted_at: TimestampMillis::new(10),
                },
            )
            .expect("round");
        let item = shared_item("The group agreed on tea", message_id);
        let event = GroupSocialEvent {
            kind: "support".into(),
            from: Some(first),
            to: second,
            source_message_id: message_id,
        };
        let commit = DynamicMemoryBackgroundRoundCommit {
            run_id,
            attempt_id,
            round_ordinal: 0,
            space_id: shared,
            expected_memory_revision: Revision::INITIAL,
            change: Some(MemoryChangeSet {
                space_id: shared,
                expected_revision: Revision::INITIAL,
                items: vec![item.clone()],
            }),
            results: vec![
                MemoryToolResult {
                    execution_id: shared_call,
                    outcome: MemoryToolOutcome::Created {
                        id: item.id,
                        short_id: item.short_id,
                        memories: Vec::new(),
                    },
                },
                MemoryToolResult {
                    execution_id: perspective_call,
                    outcome: MemoryToolOutcome::Done { summary: None },
                },
                MemoryToolResult {
                    execution_id: social_call,
                    outcome: MemoryToolOutcome::Done { summary: None },
                },
            ],
        };
        let outputs = GroupCompanionRoundOutputs {
            members: vec![
                first,
                second,
            ],
            perspective_memories: vec![GroupPerspectiveMemory {
                execution_id: perspective_call,
                character_id: first,
                text: "Ada thinks Bea was covering for Cole.".into(),
                category: MemoryCategory::Relationship,
                important: false,
                source_message_id: message_id,
                observed_at: TimestampMillis::new(10),
            }],
            social_events: vec![(social_call, event)],
            audience_corrections: Vec::new(),
        };
        fixture
            .database
            .commit_group_companion_memory_round(
                commit,
                outputs,
                &social_catalog(),
                TimestampMillis::new(11),
            )
            .expect("commit round");
        fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                processing.revision,
                DynamicMemoryAttemptStatus::Succeeded,
                None,
                TimestampMillis::new(12),
            )
            .expect("finish attempt");
        let perspective = fixture
            .database
            .perspective_space(fixture.conversation_id, fixture.branch_id, first)
            .expect("perspective space")
            .expect("perspective binding");
        state_pool_copy(fixture, run_id, perspective_call);
        CompanionMemoryRound {
            run_id,
            shared,
            message_id,
            perspective,
        }
    }

    // Names a copy in the result, as a run stored it while write-back still copied into a pool; the copy is gone.
    fn state_pool_copy(
        fixture: &HydratedFixture,
        run_id: DynamicMemoryRunId,
        call_id: ToolExecutionId,
    ) {
        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        let json: String = transaction
            .query_row(
                "SELECT outcome_json FROM dynamic_memory_background_tool_results
                 WHERE run_id = ?1 AND call_id = ?2",
                params![run_id.to_string(), call_id.to_string()],
                |row| row.get(0),
            )
            .expect("stored outcome");
        let mut outcome: MemoryToolOutcome =
            crate::decode_versioned(&json, 1).expect("outcome");
        match &mut outcome {
            MemoryToolOutcome::PerspectiveCreated { pool_id, .. } => *pool_id = Some(lettuce_types::MemoryId::new()),
            other => panic!("unexpected outcome {other:?}"),
        }
        transaction
            .execute_batch("DROP TRIGGER dynamic_memory_background_result_immutable")
            .expect("lift immutability");
        transaction
            .execute(
                "UPDATE dynamic_memory_background_tool_results SET outcome_json = ?3
                 WHERE run_id = ?1 AND call_id = ?2",
                params![
                    run_id.to_string(),
                    call_id.to_string(),
                    crate::encode_versioned(&outcome, 1).expect("outcome json")
                ],
            )
            .expect("legacy outcome");
        transaction.commit().expect("commit");
    }

    fn revert_companion_round(
        fixture: &HydratedFixture,
        round: &CompanionMemoryRound,
        at: i64,
    ) -> Result<lettuce_memory::MemoryCycleRevertRecord, RevertFailure> {
        let revision = fixture
            .database
            .get(round.shared)
            .expect("memory")
            .expect("space")
            .revision;
        fixture.database.commit_api_operation(
            "memory_cycle_revert",
            "companion-revert",
            "digest",
            TimestampMillis::new(at),
            |scope| {
                scope
                    .revert_memory_cycle(&MemoryCycleRevert {
                        conversation_id: fixture.conversation_id,
                        run_id: round.run_id,
                        expected_revision: revision,
                        at: TimestampMillis::new(at),
                    })
                    .map_err(RevertFailure::from)
            },
        )
    }

    #[test]
    fn reverting_a_companion_round_removes_its_perspective_items() {
        let fixture = hydrated_group_fixture();
        let round = companion_memory_round_with_social_event(&fixture);
        let target = fixture.characters[1];
        assert_eq!(later_rows(&fixture, round.message_id, target).len(), 1);
        let settled: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM message_signals
                  WHERE kind = 'companion_effect_settled' AND message_id = ?1",
                [round.message_id.to_string()],
                |row| row.get(0),
            )
            .expect("signals");
        assert_eq!(settled, 1, "a settled run signals each logged message once");
        revert_companion_round(&fixture, &round, 20).expect("revert");
        assert!(
            fixture
                .database
                .get(round.shared)
                .expect("shared")
                .expect("space")
                .items
                .is_empty()
        );
        assert!(
            fixture
                .database
                .get(round.perspective)
                .expect("perspective")
                .expect("space")
                .items
                .is_empty()
        );
        assert!(later_rows(&fixture, round.message_id, target).is_empty());
    }

    #[test]
    fn reverting_a_companion_round_keeps_a_manually_edited_perspective_item() {
        let fixture = hydrated_group_fixture();
        let round = companion_memory_round_with_social_event(&fixture);
        let perspective = fixture
            .database
            .get(round.perspective)
            .expect("perspective")
            .expect("space");
        assert_eq!(perspective.items.len(), 1);
        let conversation_revision = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT revision FROM conversations WHERE id = ?1",
                [fixture.conversation_id.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .expect("conversation revision");
        let edit = MemoryManualEdit {
            id: lettuce_types::OperationId::new(),
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            conversation_revision: Revision::new(
                u64::try_from(conversation_revision).expect("revision"),
            ),
            expected_revision: perspective.revision,
            space_id: round.perspective,
            context_revisions: Vec::new(),
            mutation: MemoryManualMutation::Update {
                memory_id: perspective.items[0].id,
                text: Some("Ada thinks Bea covered for Cole.".into()),
                category: MemoryFieldChange::Keep,
                observed_at: MemoryFieldChange::Keep,
                token_count: None,
            },
            at: TimestampMillis::new(12),
        };
        fixture
            .database
            .commit_api_operation::<lettuce_memory::MemoryManualHistory, RevertFailure>(
                "memory_update",
                "edit-perspective",
                "digest",
                edit.at,
                |scope| {
                    scope
                        .apply_memory_manual_edit(&edit, None)
                        .map_err(RevertFailure::from)
                },
            )
            .expect("edit perspective");
        revert_companion_round(&fixture, &round, 20).expect("revert");
        let perspective = fixture
            .database
            .get(round.perspective)
            .expect("perspective")
            .expect("space");
        assert_eq!(perspective.items.len(), 1);
        assert_eq!(
            perspective.items[0].text,
            "Ada thinks Bea covered for Cole."
        );
        assert!(
            fixture
                .database
                .get(round.shared)
                .expect("shared")
                .expect("space")
                .items
                .is_empty()
        );
    }

    fn artifact(
        source: SnapshotSource,
        payload: &[u8],
    ) -> (ProtectedSnapshotRef, SnapshotArtifactDraft) {
        let artifact_id = SnapshotArtifactId::new();
        let bytes = ProtectedArtifactBytes::new(payload.to_vec()).expect("bytes");
        let reference = ProtectedSnapshotRef {
            source,
            source_revision: Revision::INITIAL,
            artifact_id,
            digest: bytes.digest(),
            schema_version: 1,
            byte_size: u64::try_from(bytes.len()).expect("size"),
        };
        let draft = SnapshotArtifactDraft {
            source,
            source_revision: Revision::INITIAL,
            artifact_id,
            digest: reference.digest.clone(),
            schema_version: 1,
            byte_size: reference.byte_size,
            codec: ArtifactCodec::Json,
            retention: ArtifactRetention::Conversation,
            bytes,
        };
        (reference, draft)
    }

    pub(crate) fn create_companion_character(database: &Database, id: CharacterId, name: &str) {
        let character = lettuce_characters::Character::new(
            id,
            lettuce_characters::CharacterProfile {
                name: name.into(),
                nickname: None,
                description: None,
                definition: Some("A companion".into()),
                design_description: None,
                scenario: None,
            },
            lettuce_characters::CharacterProvenance::default(),
            lettuce_characters::CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul: Some(CompanionSoulConfig::default()),
                ..Default::default()
            },
            lettuce_characters::CharacterPresentationV1::default(),
            None,
            lettuce_characters::CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        lettuce_characters::CharacterRepository::create(
            database,
            lettuce_characters::CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create character");
    }

    struct HydratedFixture {
        database: Database,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        characters: [CharacterId; 2],
        message_id: MessageId,
        render_source: MessageRenderSource,
    }

    fn hydrated_group_fixture() -> HydratedFixture {
        let database = Database::open_in_memory().expect("database");
        let group_id = GroupId::new();
        let first = CharacterId::new();
        let second = CharacterId::new();
        create_companion_character(&database, first, "First");
        create_companion_character(&database, second, "Second");
        let (group_ref, group_draft) = artifact(SnapshotSource::Group(group_id), b"group");
        let (first_ref, first_draft) = artifact(SnapshotSource::Character(first), b"first");
        let (second_ref, second_draft) = artifact(SnapshotSource::Character(second), b"second");
        let user_participant = ConversationParticipantId::new();
        let first_participant = ConversationParticipantId::new();
        let second_participant = ConversationParticipantId::new();
        let member = |snapshot_ref: ProtectedSnapshotRef,
                      source_id: CharacterId,
                      name: &str,
                      ordinal: u32| GroupMemberLaunchSnapshot {
            character: CharacterLaunchSnapshot {
                snapshot_ref,
                source_id,
                source_revision: Revision::INITIAL,
                name: name.into(),
                nickname: None,
            },
            ordinal,
            enabled: true,
            muted: false,
            model_override: SnapshotSelection::Disabled,
            lorebooks: SnapshotSelection::Explicit(Vec::new()),
            prompt: SnapshotSelection::Disabled,
        };
        let policy = |participant_id: ConversationParticipantId| GroupParticipantPolicySnapshot {
            participant_id,
            enabled: true,
            muted: false,
            model_override: SnapshotSelection::Disabled,
        };
        let conversation_id = ConversationId::new();
        let plan = CreateConversationPlan {
            current_settings: None,
            conversation_id,
            title: "Group".into(),
            kind: ConversationKind::Group(GroupConversationDetails {
                format_version: 1,
                group: GroupLaunchSnapshot {
                    snapshot_ref: group_ref,
                    source_id: group_id,
                    source_revision: Revision::INITIAL,
                    name: "Cast".into(),
                    members: vec![
                        member(first_ref, first, "First", 0),
                        member(second_ref, second, "Second", 1),
                    ],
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
                    members: vec![policy(first_participant), policy(second_participant)],
                    revision: Revision::INITIAL,
                    created_at: TimestampMillis::new(1),
                    updated_at: TimestampMillis::new(1),
                },
            }),
            participants: vec![
                ConversationParticipantDraft {
                    id: user_participant,
                    role: ParticipantRole::User,
                    ordinal: 0,
                    source: ParticipantSource::User,
                    enabled: true,
                    muted: false,
                    display_name: "User".into(),
                    authored_description: None,
                    model_selection: SnapshotSelection::Disabled,
                },
                ConversationParticipantDraft {
                    id: first_participant,
                    role: ParticipantRole::Character,
                    ordinal: 1,
                    source: ParticipantSource::Character(first),
                    enabled: true,
                    muted: false,
                    display_name: "First".into(),
                    authored_description: None,
                    model_selection: SnapshotSelection::Disabled,
                },
                ConversationParticipantDraft {
                    id: second_participant,
                    role: ParticipantRole::Character,
                    ordinal: 2,
                    source: ParticipantSource::Character(second),
                    enabled: true,
                    muted: false,
                    display_name: "Second".into(),
                    authored_description: None,
                    model_selection: SnapshotSelection::Disabled,
                },
            ],
            initial_timeline: InitialTimelineDraft {
                format_version: 1,
                entries: Vec::new(),
            },
            operation: OperationToken {
                key: lettuce_jobs::IdempotencyKey::new("create-group").expect("key"),
                request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
            },
        };
        let launch =
            PreparedConversationLaunch::new(plan, vec![group_draft, first_draft, second_draft])
                .expect("prepared launch");
        let created = ConversationCreator::create(&database, launch, TimestampMillis::new(1))
            .expect("create group")
            .value;
        let branch_id = created.conversation.active_branch_id;
        let appended = ConversationRepository::append_message(
            &database,
            &AppendMessage {
                conversation_id,
                branch_id,
                expected_revision: created.conversation.revision,
                operation: OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new("append-first").expect("key"),
                    request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
                },
                message: MessageDraft {
                    role: MessageRole::User,
                    author_participant_id: Some(user_participant),
                    parts: vec![MessagePart::Text {
                        text: "Hello".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(2),
        )
        .expect("message");
        HydratedFixture {
            database,
            conversation_id,
            branch_id,
            characters: [first, second],
            message_id: appended.value.id,
            render_source: appended.value.active_render_source,
        }
    }

    /// Logs a message both members hear; only the second is addressed.
    fn log_message(fixture: &HydratedFixture, message_id: MessageId) {
        let mut connection = fixture.database.connection().expect("connection");
        let tx = connection.transaction().expect("transaction");
        let prepared = PreparedGroupMessage {
            conversation_id: fixture.conversation_id,
            persona_id: None,
            members: fixture.characters.to_vec(),
            named: vec![fixture.characters[1]],
            names_persona: false,
            signals: lettuce_companions::unavailable_signal_bundle(),
            at: TimestampMillis::new(2),
        };
        log::write_group_message_in(&tx, &prepared, message_id, TimestampMillis::new(2))
            .expect("log message");
        tx.commit().expect("commit");
    }

    /// What was added to a member's message after it was logged.
    fn later_rows(
        fixture: &HydratedFixture,
        message_id: MessageId,
        character_id: CharacterId,
    ) -> Vec<GroupLogRow> {
        fixture
            .database
            .group_log_rows(fixture.conversation_id, &[message_id])
            .expect("rows")
            .into_iter()
            .filter(|row| row.character_id == character_id && row.source != EffectSource::Turn)
            .collect()
    }

    fn corrections(rows: &[GroupLogRow]) -> Vec<(GroupAudienceChange, bool)> {
        rows.iter()
            .filter_map(|row| match row.event.kind {
                GroupLogEventKind::Audience { change, by_user } => Some((change, by_user)),
                _ => None,
            })
            .collect()
    }

    fn admit_social_round(
        database: &Database,
        run_id: DynamicMemoryRunId,
        attempt_id: DynamicMemoryAttemptId,
        ordinal: u8,
        next_call_ordinal: u16,
        calls: Vec<NewDynamicMemoryToolCall>,
        admitted_at: TimestampMillis,
    ) {
        database
            .admit_dynamic_memory_inference_round(
                run_id,
                attempt_id,
                ordinal,
                next_call_ordinal,
                NewDynamicMemoryInferenceRound {
                    ordinal,
                    kind: DynamicMemoryRoundKind::Manager,
                    request_context: lettuce_conversations::ProviderNeutralContext {
                        messages: Vec::new(),
                        attributions: Default::default(),
                        budget: Default::default(),
                    },
                    parts: Vec::new(),
                    provider_replay: None,
                    usage: None,
                    finish_reason: DynamicMemoryRoundFinishReason::Stop,
                    provider_request_id: None,
                    calls,
                    admitted_at,
                },
            )
            .expect("round");
    }

    #[test]
    fn companion_social_round_changes_only_the_target_and_replays_as_recorded() {
        let fixture = hydrated_group_fixture();
        let [first, second] = fixture.characters;
        log_message(&fixture, fixture.message_id);
        let shared = MemorySpaceId::new();
        MemoryRepository::create(
            &fixture.database,
            MemorySpaceSnapshot {
                id: shared,
                revision: Revision::INITIAL,
                items: Vec::new(),
            },
        )
        .expect("shared space");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_memory_spaces
                 (conversation_id, branch_id, space_id, pooled)
                 VALUES (?1, ?2, ?3, 0)",
                params![
                    fixture.conversation_id.to_string(),
                    fixture.branch_id.to_string(),
                    shared.to_string()
                ],
            )
            .expect("shared binding");

        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        fixture
            .database
            .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
                run_id,
                attempt_id,
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                space_id: shared,
                starting_memory: fixture
                    .database
                    .get(shared)
                    .expect("memory")
                    .expect("space"),
                cycle_start_change: None,
                source_messages: vec![DynamicMemorySourceMessage {
                    message_id: fixture.message_id,
                    role: MessageRole::User,
                    render_source: fixture.render_source,
                    effective_time: TimestampMillis::new(2),
                }],
                profile: profile(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: vec![("m1".into(), first), ("m2".into(), second)],
                structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 1,
                    start: 0,
                    end: 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: true,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: Some(vec!["m1".into(), "m2".into()]),
                    },
                    &|key| key.to_owned(),
                ),
                job_id: JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(10),
            })
            .expect("admit run");
        fixture
            .database
            .transition_dynamic_memory_attempt(
                attempt_id,
                Revision::new(1),
                DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(10),
            )
            .expect("start attempt");

        let event = GroupSocialEvent {
            kind: "support".into(),
            from: Some(first),
            to: second,
            source_message_id: fixture.message_id,
        };
        let first_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            0,
            0,
            vec![round_call(
                first_call,
                "record_social_event",
                json!({"kind":"support","from":"m1","to":"m2","source_message_id":fixture.message_id.to_string()}),
            )],
            TimestampMillis::new(10),
        );
        let members = vec![
            first,
            second,
        ];
        let settlement = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 0,
                    space_id: shared,
                    expected_memory_revision: Revision::INITIAL,
                    change: None,
                    results: vec![MemoryToolResult {
                        execution_id: first_call,
                        outcome: MemoryToolOutcome::Done { summary: None },
                    }],
                },
                GroupCompanionRoundOutputs {
                    members: members.clone(),
                    perspective_memories: Vec::new(),
                    social_events: vec![(first_call, event.clone())],
                    audience_corrections: Vec::new(),
                },
                &social_catalog(),
                TimestampMillis::new(11),
            )
            .expect("record social event");
        assert!(matches!(
            settlement.results[0].outcome,
            MemoryToolOutcome::SocialEventRecorded
        ));
        let rows = later_rows(&fixture, fixture.message_id, second);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].event.kind,
            GroupLogEventKind::Social { event: "support".into(), witness: false }
        );
        assert_eq!((rows[0].counterpart, rows[0].run_id), (Some(first), Some(run_id)));
        assert!(later_rows(&fixture, fixture.message_id, first).is_empty());

        let replay_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            1,
            1,
            vec![round_call(
                replay_call,
                "record_social_event",
                json!({"kind":"support","from":"m1","to":"m2","source_message_id":fixture.message_id.to_string()}),
            )],
            TimestampMillis::new(11),
        );
        let replay = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 1,
                    space_id: shared,
                    expected_memory_revision: settlement.resulting_memory_revision,
                    change: None,
                    results: vec![MemoryToolResult {
                        execution_id: replay_call,
                        outcome: MemoryToolOutcome::Done { summary: None },
                    }],
                },
                GroupCompanionRoundOutputs {
                    members: members.clone(),
                    perspective_memories: Vec::new(),
                    social_events: vec![(replay_call, event)],
                    audience_corrections: Vec::new(),
                },
                &social_catalog(),
                TimestampMillis::new(12),
            )
            .expect("replay social event");
        assert_eq!(
            replay.results[0].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::AlreadyApplied
            }
        );
        assert_eq!(later_rows(&fixture, fixture.message_id, second), rows);

        let unknown_call = ToolExecutionId::new();
        let valid_call = ToolExecutionId::new();
        admit_social_round(
            &fixture.database,
            run_id,
            attempt_id,
            2,
            2,
            vec![
                round_call(
                    unknown_call,
                    "record_social_event",
                    json!({"kind":"nonsense","from":"m1","to":"m2","source_message_id":fixture.message_id.to_string()}),
                ),
                round_call(
                    valid_call,
                    "record_social_event",
                    json!({"kind":"support","from":"m2","to":"m1","source_message_id":fixture.message_id.to_string()}),
                ),
            ],
            TimestampMillis::new(12),
        );
        let mixed = fixture
            .database
            .commit_group_companion_memory_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id,
                    attempt_id,
                    round_ordinal: 2,
                    space_id: shared,
                    expected_memory_revision: replay.resulting_memory_revision,
                    change: None,
                    results: vec![
                        MemoryToolResult {
                            execution_id: unknown_call,
                            outcome: MemoryToolOutcome::Done { summary: None },
                        },
                        MemoryToolResult {
                            execution_id: valid_call,
                            outcome: MemoryToolOutcome::Done { summary: None },
                        },
                    ],
                },
                GroupCompanionRoundOutputs {
                    members,
                    perspective_memories: Vec::new(),
                    social_events: vec![
                        (
                            unknown_call,
                            GroupSocialEvent {
                                kind: "nonsense".into(),
                                from: Some(first),
                                to: second,
                                source_message_id: fixture.message_id,
                            },
                        ),
                        (
                            valid_call,
                            GroupSocialEvent {
                                kind: "support".into(),
                                from: Some(second),
                                to: first,
                                source_message_id: fixture.message_id,
                            },
                        ),
                    ],
                    audience_corrections: Vec::new(),
                },
                &social_catalog(),
                TimestampMillis::new(13),
            )
            .expect("mixed social round");
        assert!(matches!(
            mixed.results[0].outcome,
            MemoryToolOutcome::Skipped {
                reason: MemoryToolSkipReason::MalformedArguments
            }
        ));
        assert!(matches!(
            mixed.results[1].outcome,
            MemoryToolOutcome::SocialEventRecorded
        ));
        for member in [first, second] {
            assert_eq!(later_rows(&fixture, fixture.message_id, member).len(), 1);
        }
    }
}
