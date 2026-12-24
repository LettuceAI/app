//! Reads and writes the group rows of `companion_message_effects`: each member's state per message.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;

use lettuce_companions::{
    AudienceCorrectionOrigin, CompanionSoulConfig, EffectActor, EffectSource, GroupAudienceChange,
    GroupAudienceCorrection, GroupBranchAudience, GroupCompanionMemberState,
    GroupCompanionRepositoryError as Error, GroupHearingMark, GroupLogEvent, GroupLogEventKind,
    GroupLogMessage, GroupLogNode, GroupLogRow, GroupMessageAudienceMember, PreparedGroupMessage,
    RelationshipState, advance_group_member_state, group_audience_row, group_log_audience,
    group_log_order, group_message_rows, group_reply_counterpart, initial_group_member_state,
    initial_group_relationship, settle_group_member_rows, validate_runtime_state,
};
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, DynamicMemoryRunId, MessageId, PersonaId,
    TimestampMillis,
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::group_companion_adapter::AudienceCorrectionOutcome;

fn failure(error: impl std::fmt::Debug) -> Error {
    Error::Failure {
        reason: format!("{error:?}"),
    }
}

fn corrupt(error: impl std::fmt::Debug) -> Error {
    Error::Corrupt {
        reason: format!("{error:?}"),
    }
}

fn invalid(reason: impl Into<String>) -> Error {
    Error::Invalid {
        reason: reason.into(),
    }
}

fn parse<T: FromStr>(value: &str) -> Result<T, Error>
where
    T::Err: std::fmt::Debug,
{
    value.parse().map_err(corrupt)
}

fn persona_key(persona_id: Option<PersonaId>) -> String {
    persona_id.map_or_else(|| "__default__".to_owned(), |id| id.to_string())
}

fn json_ids(ids: impl IntoIterator<Item = MessageId>) -> Result<String, Error> {
    serde_json::to_string(&ids.into_iter().map(|id| id.to_string()).collect::<Vec<_>>())
        .map_err(failure)
}

pub(crate) struct ChatMessage {
    pub(crate) parent: Option<MessageId>,
    /// The character that wrote it; `None` is the persona, or nobody.
    pub(crate) author: Option<CharacterId>,
    pub(crate) deleted: bool,
    /// A visible message of the persona or a character, not a scene or system text.
    pub(crate) spoken: bool,
    pub(crate) created_at: i64,
}

/// The messages of a chat as the tree its branches form.
pub(crate) struct ChatTree {
    pub(crate) messages: HashMap<MessageId, ChatMessage>,
    pub(crate) children: HashMap<MessageId, Vec<MessageId>>,
    pub(crate) roots: Vec<MessageId>,
}

impl ChatTree {
    pub(crate) fn load_in(
        tx: &Transaction<'_>,
        conversation_id: ConversationId,
    ) -> Result<Self, Error> {
        let group: Option<bool> = tx
            .query_row(
                "SELECT kind = 'group' FROM conversations WHERE id = ?1",
                [conversation_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(failure)?;
        if group != Some(true) {
            return Err(invalid("the conversation is not a group chat"));
        }
        let mut statement = tx
            .prepare(
                "SELECT message.id, message.parent_message_id, message.visibility, message.role,
                        author.source_id, message.created_at
                   FROM conversation_messages message
                   LEFT JOIN conversation_participants author
                     ON author.conversation_id = message.conversation_id
                    AND author.id = message.author_participant_id
                    AND author.role = 'character' AND author.source_kind = 'character'
                  WHERE message.conversation_id = ?1
                  ORDER BY message.timeline_ordinal",
            )
            .map_err(failure)?;
        let mut order = Vec::new();
        let mut messages = HashMap::new();
        let mut rows = statement
            .query([conversation_id.to_string()])
            .map_err(failure)?;
        while let Some(row) = rows.next().map_err(failure)? {
            let id: MessageId = parse(&row.get::<_, String>(0).map_err(failure)?)?;
            let visibility: String = row.get(2).map_err(failure)?;
            let role: String = row.get(3).map_err(failure)?;
            let message = ChatMessage {
                parent: row
                    .get::<_, Option<String>>(1)
                    .map_err(failure)?
                    .as_deref()
                    .map(parse)
                    .transpose()?,
                author: row
                    .get::<_, Option<String>>(4)
                    .map_err(failure)?
                    .as_deref()
                    .map(parse)
                    .transpose()?
                    .filter(|_| role == "assistant"),
                deleted: visibility == "tombstoned",
                spoken: visibility == "visible" && matches!(role.as_str(), "user" | "assistant"),
                created_at: row.get(5).map_err(failure)?,
            };
            order.push(id);
            messages.insert(id, message);
        }
        let mut children: HashMap<MessageId, Vec<MessageId>> = HashMap::new();
        let mut roots = Vec::new();
        for id in order {
            match messages[&id]
                .parent
                .filter(|parent| messages.contains_key(parent))
            {
                Some(parent) => children.entry(parent).or_default().push(id),
                None => roots.push(id),
            }
        }
        Ok(Self {
            messages,
            children,
            roots,
        })
    }

    /// The messages from the start of the chat to `end`, oldest first, deleted ones left out.
    pub(crate) fn path_to(&self, end: Option<MessageId>) -> Vec<MessageId> {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut next = end;
        while let Some(id) = next.filter(|id| seen.insert(*id)) {
            let Some(message) = self.messages.get(&id) else {
                break;
            };
            if !message.deleted {
                path.push(id);
            }
            next = message.parent;
        }
        path.reverse();
        path
    }

    /// `start` and everything that follows it on any branch, parents first.
    fn below(&self, start: MessageId) -> Vec<GroupLogNode> {
        let mut order = vec![start];
        let mut nodes = Vec::new();
        while nodes.len() < order.len() {
            let id = order[nodes.len()];
            let message = &self.messages[&id];
            nodes.push(GroupLogNode {
                message_id: id,
                parent: message.parent,
                deleted: message.deleted,
            });
            order.extend(self.children.get(&id).into_iter().flatten());
        }
        nodes
    }
}

/// The message a branch ends with.
pub(crate) fn branch_end_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Option<MessageId>, Error> {
    tx.query_row(
        "SELECT coalesce(head_message_id, fork_message_id) FROM conversation_branches
          WHERE conversation_id = ?1 AND id = ?2",
        params![conversation_id.to_string(), branch_id.to_string()],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(failure)?
    .ok_or_else(|| invalid("the branch does not belong to the conversation"))?
    .as_deref()
    .map(parse)
    .transpose()
}

/// The character's companion settings as they are now; `None` when the character is gone.
fn soul_config_in(
    tx: &Transaction<'_>,
    character_id: CharacterId,
) -> Result<Option<CompanionSoulConfig>, Error> {
    Ok(
        crate::catalog::character_adapter::load_character_details(tx, character_id)
            .map_err(failure)?
            .map(|details| {
                details
                    .character
                    .defaults
                    .companion_soul
                    .unwrap_or_default()
            }),
    )
}

const ROW_COLUMNS: &str = "message_id, character_id, persona_id, actor, counterpart_character_id,
    source, ordinal, run_id, event_json, pre_state_json, draft_json, calculated_state_json,
    created_at, updated_at";

fn read_row(row: &rusqlite::Row<'_>) -> Result<GroupLogRow, Error> {
    let text = |index| row.get::<_, String>(index).map_err(corrupt);
    let optional = |index| row.get::<_, Option<String>>(index).map_err(corrupt);
    let (actor, source) = (text(3)?, text(5)?);
    let event = optional(8)?.ok_or_else(|| corrupt("a group log row has no event"))?;
    Ok(GroupLogRow {
        message_id: parse(&text(0)?)?,
        character_id: parse(&text(1)?)?,
        persona_id: optional(2)?.as_deref().map(parse).transpose()?,
        actor: EffectActor::from_db_str(&actor).ok_or_else(|| corrupt(&actor))?,
        counterpart: optional(4)?.as_deref().map(parse).transpose()?,
        source: EffectSource::from_db_str(&source).ok_or_else(|| corrupt(&source))?,
        ordinal: row.get(6).map_err(corrupt)?,
        run_id: optional(7)?.as_deref().map(parse).transpose()?,
        event: GroupLogEvent::from_json(&event).map_err(corrupt)?,
        pre_state: serde_json::from_str(&text(9)?).map_err(corrupt)?,
        draft: serde_json::from_str(&text(10)?).map_err(corrupt)?,
        calculated_state: serde_json::from_str(&text(11)?).map_err(corrupt)?,
        created_at: TimestampMillis::new(row.get(12).map_err(corrupt)?),
        updated_at: TimestampMillis::new(row.get(13).map_err(corrupt)?),
    })
}

fn load_rows_in(
    tx: &Transaction<'_>,
    selection: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<GroupLogRow>, Error> {
    let mut statement = tx
        .prepare(&format!(
            "SELECT {ROW_COLUMNS} FROM companion_message_effects WHERE {selection}"
        ))
        .map_err(failure)?;
    let mut rows = statement.query(values).map_err(failure)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(failure)? {
        result.push(read_row(row)?);
    }
    Ok(result)
}

/// The rows of some messages, in the order they take effect within a message and member.
pub(crate) fn group_log_rows_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_ids: &[MessageId],
) -> Result<Vec<GroupLogRow>, Error> {
    let mut rows = load_rows_in(
        tx,
        "conversation_id = ?1 AND message_id IN (SELECT value FROM json_each(?2))",
        params![
            conversation_id.to_string(),
            json_ids(message_ids.iter().copied())?
        ],
    )?;
    let position: HashMap<MessageId, usize> = message_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (*id, index))
        .collect();
    rows.sort_by_key(|row| (position[&row.message_id], row.character_id, row.order()));
    Ok(rows)
}

pub(crate) fn insert_group_log_row_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    row: &GroupLogRow,
) -> Result<(), Error> {
    check_row(row)?;
    tx.execute(
        "INSERT INTO companion_message_effects (
           conversation_id, message_id, character_id, persona_key, persona_id, actor,
           counterpart_character_id, source, ordinal, run_id, event_json, pre_state_json,
           draft_json, calculated_state_json, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            conversation_id.to_string(),
            row.message_id.to_string(),
            row.character_id.to_string(),
            persona_key(row.persona_id),
            row.persona_id.map(|id| id.to_string()),
            row.actor.as_db_str(),
            row.counterpart.map(|id| id.to_string()),
            row.source.as_db_str(),
            row.ordinal,
            row.run_id.map(|id| id.to_string()),
            serde_json::to_string(&row.event).map_err(failure)?,
            serde_json::to_string(&row.pre_state).map_err(failure)?,
            serde_json::to_string(&row.draft).map_err(failure)?,
            serde_json::to_string(&row.calculated_state).map_err(failure)?,
            row.created_at.get(),
            row.updated_at.get(),
        ],
    )
    .map_err(failure)?;
    Ok(())
}

fn update_row_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    row: &GroupLogRow,
) -> Result<(), Error> {
    check_row(row)?;
    tx.execute(
        "UPDATE companion_message_effects
            SET event_json = ?6, pre_state_json = ?7, draft_json = ?8,
                calculated_state_json = ?9, updated_at = ?10
          WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3
            AND source = ?4 AND ordinal = ?5",
        params![
            conversation_id.to_string(),
            row.message_id.to_string(),
            row.character_id.to_string(),
            row.source.as_db_str(),
            row.ordinal,
            serde_json::to_string(&row.event).map_err(failure)?,
            serde_json::to_string(&row.pre_state).map_err(failure)?,
            serde_json::to_string(&row.draft).map_err(failure)?,
            serde_json::to_string(&row.calculated_state).map_err(failure)?,
            row.updated_at.get(),
        ],
    )
    .map_err(failure)?;
    Ok(())
}

/// Takes the relationship to a deleted persona out of every group row. The rows stay: they also
/// hold the member's mood, and a row about another member has nothing of the persona.
pub(crate) fn forget_persona_in(tx: &Transaction<'_>, persona_id: PersonaId) -> Result<(), Error> {
    let ids: Vec<(i64, String)> = tx
        .prepare(
            "SELECT row.id, row.conversation_id FROM companion_message_effects row
               JOIN conversations chat ON chat.id = row.conversation_id AND chat.kind = 'group'
              WHERE row.persona_id = ?1 AND row.counterpart_character_id IS NULL
              ORDER BY row.id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([persona_id.to_string()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })
        .map_err(failure)?;
    let mut baselines: HashMap<CharacterId, RelationshipState> = HashMap::new();
    for (id, conversation) in ids {
        let mut row = match load_rows_in(tx, "id = ?1", [id]).map(|mut rows| rows.pop()) {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            // An unreadable row must not keep the persona alive.
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "an unreadable group log row of a deleted persona was removed"
                );
                tx.execute("DELETE FROM companion_message_effects WHERE id = ?1", [id])
                    .map_err(failure)?;
                continue;
            }
        };
        let baseline = match baselines.get(&row.character_id) {
            Some(baseline) => baseline.clone(),
            None => {
                let config = soul_config_in(tx, row.character_id)?.unwrap_or_default();
                let baseline = initial_group_relationship(&config);
                baselines.insert(row.character_id, baseline.clone());
                baseline
            }
        };
        row.forget_relationship(&baseline);
        update_row_in(tx, parse(&conversation)?, &row)?;
    }
    Ok(())
}

fn check_row(row: &GroupLogRow) -> Result<(), Error> {
    if row.counterpart == Some(row.character_id) {
        return Err(invalid("a group log row's counterpart is its own member"));
    }
    for state in [&row.pre_state, &row.calculated_state] {
        validate_runtime_state(state).map_err(|error| {
            invalid(format!("a group log row holds an invalid state: {error:?}"))
        })?;
    }
    row.draft
        .validate()
        .map_err(|error| invalid(format!("a group log row holds an invalid delta: {error:?}")))
}

/// The state of every member with a row on the path to `end`, read from no more than the rows that decide it.
fn logged_states_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    path: &[MessageId],
    only: Option<CharacterId>,
) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
    type Place = (usize, (u8, u32));
    #[derive(Default)]
    struct Newest {
        any: Option<(Place, i64)>,
        relationships: HashMap<(Option<String>, String), (Place, Place, i64)>,
    }
    let position: HashMap<String, usize> = path
        .iter()
        .enumerate()
        .map(|(index, id)| (id.to_string(), index))
        .collect();
    let mut newest: BTreeMap<String, Newest> = BTreeMap::new();
    {
        let mut statement = tx
            .prepare(
                "SELECT id, message_id, character_id, counterpart_character_id, persona_key, source,
                        ordinal, json_extract(event_json, '$.relationship') IS 1
                   FROM companion_message_effects
                  WHERE conversation_id = ?1 AND source <> 'audience'
                    AND (?2 IS NULL OR character_id = ?2)",
            )
            .map_err(failure)?;
        let mut rows = statement
            .query(params![
                conversation_id.to_string(),
                only.map(|id| id.to_string())
            ])
            .map_err(failure)?;
        while let Some(row) = rows.next().map_err(failure)? {
            let Some(index) = position.get(&row.get::<_, String>(1).map_err(failure)?) else {
                continue;
            };
            let source: String = row.get(5).map_err(failure)?;
            let source = EffectSource::from_db_str(&source).ok_or_else(|| corrupt(&source))?;
            let id: i64 = row.get(0).map_err(failure)?;
            let place = (
                *index,
                group_log_order(source, row.get(6).map_err(failure)?),
            );
            let member = newest.entry(row.get(2).map_err(failure)?).or_default();
            if member.any.is_none_or(|(newest, _)| newest < place) {
                member.any = Some((place, id));
            }
            if row.get::<_, bool>(7).map_err(failure)? {
                let counterpart: Option<String> = row.get(3).map_err(failure)?;
                // Between two members the persona of the row plays no part.
                let persona = match counterpart {
                    Some(_) => String::new(),
                    None => row.get(4).map_err(failure)?,
                };
                let entry = member
                    .relationships
                    .entry((counterpart, persona))
                    .or_insert((place, place, id));
                entry.0 = entry.0.min(place);
                if entry.1 < place {
                    (entry.1, entry.2) = (place, id);
                }
            }
        }
    }
    let mut states = BTreeMap::new();
    for (character, newest) in newest {
        let Some((_, last)) = newest.any else {
            continue;
        };
        let mut relationships: Vec<_> = newest.relationships.into_values().collect();
        relationships.sort_unstable_by_key(|(first, _, _)| *first);
        let mut state = initial_group_member_state(&CompanionSoulConfig::default());
        for id in relationships.into_iter().map(|(_, _, id)| id).chain([last]) {
            for row in load_rows_in(tx, "id = ?1", [id])? {
                advance_group_member_state(&mut state, &row);
            }
        }
        states.insert(parse(&character)?, state);
    }
    Ok(states)
}

fn member_states_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    path: &[MessageId],
) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
    let mut states = logged_states_in(tx, conversation_id, path, None)?;
    for member in character_members_in(tx, conversation_id)? {
        if !states.contains_key(&member)
            && let Some(config) = soul_config_in(tx, member)?
        {
            states.insert(member, initial_group_member_state(&config));
        }
    }
    // The log keeps how members felt about a character that was deleted since; nobody can meet it again.
    let mut known = BTreeMap::new();
    for state in states.values_mut() {
        let mut kept = Vec::with_capacity(state.member_relationships.len());
        for relationship in state.member_relationships.drain(..) {
            let target = relationship.target_character_id;
            let exists = match known.get(&target) {
                Some(exists) => *exists,
                None => {
                    let exists = character_exists_in(tx, target)?;
                    known.insert(target, exists);
                    exists
                }
            };
            if exists {
                kept.push(relationship);
            }
        }
        state.member_relationships = kept;
    }
    Ok(states)
}

fn character_exists_in(tx: &Transaction<'_>, character_id: CharacterId) -> Result<bool, Error> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM characters WHERE id = ?1)",
        [character_id.to_string()],
        |row| row.get(0),
    )
    .map_err(failure)
}

/// Every character with a place in the chat, also one that is switched off.
fn character_members_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Vec<CharacterId>, Error> {
    let mut statement = tx
        .prepare(
            "SELECT source_id FROM conversation_participants
              WHERE conversation_id = ?1 AND role = 'character' AND source_kind = 'character'",
        )
        .map_err(failure)?;
    statement
        .query_map([conversation_id.to_string()], |row| row.get::<_, String>(0))
        .map_err(failure)?
        .map(|id| parse(&id.map_err(failure)?))
        .collect()
}

/// Every member's state at the end of a branch.
pub(crate) fn group_member_states_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let end = branch_end_in(tx, conversation_id, branch_id)?;
    member_states_in(tx, conversation_id, &tree.path_to(end))
}

/// The members whose state on a branch was moved by a message or an event.
pub(crate) fn group_logged_members_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<BTreeSet<CharacterId>, Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let path = tree.path_to(branch_end_in(tx, conversation_id, branch_id)?);
    let mut statement = tx
        .prepare(
            "SELECT DISTINCT character_id FROM companion_message_effects
              WHERE conversation_id = ?1 AND source <> 'audience'
                AND message_id IN (SELECT value FROM json_each(?2))",
        )
        .map_err(failure)?;
    statement
        .query_map(
            params![conversation_id.to_string(), json_ids(path)?],
            |row| row.get::<_, String>(0),
        )
        .map_err(failure)?
        .map(|id| parse(&id.map_err(failure)?))
        .collect()
}

/// Every member's state right after a message.
pub(crate) fn group_member_states_at_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    if !tree.messages.contains_key(&message_id) {
        return Err(invalid("the message does not belong to the conversation"));
    }
    member_states_in(tx, conversation_id, &tree.path_to(Some(message_id)))
}

/// What a member that the group's log knows takes along into its own chat with the user; `None` when the group never moved it.
pub(crate) fn member_state_for_direct_chat_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    owner: lettuce_companions::CompanionStateOwner,
) -> Result<Option<lettuce_companions::CompanionRuntimeState>, Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let path = tree.path_to(Some(message_id));
    let state = logged_states_in(tx, conversation_id, &path, Some(owner.character_id))?
        .remove(&owner.character_id);
    let config = soul_config_in(tx, owner.character_id)?.unwrap_or_default();
    Ok(state.map(|state| {
        lettuce_companions::group_member_runtime_state(&state, None, owner.persona_id, &config)
    }))
}

/// Notes on a group message the state a member comes with from its own chat with the user.
pub(crate) fn carry_into_group_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    owner: lettuce_companions::CompanionStateOwner,
    carried: lettuce_companions::CompanionRuntimeState,
    now: TimestampMillis,
) -> Result<(), Error> {
    if !character_members_in(tx, conversation_id)?.contains(&owner.character_id) {
        return Ok(());
    }
    let Some(message_id) = branch_end_in(tx, conversation_id, branch_id)? else {
        return Ok(());
    };
    let author = ChatTree::load_in(tx, conversation_id)?
        .messages
        .get(&message_id)
        .and_then(|message| message.author);
    let config = soul_config_in(tx, owner.character_id)?.unwrap_or_default();
    let row = GroupLogRow {
        message_id,
        character_id: owner.character_id,
        persona_id: owner.persona_id,
        actor: match author {
            None => lettuce_companions::EffectActor::User,
            Some(author) if author == owner.character_id => {
                lettuce_companions::EffectActor::Companion
            }
            Some(_) => lettuce_companions::EffectActor::Member,
        },
        counterpart: None,
        source: EffectSource::Carry,
        ordinal: 0,
        run_id: None,
        event: GroupLogEvent::new(GroupLogEventKind::Carry, true),
        pre_state: lettuce_companions::group_member_runtime_state(
            &initial_group_member_state(&config),
            None,
            owner.persona_id,
            &config,
        ),
        draft: lettuce_companions::CompanionTurnEffectSeed::default(),
        calculated_state: carried,
        created_at: now,
        updated_at: now,
    };
    insert_group_log_row_in(tx, conversation_id, &row)
}

/// Who heard what on the visible path to a message.
pub(crate) struct GroupLogAudience {
    pub(crate) path: Vec<MessageId>,
    pub(crate) authors: BTreeMap<MessageId, CharacterId>,
    pub(crate) audience: BTreeMap<MessageId, BTreeSet<CharacterId>>,
    /// Members away after the last message.
    pub(crate) away: BTreeSet<CharacterId>,
    marks: Vec<GroupHearingMark>,
}

pub(crate) fn group_log_audience_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    tree: &ChatTree,
    end: Option<MessageId>,
) -> Result<GroupLogAudience, Error> {
    let mut path = tree.path_to(end);
    path.retain(|id| tree.messages[id].spoken);
    let on_path: HashSet<MessageId> = path.iter().copied().collect();
    let authors = path
        .iter()
        .filter_map(|id| Some((*id, tree.messages[id].author?)))
        .collect::<BTreeMap<_, _>>();
    let mut marks = Vec::new();
    let mut statement = tx
        .prepare(
            "SELECT message_id, character_id, ordinal,
                    CASE source WHEN 'audience' THEN event_json END
               FROM companion_message_effects
              WHERE conversation_id = ?1 AND source IN ('turn', 'audience')",
        )
        .map_err(failure)?;
    let mut rows = statement
        .query([conversation_id.to_string()])
        .map_err(failure)?;
    while let Some(row) = rows.next().map_err(failure)? {
        let message_id = parse(&row.get::<_, String>(0).map_err(failure)?)?;
        if !on_path.contains(&message_id) {
            continue;
        }
        let change = match row.get::<_, Option<String>>(3).map_err(failure)? {
            Some(event) => match GroupLogEvent::from_json(&event).map_err(corrupt)?.kind {
                GroupLogEventKind::Audience { change, .. } => Some::<GroupAudienceChange>(change),
                _ => return Err(corrupt("an audience row holds another event")),
            },
            None => None,
        };
        marks.push(GroupHearingMark {
            message_id,
            character_id: parse(&row.get::<_, String>(1).map_err(failure)?)?,
            ordinal: row.get(2).map_err(failure)?,
            change,
        });
    }
    // Nobody noted who heard a message the log does not know (companion mode off, no emotion model): everyone not away did.
    let logged: HashSet<MessageId> = marks
        .iter()
        .filter(|mark| mark.change.is_none())
        .map(|mark| mark.message_id)
        .collect();
    if path.iter().any(|id| !logged.contains(id)) {
        let members = character_members_in(tx, conversation_id)?;
        for message_id in path.iter().copied().filter(|id| !logged.contains(id)) {
            marks.extend(members.iter().map(|character_id| GroupHearingMark {
                message_id,
                character_id: *character_id,
                ordinal: 0,
                change: None,
            }));
        }
    }
    let (audience, away) = group_log_audience(&path, &authors, marks.iter().copied());
    Ok(GroupLogAudience {
        path,
        authors,
        audience,
        away,
        marks,
    })
}

fn branch_log_audience_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<GroupLogAudience, Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let end = branch_end_in(tx, conversation_id, branch_id)?;
    group_log_audience_in(tx, conversation_id, &tree, end)
}

pub(crate) fn group_branch_audience_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<GroupBranchAudience, Error> {
    let GroupLogAudience {
        path,
        authors,
        audience,
        away,
        ..
    } = branch_log_audience_in(tx, conversation_id, branch_id)?;
    Ok(GroupBranchAudience {
        path,
        authors,
        audience,
        away,
    })
}

/// Who of the members taking part now heard a message, and who was away after it.
pub(crate) fn group_message_audience_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    message_id: MessageId,
) -> Result<Vec<GroupMessageAudienceMember>, Error> {
    let branch = branch_log_audience_in(tx, conversation_id, branch_id)?;
    let position = branch
        .path
        .iter()
        .position(|id| *id == message_id)
        .ok_or_else(|| invalid("the message is not on the branch's visible path"))?;
    let heard = &branch.audience[&message_id];
    let (_, away_after) =
        group_log_audience(&branch.path[..=position], &branch.authors, branch.marks);
    let mut participants =
        super::conversation_mutations::effective_participants_in(tx, conversation_id)
            .map_err(failure)?;
    participants.sort_by_key(|participant| participant.ordinal);
    Ok(participants
        .into_iter()
        .filter(|participant| participant.enabled)
        .filter_map(|participant| match participant.source {
            lettuce_conversations::ParticipantSource::Character(character_id) => {
                Some(GroupMessageAudienceMember {
                    character_id,
                    heard: heard.contains(&character_id),
                    away_after: away_after.contains(&character_id),
                })
            }
            _ => None,
        })
        .collect())
}

/// Books a message: one turn row per present member in place of the ones it had. Social and audience rows stay and everything after them is calculated again.
///
/// Who is present, whom the message addresses and the states before it are read here, inside the
/// writing transaction. A message that was booked before keeps its persona and its members.
pub(crate) fn write_group_message_in(
    tx: &Transaction<'_>,
    prepared: &PreparedGroupMessage,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), Error> {
    let conversation_id = prepared.conversation_id;
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let message = tree
        .messages
        .get(&message_id)
        .filter(|message| !message.deleted)
        .ok_or_else(|| invalid("the message does not exist in the conversation"))?;
    let booked: Vec<GroupLogRow> = group_log_rows_in(tx, conversation_id, &[message_id])?
        .into_iter()
        .filter(|row| row.source == EffectSource::Turn)
        .collect();
    let before = group_log_audience_in(tx, conversation_id, &tree, message.parent)?;
    let persona_id = match booked.first() {
        Some(row) => row.persona_id,
        None if message.author.is_some() => {
            last_persona_in(tx, conversation_id, &before.path)?.unwrap_or(prepared.persona_id)
        }
        None => prepared.persona_id,
    };
    let members: Vec<CharacterId> = if booked.is_empty() {
        prepared.members.clone()
    } else {
        booked.iter().map(|row| row.character_id).collect()
    };
    // Someone away hears a message only by writing it; that also holds once another member writes it instead.
    let (mut present, gone): (Vec<_>, Vec<_>) = members
        .into_iter()
        .partition(|member| message.author == Some(*member) || !before.away.contains(member));
    if let Some(author) = message.author
        && !present.contains(&author)
    {
        present.push(author);
    }
    let previous_author = before.path.last().and_then(|id| tree.messages[id].author);
    let addressed = if !prepared.named.is_empty() {
        prepared.named.clone()
    } else if message.author.is_none() {
        present.clone()
    } else if prepared.names_persona {
        Vec::new()
    } else {
        previous_author.into_iter().collect()
    };
    let replying_to = message.author.and_then(|speaker| {
        let heard = before.path.iter().rev().filter(|id| {
            before
                .audience
                .get(id)
                .is_some_and(|heard| heard.contains(&speaker))
        });
        group_reply_counterpart(
            speaker,
            &addressed,
            prepared.names_persona,
            &present,
            heard.map(|id| tree.messages[id].author),
        )
    });
    let rows = group_message_rows(
        &GroupLogMessage {
            message_id,
            author: message.author,
            persona_id,
            present,
            addressed,
            replying_to,
            fired: prepared.fired.clone(),
            paused: prepared.paused,
            at: prepared.at,
        },
        now,
    );
    let rewrites = rows
        .into_iter()
        .map(|mut row| {
            if let Some(old) = booked
                .iter()
                .find(|old| old.character_id == row.character_id)
            {
                row.created_at = old.created_at;
            }
            (row.character_id, vec![row])
        })
        .chain(gone.into_iter().map(|member| (member, Vec::new())));
    for (character_id, rows) in rewrites {
        rewrite_member_in(
            tx,
            conversation_id,
            &tree,
            character_id,
            message_id,
            |old| old.message_id == message_id && old.source == EffectSource::Turn,
            rows,
            now,
        )?;
    }
    Ok(())
}

/// Takes the turn rows of a message back and calculates what follows again. A member whose log cannot be calculated only loses the row.
pub(crate) fn forget_group_message_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), Error> {
    let members: Vec<String> = {
        let mut statement = tx
            .prepare(
                "SELECT DISTINCT character_id FROM companion_message_effects
                  WHERE conversation_id = ?1 AND message_id = ?2 AND source = 'turn'
                  ORDER BY character_id",
            )
            .map_err(failure)?;
        statement
            .query_map(
                params![conversation_id.to_string(), message_id.to_string()],
                |row| row.get(0),
            )
            .map_err(failure)?
            .collect::<Result<_, _>>()
            .map_err(failure)?
    };
    if members.is_empty() {
        return Ok(());
    }
    let tree = ChatTree::load_in(tx, conversation_id)?;
    for member in members {
        let character_id: CharacterId = parse(&member)?;
        tx.execute_batch("SAVEPOINT forget_member")
            .map_err(failure)?;
        let outcome = rewrite_member_in(
            tx,
            conversation_id,
            &tree,
            character_id,
            message_id,
            |old| old.message_id == message_id && old.source == EffectSource::Turn,
            Vec::new(),
            now,
        );
        if let Err(error) = outcome {
            tracing::warn!(%conversation_id, %message_id, %character_id, ?error, "a member's log could not be calculated again; only the row goes");
            tx.execute_batch("ROLLBACK TO forget_member")
                .map_err(failure)?;
            tx.execute(
                "DELETE FROM companion_message_effects
                  WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3 AND source = 'turn'",
                params![conversation_id.to_string(), message_id.to_string(), member],
            )
            .map_err(failure)?;
        }
        tx.execute_batch("RELEASE forget_member").map_err(failure)?;
    }
    Ok(())
}

/// The persona of the newest logged message the user wrote on the path.
fn last_persona_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    path: &[MessageId],
) -> Result<Option<Option<PersonaId>>, Error> {
    let newest: Option<Option<String>> = tx
        .query_row(
            "SELECT row.persona_id FROM companion_message_effects row
               JOIN json_each(?2) place ON place.value = row.message_id
              WHERE row.conversation_id = ?1 AND row.source = 'turn' AND row.actor = 'user'
              ORDER BY place.key DESC LIMIT 1",
            params![conversation_id.to_string(), json_ids(path.iter().copied())?],
            |row| row.get(0),
        )
        .optional()
        .map_err(failure)?;
    newest
        .map(|persona| persona.as_deref().map(parse).transpose())
        .transpose()
}

/// Corrects who heard a message. The newest correction counts; one of the user is never overruled by a memory run.
pub(crate) fn apply_audience_correction_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    correction: &GroupAudienceCorrection,
    origin: AudienceCorrectionOrigin,
    run_id: Option<DynamicMemoryRunId>,
    now: TimestampMillis,
) -> Result<AudienceCorrectionOutcome, Error> {
    let GroupAudienceCorrection {
        character_id,
        message_id,
        heard,
        scope,
    } = *correction;
    let member: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_participants
                 WHERE conversation_id = ?1 AND role = 'character'
                   AND source_kind = 'character' AND source_id = ?2
             )",
            params![conversation_id.to_string(), character_id.to_string()],
            |row| row.get(0),
        )
        .map_err(failure)?;
    if !member {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let end = branch_end_in(tx, conversation_id, branch_id)?;
    let branch = group_log_audience_in(tx, conversation_id, &tree, end)?;
    if !branch.path.contains(&message_id) || branch.authors.get(&message_id) == Some(&character_id)
    {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let change = GroupAudienceChange::of(heard, scope);
    let at_message = group_log_rows_in(tx, conversation_id, &[message_id])?;
    let stored = |row: &&GroupLogRow| {
        row.character_id == character_id && row.source == EffectSource::Audience
    };
    if origin == AudienceCorrectionOrigin::Model
        && at_message.iter().filter(stored).any(|row| set_by_user(row))
    {
        return Ok(AudienceCorrectionOutcome::UserSet);
    }
    let newest = at_message
        .iter()
        .filter(stored)
        .max_by_key(|row| row.ordinal);
    if newest.is_some_and(|row| {
        matches!(row.event.kind, GroupLogEventKind::Audience { change: set, .. } if set == change)
    }) {
        return Ok(AudienceCorrectionOutcome::AlreadyApplied);
    }
    let logged = at_message
        .iter()
        .any(|row| row.source == EffectSource::Turn);
    if !heard
        && logged
        && !at_message
            .iter()
            .any(|row| row.character_id == character_id)
    {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let ordinal = newest.map_or(0, |row| row.ordinal + 1);
    let mark = GroupHearingMark {
        message_id,
        character_id,
        ordinal,
        change: Some(change),
    };
    let (audience, away) = group_log_audience(
        &branch.path,
        &branch.authors,
        branch.marks.iter().copied().chain([mark]),
    );
    if audience == branch.audience && away == branch.away {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let persona_id = match at_message.first() {
        Some(row) => row.persona_id,
        None => last_persona_in(tx, conversation_id, &branch.path)?.flatten(),
    };
    let by_user = origin == AudienceCorrectionOrigin::User;
    let author = branch.authors.get(&message_id).copied();
    let mut row = group_audience_row(
        message_id,
        author,
        character_id,
        persona_id,
        change,
        by_user,
        run_id,
        now,
    );
    row.ordinal = ordinal;
    rewrite_member_in(
        tx,
        conversation_id,
        &tree,
        character_id,
        message_id,
        |old| by_user && old.message_id == message_id && set_by_user(old),
        vec![row],
        now,
    )?;
    Ok(AudienceCorrectionOutcome::Applied)
}

fn set_by_user(row: &GroupLogRow) -> bool {
    matches!(
        row.event.kind,
        GroupLogEventKind::Audience { by_user: true, .. }
    )
}

/// Takes back a correction of a memory run that was stored before rows named their run.
pub(crate) fn remove_unnamed_audience_correction_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    correction: &GroupAudienceCorrection,
    now: TimestampMillis,
) -> Result<(), Error> {
    let unnamed = GroupLogEventKind::Audience {
        change: GroupAudienceChange::of(correction.heard, correction.scope),
        by_user: false,
    };
    let tree = ChatTree::load_in(tx, conversation_id)?;
    if !tree.messages.contains_key(&correction.message_id) {
        return Ok(());
    }
    rewrite_member_in(
        tx,
        conversation_id,
        &tree,
        correction.character_id,
        correction.message_id,
        |row| {
            row.message_id == correction.message_id
                && row.run_id.is_none()
                && row.event.kind == unnamed
        },
        Vec::new(),
        now,
    )
}

/// Copies the rows of copied messages into another group chat; the memory runs behind them are not copied.
pub(crate) fn copy_group_log_in(
    tx: &Transaction<'_>,
    source_conversation_id: ConversationId,
    target_conversation_id: ConversationId,
    message_ids: &HashMap<MessageId, MessageId>,
) -> Result<(), Error> {
    let sources: Vec<MessageId> = message_ids.keys().copied().collect();
    for mut row in group_log_rows_in(tx, source_conversation_id, &sources)? {
        row.message_id = message_ids[&row.message_id];
        row.run_id = None;
        insert_group_log_row_in(tx, target_conversation_id, &row)?;
    }
    Ok(())
}

// Parked with the booking of social events; tests still add audience rows with it.
#[cfg(test)]
/// Adds social or audience rows at messages that are already booked and calculates what follows them again.
pub(crate) fn add_group_log_rows_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    rows: Vec<GroupLogRow>,
    now: TimestampMillis,
) -> Result<(), Error> {
    let tree = ChatTree::load_in(tx, conversation_id)?;
    let mut by_place: BTreeMap<(CharacterId, MessageId), Vec<GroupLogRow>> = BTreeMap::new();
    for row in rows {
        by_place
            .entry((row.character_id, row.message_id))
            .or_default()
            .push(row);
    }
    for ((character_id, message_id), rows) in by_place {
        rewrite_member_in(
            tx,
            conversation_id,
            &tree,
            character_id,
            message_id,
            |_| false,
            rows,
            now,
        )?;
    }
    Ok(())
}

/// Takes back every row a memory run wrote; corrections of the user carry no run and stay.
pub(crate) fn remove_group_run_rows_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    run_id: DynamicMemoryRunId,
    now: TimestampMillis,
) -> Result<(), Error> {
    let places: BTreeSet<(CharacterId, MessageId)> = load_rows_in(
        tx,
        "conversation_id = ?1 AND run_id = ?2",
        params![conversation_id.to_string(), run_id.to_string()],
    )?
    .into_iter()
    .map(|row| (row.character_id, row.message_id))
    .collect();
    if places.is_empty() {
        return Ok(());
    }
    let tree = ChatTree::load_in(tx, conversation_id)?;
    for (character_id, message_id) in places {
        rewrite_member_in(
            tx,
            conversation_id,
            &tree,
            character_id,
            message_id,
            |row| row.message_id == message_id && row.run_id == Some(run_id),
            Vec::new(),
            now,
        )?;
    }
    Ok(())
}

/// Takes rows of one member out at a message, puts others in and settles the member from there on, on every branch. The state before is read here, inside the writing transaction.
#[allow(clippy::too_many_arguments)]
fn rewrite_member_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    tree: &ChatTree,
    character_id: CharacterId,
    message_id: MessageId,
    remove: impl Fn(&GroupLogRow) -> bool,
    insert: Vec<GroupLogRow>,
    now: TimestampMillis,
) -> Result<(), Error> {
    let Some(config) = soul_config_in(tx, character_id)? else {
        return Ok(());
    };
    let message = tree
        .messages
        .get(&message_id)
        .ok_or_else(|| invalid("a log row belongs to a message outside the conversation"))?;
    let before = logged_states_in(
        tx,
        conversation_id,
        &tree.path_to(message.parent),
        Some(character_id),
    )?
    .remove(&character_id)
    .unwrap_or_else(|| initial_group_member_state(&config));
    let nodes = tree.below(message_id);
    let stored = load_rows_in(
        tx,
        "conversation_id = ?1 AND character_id = ?2
         AND message_id IN (SELECT value FROM json_each(?3))",
        params![
            conversation_id.to_string(),
            character_id.to_string(),
            json_ids(nodes.iter().map(|node| node.message_id))?
        ],
    )?;
    let (removed, kept): (Vec<_>, Vec<_>) = stored.into_iter().partition(|row| remove(row));
    for row in &removed {
        tx.execute(
            "DELETE FROM companion_message_effects
              WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3
                AND source = ?4 AND ordinal = ?5",
            params![
                conversation_id.to_string(),
                row.message_id.to_string(),
                character_id.to_string(),
                row.source.as_db_str(),
                row.ordinal
            ],
        )
        .map_err(failure)?;
    }
    let key = |row: &GroupLogRow| (row.message_id, row.order());
    let previous: HashMap<_, GroupLogRow> =
        kept.iter().map(|row| (key(row), row.clone())).collect();
    let mut rows = kept;
    rows.extend(insert);
    settle_group_member_rows(&config, &before, &nodes, &mut rows);
    for mut row in rows {
        match previous.get(&key(&row)) {
            Some(old) if *old == row => {}
            Some(_) => {
                row.updated_at = now.max(row.created_at);
                update_row_in(tx, conversation_id, &row)?;
            }
            None => {
                row.updated_at = now.max(row.created_at);
                insert_group_log_row_in(tx, conversation_id, &row)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lettuce_companions::{GroupCompanionRepository, GroupHearing, log_group_message};
    #[cfg(any())]
    use lettuce_companions::{GroupSocialEvent, GroupSocialEventCatalog, group_social_rows};

    use super::*;
    use crate::Database;
    use crate::group_companion_chat_state_migration::tests::{Chat, companion, warm_config};

    struct Log<'a> {
        database: &'a Database,
        chat: Chat<'a>,
        members: Vec<CharacterId>,
    }

    impl<'a> Log<'a> {
        fn new(database: &'a Database, names: &[&str]) -> Self {
            let members: Vec<_> = names
                .iter()
                .map(|name| companion(database, name, warm_config()))
                .collect();
            Self {
                database,
                chat: Chat::new(database, &members, None, None),
                members,
            }
        }

        fn write<T>(&self, work: impl FnOnce(&Transaction<'_>) -> Result<T, Error>) -> T {
            let mut connection = self.database.connection().expect("connection");
            let tx = connection.transaction().expect("transaction");
            let result = work(&tx).expect("write");
            tx.commit().expect("commit");
            result
        }

        fn book(
            &self,
            message_id: MessageId,
            persona_id: Option<PersonaId>,
            addressed: &[CharacterId],
            label: &str,
        ) {
            let prepared = PreparedGroupMessage {
                conversation_id: self.chat.conversation,
                persona_id,
                members: self.members.clone(),
                named: addressed.to_vec(),
                names_persona: false,
                fired: fired(label),
                paused: false,
                at: TimestampMillis::new(1_000),
            };
            self.write(|tx| {
                write_group_message_in(tx, &prepared, message_id, TimestampMillis::new(2_000))
            });
        }

        fn say(
            &self,
            branch: ConversationBranchId,
            parent: Option<MessageId>,
            author: Option<CharacterId>,
            persona_id: Option<PersonaId>,
            addressed: &[CharacterId],
            label: &str,
        ) -> MessageId {
            let message = self.chat.message(branch, parent, author, 1_000);
            self.book(message, persona_id, addressed, label);
            message
        }

        /// Every row without the time it was last written.
        fn rows(&self, messages: &[MessageId]) -> Vec<GroupLogRow> {
            let mut rows = self
                .database
                .group_log_rows(self.chat.conversation, messages)
                .expect("rows");
            for row in &mut rows {
                row.updated_at = row.created_at;
            }
            rows
        }
    }

    fn fired(label: &str) -> Vec<String> {
        vec![label.to_owned()]
    }

    #[test]
    fn a_booked_message_reads_back_and_is_replaced_without_stacking() {
        let database = Database::open_in_memory().expect("database");
        let log = Log::new(&database, &["Ada", "Bea"]);
        let [ada, bea] = [log.members[0], log.members[1]];
        let root = log.chat.root;
        let (one, two) = (Some(PersonaId::new()), Some(PersonaId::new()));
        let m1 = log.say(root, None, None, one, &[ada, bea], "anger");
        let m2 = log.say(root, Some(m1), Some(ada), two, &[], "annoyance");
        let rows = log.rows(&[m1, m2]);
        assert_eq!(rows.len(), 4);
        // Ada answers the persona that wrote the message, also when the chat has switched since.
        let own = rows
            .iter()
            .find(|row| row.message_id == m2 && row.character_id == ada)
            .expect("row");
        assert_eq!(
            (own.counterpart, own.persona_id, own.actor),
            (None, one, EffectActor::Companion)
        );
        assert_eq!(
            own.event.kind,
            GroupLogEventKind::Message {
                hearing: GroupHearing::Spoke
            }
        );
        let states = database
            .group_member_states(log.chat.conversation, root)
            .expect("states");
        assert_eq!(
            states[&ada].persona_relationships[0].state,
            own.calculated_state.relationship_state
        );
        assert_eq!(
            states[&ada].persona_relationships[0]
                .state
                .interaction_count,
            2
        );
        assert_eq!(
            database
                .group_member_states_at(log.chat.conversation, m2)
                .expect("states"),
            states
        );

        // The writer gives what the pure calculation gives.
        let config = warm_config();
        let members = [ada, bea].map(|character_id| lettuce_companions::GroupCompanionMember {
            character_id,
            config: &config,
        });
        let mut direct = BTreeMap::new();
        for (message_id, author, addressed, label) in [
            (m1, None, vec![ada, bea], "anger"),
            (m2, Some(ada), vec![], "annoyance"),
        ] {
            log_group_message(
                &members,
                &mut direct,
                &GroupLogMessage {
                    message_id,
                    author,
                    persona_id: one,
                    present: vec![ada, bea],
                    addressed,
                    replying_to: None,
                    fired: fired(label),
                    paused: false,
                    at: TimestampMillis::new(1_000),
                },
                TimestampMillis::new(2_000),
            );
        }
        assert_eq!(direct, states);

        for label in ["love", "grief", "annoyance"] {
            log.book(m2, two, &[], label);
            assert_eq!(log.rows(&[m1, m2]) == rows, label == "annoyance");
        }
        assert_eq!(log.rows(&[m1, m2]).len(), 4);
        // A member without a row stands at its baseline.
        let fresh = Log::new(&database, &["Cas"]);
        let states = database
            .group_member_states(fresh.chat.conversation, fresh.chat.root)
            .expect("states");
        assert_eq!(
            states[&fresh.members[0]],
            initial_group_member_state(&config)
        );
    }

    // Parked: social events are not booked for now.
    #[cfg(any())]
    #[test]
    fn events_stay_when_their_message_is_replaced_and_leave_nothing_behind_when_taken_back() {
        let database = Database::open_in_memory().expect("database");
        let log = Log::new(&database, &["Ada", "Bea", "Cas"]);
        let [ada, bea, cas] = [log.members[0], log.members[1], log.members[2]];
        let root = log.chat.root;
        let one = Some(PersonaId::new());
        let m1 = log.say(root, None, None, one, &[ada, bea], "anger");
        let m2 = log.say(root, Some(m1), Some(ada), one, &[bea], "annoyance");
        let m3 = log.say(root, Some(m2), None, None, &[ada], "sadness");
        let branch = log.chat.fork(m1);
        let s2 = log.say(branch, Some(m1), Some(bea), one, &[ada], "caring");
        let all = [m1, m2, m3, s2];
        let start = log.rows(&all);
        let catalog = GroupSocialEventCatalog::from_json(
            r#"{"version":1,"kinds":[{"kind":"apology","emotion":{"hurt":-0.1},
                "relationship":{"closeness":0.0,"trust":0.1,"affection":0.0,"tension":-0.1,"stability":0.0},
                "witness_emotion":{"warmth":0.05}}]}"#,
        )
        .expect("catalog");
        let run = DynamicMemoryRunId::new();
        let conversation = log.chat.conversation;
        log.write(|tx| {
            let tree = ChatTree::load_in(tx, conversation)?;
            let heard = group_log_audience_in(
                tx,
                conversation,
                &tree,
                branch_end_in(tx, conversation, root)?,
            )?;
            let events = [GroupSocialEvent {
                kind: "apology".into(),
                from: None,
                to: ada,
                source_message_id: m1,
            }];
            let rows = group_log_rows_in(tx, conversation, &[m1])?;
            let outcome = group_social_rows(
                &log.members,
                &heard.path,
                &heard.authors,
                &heard.audience,
                &rows,
                None,
                &events,
                &catalog,
                Some(run),
                TimestampMillis::new(3_000),
            );
            assert_eq!(outcome.rows.len(), 3);
            add_group_log_rows_in(tx, conversation, outcome.rows, TimestampMillis::new(3_000))?;
            let left = |by_user, run_id| {
                group_audience_row(
                    m2,
                    Some(ada),
                    cas,
                    one,
                    GroupAudienceChange::LeftAudience,
                    by_user,
                    run_id,
                    TimestampMillis::new(3_000),
                )
            };
            add_group_log_rows_in(
                tx,
                conversation,
                vec![left(true, None)],
                TimestampMillis::new(3_000),
            )
        });
        let trust = |message| {
            database
                .group_member_states_at(conversation, message)
                .expect("states")[&ada]
                .persona_relationships
                .iter()
                .find(|relationship| relationship.persona_id == one)
                .expect("the persona of the message")
                .state
                .trust
        };
        let with_event = [m1, m3, s2].map(trust);
        log.write(|tx| {
            let tree = ChatTree::load_in(tx, conversation)?;
            let heard = group_log_audience_in(
                tx,
                conversation,
                &tree,
                branch_end_in(tx, conversation, root)?,
            )?;
            assert!(heard.away.contains(&cas) && !heard.audience[&m2].contains(&cas));
            Ok(())
        });

        log.book(m1, one, &[ada, bea], "joy");
        assert!(
            log.rows(&[m1])
                .iter()
                .filter(|row| row.source == EffectSource::Social)
                .count()
                == 3
        );
        log.book(m1, one, &[ada, bea], "anger");
        assert_eq!([m1, m3, s2].map(trust), with_event);

        log.write(|tx| {
            remove_group_run_rows_in(tx, conversation, run, TimestampMillis::new(4_000))
        });
        let mut rows = log.rows(&all);
        assert!(
            with_event
                .iter()
                .zip([m1, m3, s2].map(trust))
                .all(|(with, without)| *with > without)
        );
        // What the user set by hand stays.
        assert_eq!(
            rows.iter()
                .filter(|row| row.source == EffectSource::Audience)
                .count(),
            1
        );
        rows.retain(GroupLogRow::counts);
        assert_eq!(rows, start);
    }

    #[test]
    fn a_chat_that_is_no_group_is_refused() {
        let database = Database::open_in_memory().expect("database");
        assert!(matches!(
            database.group_member_states(ConversationId::new(), ConversationBranchId::new()),
            Err(Error::Invalid { .. })
        ));
    }
}
