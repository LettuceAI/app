//! The message log of a group chat: one row per message and member, each with the state before and after.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lettuce_types::{CharacterId, DynamicMemoryRunId, MessageId, PersonaId, TimestampMillis};
use serde::{Deserialize, Serialize};

use crate::{
    CompanionRuntimeState, CompanionSoulConfig, CompanionTurnEffectSeed, CompanionTurnInput,
    EffectActor, EffectSource, GroupCompanionEffectReason, GroupCompanionMember,
    GroupCompanionMemberState, GroupMemberRelationship, MessageAuthor, RelationshipDelta,
    RelationshipState, apply_turn, initial_group_member_state, initial_group_relationship,
    replay_stored_turn, upsert_group_persona_relationship,
};

pub const GROUP_LOG_EVENT_VERSION: u32 = 1;

/// How a member took part in a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupHearing {
    Spoke,
    Addressed,
    Witnessed,
}

/// A correction of who heard a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupAudienceChange {
    Unheard,
    LeftAudience,
    Overheard,
    JoinedAudience,
}

impl GroupAudienceChange {
    #[must_use]
    pub const fn of_reason(reason: GroupCompanionEffectReason) -> Option<Self> {
        match reason {
            GroupCompanionEffectReason::Unheard => Some(Self::Unheard),
            GroupCompanionEffectReason::LeftAudience => Some(Self::LeftAudience),
            GroupCompanionEffectReason::Overheard => Some(Self::Overheard),
            GroupCompanionEffectReason::JoinedAudience => Some(Self::JoinedAudience),
            GroupCompanionEffectReason::Witnessed
            | GroupCompanionEffectReason::Addressed
            | GroupCompanionEffectReason::SocialEvent => None,
        }
    }

    #[must_use]
    pub const fn of(heard: bool, scope: lettuce_memory::AudienceScope) -> Self {
        use lettuce_memory::AudienceScope::{Message, Onward};
        match (heard, scope) {
            (false, Message) => Self::Unheard,
            (false, Onward) => Self::LeftAudience,
            (true, Message) => Self::Overheard,
            (true, Onward) => Self::JoinedAudience,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "snake_case")]
pub enum GroupLogEventKind {
    Message {
        hearing: GroupHearing,
    },
    Social {
        event: String,
        /// The member only saw the event happen to someone else.
        witness: bool,
    },
    Audience {
        change: GroupAudienceChange,
        /// Set by the user; a memory run never replaces it.
        by_user: bool,
    },
    /// A state taken over from older data.
    Carry,
}

/// What a row was calculated from; enough to calculate it again without the classifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupLogInput {
    /// The labels the message fires.
    pub fired: Vec<String>,
    /// The chat was paused: the message moves nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    pub at: TimestampMillis,
}

/// Reads a stored input; one of an older version held fixed deltas today's rules cannot calculate from, so its row keeps what it recorded.
fn current_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<GroupLogInput>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        fired: Option<Vec<String>>,
        #[serde(default)]
        paused: bool,
        at: TimestampMillis,
        #[serde(default, rename = "signals")]
        _signals: serde::de::IgnoredAny,
        #[serde(default, rename = "emotion_delta")]
        _emotion_delta: serde::de::IgnoredAny,
        #[serde(default, rename = "relationship_delta")]
        _relationship_delta: serde::de::IgnoredAny,
        #[serde(default, rename = "confidence")]
        _confidence: serde::de::IgnoredAny,
    }
    let record: Option<Record> = Option::deserialize(deserializer)?;
    Ok(record.and_then(|record| {
        Some(GroupLogInput {
            fired: record.fired?,
            paused: record.paused,
            at: record.at,
        })
    }))
}

/// The states a migrated row was stored with, kept while a changed history moves it off them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupLogRecord {
    pub pre_state: CompanionRuntimeState,
    pub calculated_state: CompanionRuntimeState,
}

/// The `event_json` document of a group row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupLogEvent {
    pub version: u32,
    pub kind: GroupLogEventKind,
    /// Whether the row sets the relationship to its counterpart; otherwise it only shows the one that stood.
    pub relationship: bool,
    /// Missing on migrated rows.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "current_input"
    )]
    pub input: Option<GroupLogInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<Box<GroupLogRecord>>,
}

impl GroupLogEvent {
    #[must_use]
    pub const fn new(kind: GroupLogEventKind, relationship: bool) -> Self {
        Self {
            version: GROUP_LOG_EVENT_VERSION,
            kind,
            relationship,
            input: None,
            recorded: None,
        }
    }

    /// Reads a stored document; a version this build does not know is an error, never a guess.
    pub fn from_json(source: &str) -> Result<Self, String> {
        let event: Self = serde_json::from_str(source).map_err(|error| error.to_string())?;
        if event.version != GROUP_LOG_EVENT_VERSION {
            return Err(format!(
                "unsupported group log event version {}",
                event.version
            ));
        }
        Ok(event)
    }
}

/// One log row of a group chat.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupLogRow {
    pub message_id: MessageId,
    /// Whose state the row holds.
    pub character_id: CharacterId,
    /// The persona that was active at the message.
    pub persona_id: Option<PersonaId>,
    pub actor: EffectActor,
    /// Whom the relationship is about; `None` is the persona.
    pub counterpart: Option<CharacterId>,
    pub source: EffectSource,
    pub ordinal: u32,
    pub run_id: Option<DynamicMemoryRunId>,
    pub event: GroupLogEvent,
    pub pre_state: CompanionRuntimeState,
    pub draft: CompanionTurnEffectSeed,
    pub calculated_state: CompanionRuntimeState,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

impl GroupLogRow {
    /// Removes what the row knows of the relationship to its counterpart and keeps the emotions.
    pub fn forget_relationship(&mut self, baseline: &RelationshipState) {
        let recorded = self.event.recorded.as_deref_mut();
        for state in [&mut self.pre_state, &mut self.calculated_state]
            .into_iter()
            .chain(
                recorded
                    .into_iter()
                    .flat_map(|kept| [&mut kept.pre_state, &mut kept.calculated_state]),
            )
        {
            state.relationship_state = baseline.clone();
        }
        self.draft.relationship_delta = RelationshipDelta::default();
        self.event.relationship = false;
    }

    /// The order rows of one message take effect in: what a migration carried over stands before events found later.
    #[must_use]
    pub const fn order(&self) -> (u8, u32) {
        group_log_order(self.source, self.ordinal)
    }

    /// Whether the row says anything about the member's state.
    #[must_use]
    pub fn counts(&self) -> bool {
        self.source != EffectSource::Audience
    }
}

#[must_use]
pub const fn group_log_order(source: EffectSource, ordinal: u32) -> (u8, u32) {
    let rank = match source {
        EffectSource::Turn => 0,
        EffectSource::Carry => 1,
        EffectSource::Social => 2,
        EffectSource::Audience => 3,
    };
    (rank, ordinal)
}

/// A message as the log books it. Members are named by character, the user's persona is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupLogMessage {
    pub message_id: MessageId,
    pub author: Option<CharacterId>,
    pub persona_id: Option<PersonaId>,
    pub present: Vec<CharacterId>,
    pub addressed: Vec<CharacterId>,
    /// Whom a member's message answers, see [`group_reply_counterpart`]; unused for the persona's own messages.
    pub replying_to: Option<CharacterId>,
    /// The labels the message fires.
    pub fired: Vec<String>,
    /// The chat is paused: the message moves nothing.
    pub paused: bool,
    pub at: TimestampMillis,
}

/// Whom a member's message is about: the one it names among the persona and the present members, else whoever spoke last before it, else the persona.
///
/// Several names in one message do not say whom it answers, and neither does none; the newest
/// message of someone else does. `earlier_authors` lists the authors before the message, newest first.
#[must_use]
pub fn group_reply_counterpart(
    speaker: CharacterId,
    addressed: &[CharacterId],
    names_persona: bool,
    present: &[CharacterId],
    earlier_authors: impl IntoIterator<Item = Option<CharacterId>>,
) -> Option<CharacterId> {
    let named: BTreeSet<CharacterId> = addressed
        .iter()
        .copied()
        .filter(|member| *member != speaker && present.contains(member))
        .collect();
    match (named.len(), names_persona) {
        (0, true) => return None,
        (1, false) => return named.first().copied(),
        _ => {}
    }
    earlier_authors
        .into_iter()
        .find(|author| *author != Some(speaker))
        .flatten()
}

/// Exactly one row per present member; their states are filled in by [`settle_group_member_rows`].
#[must_use]
pub fn group_message_rows(message: &GroupLogMessage, now: TimestampMillis) -> Vec<GroupLogRow> {
    let mut members: Vec<CharacterId> = Vec::new();
    for member in message.present.iter().copied().chain(message.author) {
        if !members.contains(&member) {
            members.push(member);
        }
    }
    members
        .into_iter()
        .map(|character_id| {
            let spoke = message.author == Some(character_id);
            let hearing = if spoke {
                GroupHearing::Spoke
            } else if message.addressed.contains(&character_id) {
                GroupHearing::Addressed
            } else {
                GroupHearing::Witnessed
            };
            let counterpart = if spoke {
                message.replying_to
            } else {
                message.author
            };
            // Parked: member-to-member relationships are carried by roleplay and memories; was hearing != GroupHearing::Witnessed.
            let relationship = hearing != GroupHearing::Witnessed && counterpart.is_none();
            let mut event =
                GroupLogEvent::new(GroupLogEventKind::Message { hearing }, relationship);
            event.input = Some(GroupLogInput {
                fired: message.fired.clone(),
                paused: message.paused,
                at: message.at,
            });
            unsettled_row(
                message.message_id,
                character_id,
                message.persona_id,
                counterpart,
                actor_of(message.author, character_id),
                event,
                EffectSource::Turn,
                now,
            )
        })
        .collect()
}

#[must_use]
pub fn actor_of(author: Option<CharacterId>, member: CharacterId) -> EffectActor {
    match author {
        None => EffectActor::User,
        Some(author) if author == member => EffectActor::Companion,
        Some(_) => EffectActor::Member,
    }
}

/// A correction of who heard a message; it moves no state.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn group_audience_row(
    message_id: MessageId,
    author: Option<CharacterId>,
    character_id: CharacterId,
    persona_id: Option<PersonaId>,
    change: GroupAudienceChange,
    by_user: bool,
    run_id: Option<DynamicMemoryRunId>,
    now: TimestampMillis,
) -> GroupLogRow {
    let mut row = unsettled_row(
        message_id,
        character_id,
        persona_id,
        author.filter(|author| *author != character_id),
        actor_of(author, character_id),
        GroupLogEvent::new(GroupLogEventKind::Audience { change, by_user }, false),
        EffectSource::Audience,
        now,
    );
    row.run_id = run_id;
    row
}

#[allow(clippy::too_many_arguments)]
fn unsettled_row(
    message_id: MessageId,
    character_id: CharacterId,
    persona_id: Option<PersonaId>,
    counterpart: Option<CharacterId>,
    actor: EffectActor,
    event: GroupLogEvent,
    source: EffectSource,
    now: TimestampMillis,
) -> GroupLogRow {
    let config = CompanionSoulConfig::default();
    let unsettled = group_member_runtime_state(
        &initial_group_member_state(&config),
        counterpart,
        persona_id,
        &config,
    );
    GroupLogRow {
        message_id,
        character_id,
        persona_id,
        actor,
        counterpart,
        source,
        ordinal: 0,
        run_id: None,
        event,
        pre_state: unsettled.clone(),
        draft: CompanionTurnEffectSeed {
            actor,
            ..CompanionTurnEffectSeed::default()
        },
        calculated_state: unsettled,
        created_at: now,
        updated_at: now,
    }
}

// Parked: social events are not booked for now; roleplay and memories carry what happens between members.
#[cfg(any())]
mod parked_social {
    use super::*;

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct GroupSocialRows {
        /// The rows to insert; their states are filled in by [`settle_group_member_rows`].
        pub rows: Vec<GroupLogRow>,
        pub applied: Vec<GroupSocialEvent>,
        pub dropped: Vec<(GroupSocialEvent, GroupSocialDropReason)>,
    }

    /// Turns events a memory run found into rows at the message they happened in. The persona is the one that message was logged under.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn group_social_rows(
        members: &[CharacterId],
        path: &[MessageId],
        authors: &BTreeMap<MessageId, CharacterId>,
        audience: &BTreeMap<MessageId, BTreeSet<CharacterId>>,
        rows: &[GroupLogRow],
        chat_persona: Option<PersonaId>,
        events: &[GroupSocialEvent],
        catalog: &GroupSocialEventCatalog,
        run_id: Option<DynamicMemoryRunId>,
        now: TimestampMillis,
    ) -> GroupSocialRows {
        let already_applied: BTreeSet<GroupSocialEvent> = rows
            .iter()
            .filter_map(|row| match &row.event.kind {
                GroupLogEventKind::Social {
                    event,
                    witness: false,
                } => Some(GroupSocialEvent {
                    kind: event.clone(),
                    from: row.counterpart,
                    to: row.character_id,
                    source_message_id: row.message_id,
                }),
                _ => None,
            })
            .collect();
        let member_ids: HashSet<CharacterId> = members.iter().copied().collect();
        let (accepted, dropped) = accept_social_events(
            &member_ids,
            path,
            audience,
            &already_applied,
            events,
            catalog,
        );
        let mut outcome = GroupSocialRows {
            dropped,
            ..GroupSocialRows::default()
        };
        for (_, _, event, kind) in accepted {
            let message_id = event.source_message_id;
            let turn = rows
                .iter()
                .find(|row| row.message_id == message_id && row.source == EffectSource::Turn);
            let persona_id = turn.map_or(chat_persona, |row| row.persona_id);
            let at = turn.map_or(now, |row| row.calculated_state.updated_at);
            let author = authors.get(&message_id).copied();
            let mut add = |character_id, counterpart, emotion: &EmotionVector, witness: bool| {
                let mut log_event = GroupLogEvent::new(
                    GroupLogEventKind::Social {
                        event: event.kind.clone(),
                        witness,
                    },
                    !witness,
                );
                log_event.input = Some(GroupLogInput {
                    signals: vec![format!("social:{}", event.kind)],
                    emotion_delta: emotion.clone(),
                    relationship_delta: kind.relationship.clone(),
                    confidence: None,
                    at,
                });
                let ordinal = rows
                    .iter()
                    .chain(&outcome.rows)
                    .filter(|row| {
                        row.message_id == message_id
                            && row.character_id == character_id
                            && row.source == EffectSource::Social
                    })
                    .map(|row| row.ordinal + 1)
                    .max()
                    .unwrap_or(0);
                let mut row = unsettled_row(
                    message_id,
                    character_id,
                    persona_id,
                    counterpart,
                    actor_of(author, character_id),
                    log_event,
                    EffectSource::Social,
                    now,
                );
                row.ordinal = ordinal;
                row.run_id = run_id;
                outcome.rows.push(row);
            };
            add(event.to, event.from, &kind.emotion, false);
            if let Some(emotion) = &kind.witness_emotion {
                for witness in members.iter().copied() {
                    if witness != event.to
                        && event.from != Some(witness)
                        && audience
                            .get(&message_id)
                            .is_some_and(|heard| heard.contains(&witness))
                    {
                        add(witness, event.from, emotion, true);
                    }
                }
            }
            outcome.applied.push(event.clone());
        }
        outcome
    }
}

/// The member's state as one row shows it: its emotions and its relationship to the counterpart.
#[must_use]
pub fn group_member_runtime_state(
    state: &GroupCompanionMemberState,
    counterpart: Option<CharacterId>,
    persona_id: Option<PersonaId>,
    config: &CompanionSoulConfig,
) -> CompanionRuntimeState {
    let relationship_state = match counterpart {
        None => state.persona_relationship(persona_id, config),
        Some(target) => state
            .member_relationships
            .iter()
            .find(|relationship| relationship.target_character_id == target)
            .map_or_else(
                || initial_group_relationship(config),
                |relationship| relationship.state.clone(),
            ),
    };
    CompanionRuntimeState {
        emotional_state: state.emotional_state.clone(),
        relationship_state,
        active_signals: Vec::new(),
        updated_at: state.emotional_state.updated_at,
    }
}

/// Moves a member's state on to what a row left.
pub fn advance_group_member_state(state: &mut GroupCompanionMemberState, row: &GroupLogRow) {
    if !row.counts() {
        return;
    }
    state.emotional_state = row.calculated_state.emotional_state.clone();
    if row.event.relationship {
        set_relationship(
            state,
            row.counterpart,
            row.persona_id,
            row.calculated_state.relationship_state.clone(),
        );
    }
}

fn set_relationship(
    state: &mut GroupCompanionMemberState,
    counterpart: Option<CharacterId>,
    persona_id: Option<PersonaId>,
    relationship: RelationshipState,
) {
    let Some(target_character_id) = counterpart else {
        upsert_group_persona_relationship(
            &mut state.persona_relationships,
            persona_id,
            relationship,
        );
        return;
    };
    match state
        .member_relationships
        .binary_search_by_key(&target_character_id, |relationship| {
            relationship.target_character_id
        }) {
        Ok(index) => state.member_relationships[index].state = relationship,
        Err(index) => state.member_relationships.insert(
            index,
            GroupMemberRelationship {
                target_character_id,
                state: relationship,
            },
        ),
    }
}

/// A member's state after the rows of its path, oldest message first: the last row gives the emotions, the last row per counterpart its relationship.
#[must_use]
pub fn group_member_state_from_rows<'a>(
    config: &CompanionSoulConfig,
    rows: impl IntoIterator<Item = &'a GroupLogRow>,
) -> GroupCompanionMemberState {
    let mut state = initial_group_member_state(config);
    for row in rows {
        advance_group_member_state(&mut state, row);
    }
    state
}

/// One message of the tree below a changed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupLogNode {
    pub message_id: MessageId,
    pub parent: Option<MessageId>,
    /// A deleted message is passed over; its rows stay as they are.
    pub deleted: bool,
}

/// Calculates the rows of one member again, in order, on every branch below the first node.
///
/// `before` is the state ahead of the first node, `nodes` lists parents before their children and
/// `rows` holds the member's rows of those messages. A row with an input is calculated by today's
/// rules; a migrated one keeps its recorded outcome, moved by what its changed start still makes out.
/// No delta is ever taken back.
pub fn settle_group_member_rows(
    config: &CompanionSoulConfig,
    before: &GroupCompanionMemberState,
    nodes: &[GroupLogNode],
    rows: &mut [GroupLogRow],
) {
    rows.sort_by_key(GroupLogRow::order);
    let mut by_message: HashMap<MessageId, Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        by_message.entry(row.message_id).or_default().push(index);
    }
    let mut after: HashMap<MessageId, GroupCompanionMemberState> = HashMap::new();
    for node in nodes {
        let mut state = node
            .parent
            .and_then(|parent| after.get(&parent))
            .unwrap_or(before)
            .clone();
        if !node.deleted {
            for index in by_message.get(&node.message_id).into_iter().flatten() {
                let row = &mut rows[*index];
                settle_row(config, &state, row);
                advance_group_member_state(&mut state, row);
            }
        }
        after.insert(node.message_id, state);
    }
}

/// Books one message directly: its rows with their states, and `states` moved on.
pub fn log_group_message(
    members: &[GroupCompanionMember<'_>],
    states: &mut BTreeMap<CharacterId, GroupCompanionMemberState>,
    message: &GroupLogMessage,
    now: TimestampMillis,
) -> Vec<GroupLogRow> {
    group_message_rows(message, now)
        .into_iter()
        .filter_map(|mut row| {
            let config = members
                .iter()
                .find(|member| member.character_id == row.character_id)?
                .config;
            let state = states
                .entry(row.character_id)
                .or_insert_with(|| initial_group_member_state(config));
            settle_row(config, state, &mut row);
            advance_group_member_state(state, &row);
            Some(row)
        })
        .collect()
}

fn settle_row(
    config: &CompanionSoulConfig,
    state: &GroupCompanionMemberState,
    row: &mut GroupLogRow,
) {
    let pre = group_member_runtime_state(state, row.counterpart, row.persona_id, config);
    if !row.counts() {
        row.pre_state = pre.clone();
        row.calculated_state = pre;
    } else if let Some(input) = &row.event.input {
        let (calculated, draft) = calculate(config, &pre, row, input);
        row.pre_state = pre;
        row.calculated_state = calculated;
        row.draft = draft;
    } else {
        let recorded = row.event.recorded.take().unwrap_or_else(|| {
            Box::new(GroupLogRecord {
                pre_state: row.pre_state.clone(),
                calculated_state: row.calculated_state.clone(),
            })
        });
        if pre == recorded.pre_state {
            row.calculated_state = recorded.calculated_state;
        } else {
            row.calculated_state = moved_record(config, &pre, row, &recorded);
            row.event.recorded = Some(recorded);
        }
        row.pre_state = pre;
    }
}

fn calculate(
    config: &CompanionSoulConfig,
    pre: &CompanionRuntimeState,
    row: &GroupLogRow,
    input: &GroupLogInput,
) -> (CompanionRuntimeState, CompanionTurnEffectSeed) {
    let author = match row.actor {
        EffectActor::Companion => MessageAuthor::Companion,
        EffectActor::User => MessageAuthor::User,
        // Another member's message moves neither this member's feelings nor, while parked, a relationship.
        EffectActor::Member => {
            let draft = CompanionTurnEffectSeed {
                actor: row.actor,
                ..CompanionTurnEffectSeed::default()
            };
            return (pre.clone(), draft);
        }
    };
    if input.paused {
        let draft = CompanionTurnEffectSeed {
            actor: row.actor,
            ..CompanionTurnEffectSeed::default()
        };
        return (pre.clone(), draft);
    }
    let turn_input = CompanionTurnInput {
        fired: input.fired.clone(),
        author,
        now: input.at,
    };
    let mut transition = apply_turn(
        pre,
        &config.soul.regulation_style,
        &config.relationship_defaults,
        &turn_input,
    );
    if !row.event.relationship {
        transition.current.relationship_state = pre.relationship_state.clone();
        transition.effect_baseline.relationship_state = pre.relationship_state.clone();
    }
    let draft = CompanionTurnEffectSeed {
        actor: row.actor,
        pre_state: None,
        post_state: None,
        ..CompanionTurnEffectSeed::from_transition(&transition)
    };
    (transition.current, draft)
}

/// What a migrated row leaves when its start changed. A part the row did not touch is passed on.
/// Otherwise the recorded outcome moves by the difference the old rule makes between the two
/// starts: the stored delta is relative to that rule's decay, so today's rule would shift the row
/// even without a change, and whatever the delta does not explain stays in the recorded outcome.
fn moved_record(
    config: &CompanionSoulConfig,
    pre: &CompanionRuntimeState,
    row: &GroupLogRow,
    recorded: &GroupLogRecord,
) -> CompanionRuntimeState {
    let (was, stood) = (&recorded.pre_state, &recorded.calculated_state);
    let heard_turn = matches!(
        row.event.kind,
        GroupLogEventKind::Message {
            hearing: GroupHearing::Addressed | GroupHearing::Witnessed
        }
    );
    let (from, to) = if heard_turn {
        let by_old_rule = |start: &CompanionRuntimeState| {
            replay_stored_turn(
                start,
                &config.relationship_defaults,
                &row.draft,
                stood.updated_at,
            )
        };
        (by_old_rule(was), by_old_rule(pre))
    } else {
        (was.clone(), pre.clone())
    };
    // The rule of an older version moved no bucket, so what the row left of the feelings stands.
    let emotional_state = if was.emotional_state.levels == stood.emotional_state.levels {
        pre.emotional_state.clone()
    } else {
        stood.emotional_state.clone()
    };
    let relationship_state =
        if !row.event.relationship || was.relationship_state == stood.relationship_state {
            pre.relationship_state.clone()
        } else {
            let (stood, from, to) = (
                &stood.relationship_state,
                &from.relationship_state,
                &to.relationship_state,
            );
            let signed = |stood: f64, from: f64, to: f64| (stood + (to - from)).clamp(-1.0, 1.0);
            let unit = |stood: f64, from: f64, to: f64| (stood + (to - from)).clamp(0.0, 1.0);
            RelationshipState {
                closeness: signed(stood.closeness, from.closeness, to.closeness),
                trust: signed(stood.trust, from.trust, to.trust),
                affection: signed(stood.affection, from.affection, to.affection),
                tension: unit(stood.tension, from.tension, to.tension),
                stability: unit(stood.stability, from.stability, to.stability),
                interaction_count: (stood.interaction_count + to.interaction_count)
                    .saturating_sub(from.interaction_count),
                last_interaction_at: stood.last_interaction_at,
            }
        };
    CompanionRuntimeState {
        active_signals: stood.active_signals.clone(),
        updated_at: emotional_state.updated_at,
        emotional_state,
        relationship_state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        GroupHearingMark, RelationshipDefaults, group_log_audience, initial_runtime_state,
        validate_runtime_state,
    };

    const NOW: TimestampMillis = TimestampMillis::new(9_000_000);

    fn fired(label: &str) -> Vec<String> {
        vec![label.to_owned()]
    }

    // Parked: social events are not booked for now; roleplay and memories carry what happens between members.
    #[cfg(any())]
    fn catalog() -> GroupSocialEventCatalog {
        GroupSocialEventCatalog::from_json(
            r#"{"version":1,"kinds":[
                {"kind":"apology","emotion":{"warmth":0.1,"hurt":-0.1,"tension":-0.1},
                 "relationship":{"closeness":0.06,"trust":0.1,"affection":0.05,"tension":-0.1,"stability":0.05},
                 "witness_emotion":{"warmth":0.05}},
                {"kind":"betrayal","emotion":{"hurt":1.0,"trust":-1.0},
                 "relationship":{"closeness":-1.0,"trust":-1.0,"affection":-1.0,"tension":1.0,"stability":-1.0},
                 "witness_emotion":null}]}"#,
        )
        .expect("catalog")
    }

    /// A chat as tree, rows and the states at each branch's end, every message booked directly.
    struct Chat {
        configs: Vec<(CharacterId, CompanionSoulConfig)>,
        nodes: Vec<GroupLogNode>,
        authors: BTreeMap<MessageId, CharacterId>,
        rows: Vec<GroupLogRow>,
        paused: bool,
    }

    impl Chat {
        fn new(members: &[CharacterId]) -> Self {
            let config = CompanionSoulConfig {
                relationship_defaults: RelationshipDefaults {
                    closeness: 0.3,
                    trust: 0.4,
                    affection: 0.2,
                    tension: 0.1,
                },
                ..CompanionSoulConfig::default()
            };
            Self {
                configs: members
                    .iter()
                    .map(|member| (*member, config.clone()))
                    .collect(),
                nodes: Vec::new(),
                authors: BTreeMap::new(),
                rows: Vec::new(),
                paused: false,
            }
        }

        fn path(&self, end: MessageId) -> Vec<MessageId> {
            let mut path = vec![end];
            while let Some(parent) = self
                .nodes
                .iter()
                .find(|node| node.message_id == path[path.len() - 1])
                .and_then(|node| node.parent)
            {
                path.push(parent);
            }
            path.reverse();
            path
        }

        fn config(&self, member: CharacterId) -> &CompanionSoulConfig {
            &self
                .configs
                .iter()
                .find(|(id, _)| *id == member)
                .expect("member")
                .1
        }

        fn state(&self, end: Option<MessageId>, member: CharacterId) -> GroupCompanionMemberState {
            let path = end.map(|end| self.path(end)).unwrap_or_default();
            let mut on_path = self
                .rows
                .iter()
                .filter(|row| row.character_id == member && path.contains(&row.message_id))
                .collect::<Vec<_>>();
            on_path.sort_by_key(|row| {
                (
                    path.iter().position(|id| *id == row.message_id),
                    row.order(),
                )
            });
            group_member_state_from_rows(self.config(member), on_path)
        }

        fn message(
            &self,
            parent: Option<MessageId>,
            author: Option<CharacterId>,
            persona_id: Option<PersonaId>,
            addressed: &[CharacterId],
            label: &str,
        ) -> GroupLogMessage {
            let present = self.configs.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let path = parent.map(|parent| self.path(parent)).unwrap_or_default();
            GroupLogMessage {
                message_id: MessageId::new(),
                author,
                persona_id,
                addressed: addressed.to_vec(),
                replying_to: author.and_then(|speaker| {
                    group_reply_counterpart(
                        speaker,
                        addressed,
                        false,
                        &present,
                        path.iter().rev().map(|id| self.authors.get(id).copied()),
                    )
                }),
                present,
                fired: fired(label),
                paused: self.paused,
                at: TimestampMillis::new(
                    1_000 * (1 + i64::try_from(self.nodes.len()).expect("len")),
                ),
            }
        }

        fn say(
            &mut self,
            parent: Option<MessageId>,
            author: Option<CharacterId>,
            persona_id: Option<PersonaId>,
            addressed: &[CharacterId],
            label: &str,
        ) -> MessageId {
            let message = self.message(parent, author, persona_id, addressed, label);
            let mut states = self
                .configs
                .iter()
                .map(|(id, _)| (*id, self.state(parent, *id)))
                .collect();
            let members = self
                .configs
                .iter()
                .map(|(character_id, config)| GroupCompanionMember {
                    character_id: *character_id,
                    config,
                })
                .collect::<Vec<_>>();
            self.rows
                .extend(log_group_message(&members, &mut states, &message, NOW));
            self.nodes.push(GroupLogNode {
                message_id: message.message_id,
                parent,
                deleted: false,
            });
            if let Some(author) = author {
                self.authors.insert(message.message_id, author);
            }
            message.message_id
        }

        /// Calculates everything from `from` on again, as a writer does after a change there.
        fn settle_from(&mut self, from: MessageId) {
            let mut below = vec![from];
            let mut nodes = Vec::new();
            for node in &self.nodes {
                if node.message_id == from || node.parent.is_some_and(|id| below.contains(&id)) {
                    below.push(node.message_id);
                    nodes.push(*node);
                }
            }
            let parent = nodes[0].parent;
            for (member, config) in self.configs.clone() {
                let before = self.state(parent, member);
                let (mut rows, rest) = std::mem::take(&mut self.rows)
                    .into_iter()
                    .partition::<Vec<_>, _>(|row| {
                        row.character_id == member && below.contains(&row.message_id)
                    });
                settle_group_member_rows(&config, &before, &nodes, &mut rows);
                self.rows = rest;
                self.rows.extend(rows);
            }
        }

        fn sorted(&self) -> Vec<GroupLogRow> {
            let mut rows = self.rows.clone();
            rows.sort_by_key(|row| {
                (
                    self.nodes
                        .iter()
                        .position(|node| node.message_id == row.message_id),
                    row.character_id,
                    row.order(),
                )
            });
            rows
        }

        // Parked: social events are not booked for now; roleplay and memories carry what happens between members.
        #[cfg(any())]
        fn social(
            &mut self,
            end: MessageId,
            events: &[GroupSocialEvent],
            chat_persona: Option<PersonaId>,
        ) -> GroupSocialRows {
            let path = self.path(end);
            let (audience, _) = group_log_audience(
                &path,
                &self.authors,
                self.rows.iter().filter_map(GroupHearingMark::of_row),
            );
            let members = self.configs.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let outcome = group_social_rows(
                &members,
                &path,
                &self.authors,
                &audience,
                &self.rows,
                chat_persona,
                events,
                &catalog(),
                Some(DynamicMemoryRunId::new()),
                NOW,
            );
            self.rows.extend(outcome.rows.clone());
            for event in &outcome.applied {
                self.settle_from(event.source_message_id);
            }
            outcome
        }
    }

    // Parked: social events are not booked for now; roleplay and memories carry what happens between members.
    #[cfg(any())]
    fn event(
        kind: &str,
        from: Option<CharacterId>,
        to: CharacterId,
        source_message_id: MessageId,
    ) -> GroupSocialEvent {
        GroupSocialEvent {
            kind: kind.into(),
            from,
            to,
            source_message_id,
        }
    }

    #[test]
    fn a_paused_chat_logs_its_messages_and_moves_nothing_also_when_calculated_again() {
        let [a, b] = [(); 2].map(|()| CharacterId::new());
        let mut chat = Chat::new(&[a, b]);
        let first = chat.say(None, Some(a), None, &[], "joy");
        let before = [a, b].map(|member| chat.state(Some(first), member));
        chat.paused = true;
        let quarrel = chat.say(Some(first), None, None, &[a], "anger");
        let answer = chat.say(Some(quarrel), Some(a), None, &[], "anger");
        chat.paused = false;
        let check = |chat: &Chat| {
            for (member, before) in [a, b].into_iter().zip(&before) {
                assert_eq!(&chat.state(Some(answer), member), before);
            }
            assert_eq!(
                chat.rows
                    .iter()
                    .filter(|row| row.message_id == answer)
                    .count(),
                2
            );
        };
        check(&chat);
        chat.settle_from(quarrel);
        check(&chat);
        let after = chat.say(Some(answer), Some(a), None, &[], "anger");
        assert!(chat.state(Some(after), a) != before[0]);
    }

    #[test]
    fn a_message_gives_every_present_member_exactly_one_row_and_moves_the_speaker_too() {
        let [a, b, c] = [(); 3].map(|()| CharacterId::new());
        let mut chat = Chat::new(&[a, b, c]);
        let first = chat.say(None, None, None, &[a, b, c], "joy");
        let before = [a, b, c].map(|member| chat.state(Some(first), member));
        let second = chat.say(Some(first), Some(a), None, &[b], "anger");
        let rows = chat
            .rows
            .iter()
            .filter(|row| row.message_id == second)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        let [own, heard, seen] = [a, b, c].map(|member| {
            *rows
                .iter()
                .find(|row| row.character_id == member)
                .expect("row")
        });
        assert_eq!(
            (own.actor, own.counterpart),
            (EffectActor::Companion, Some(b))
        );
        assert_eq!(
            (heard.actor, heard.counterpart),
            (EffectActor::Member, Some(a))
        );
        assert_eq!(
            (seen.actor, seen.counterpart),
            (EffectActor::Member, Some(a))
        );
        for (row, before) in [own, heard, seen].into_iter().zip(&before) {
            assert_eq!(row.ordinal, 0);
            assert_eq!(row.pre_state.emotional_state, before.emotional_state);
            validate_runtime_state(&row.calculated_state).expect("valid state");
        }
        // Feelings belong to the one who speaks; a message of someone else moves none.
        assert!(own.calculated_state.emotional_state.levels.anger > 0.0);
        for row in [heard, seen] {
            assert_eq!(row.calculated_state, row.pre_state);
        }
        // Between members no relationship is booked while that is parked.
        for row in [own, heard, seen] {
            assert_eq!(row.draft.relationship_delta, RelationshipDelta::default());
            assert!(!row.event.relationship);
        }
        for member in [a, b, c] {
            assert!(
                chat.state(Some(second), member)
                    .member_relationships
                    .is_empty()
            );
        }
        // The persona's message moved every addressed member's relationship to it and no feeling.
        let greeted = chat
            .rows
            .iter()
            .find(|row| row.message_id == first && row.character_id == a)
            .expect("row");
        assert!(greeted.draft.relationship_delta.closeness > 0.0);
        assert_eq!(
            greeted.calculated_state.emotional_state.levels,
            greeted.pre_state.emotional_state.levels
        );
        for row in &chat.rows {
            let json = serde_json::to_string(&row.event).expect("json");
            assert_eq!(GroupLogEvent::from_json(&json).expect("event"), row.event);
        }
        assert!(
            GroupLogEvent::from_json(
                r#"{"version":2,"kind":{"kind":"carry"},"relationship":true}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_reply_is_about_the_one_it_addresses_else_about_the_last_other_speaker() {
        let [a, b, c] = [(); 3].map(|()| CharacterId::new());
        let present = [a, b, c];
        let earlier = [Some(a), Some(c), None];
        assert_eq!(
            group_reply_counterpart(a, &[b], false, &present, earlier),
            Some(b)
        );
        assert_eq!(
            group_reply_counterpart(a, &[b, c], false, &present, earlier),
            Some(c)
        );
        assert_eq!(
            group_reply_counterpart(a, &[], false, &present, earlier),
            Some(c)
        );
        assert_eq!(
            group_reply_counterpart(a, &[a], false, &present, earlier),
            Some(c)
        );
        assert_eq!(
            group_reply_counterpart(a, &[b], false, &[a, c], earlier),
            Some(c)
        );
        assert_eq!(
            group_reply_counterpart(a, &[], false, &present, [None, Some(b)]),
            None
        );
        assert_eq!(group_reply_counterpart(a, &[], false, &present, []), None);
        assert_eq!(
            group_reply_counterpart(a, &[], true, &present, earlier),
            None
        );
        assert_eq!(
            group_reply_counterpart(a, &[a], true, &present, earlier),
            None
        );
        assert_eq!(
            group_reply_counterpart(a, &[b], true, &present, earlier),
            Some(c)
        );
    }

    fn two_branches() -> (Chat, [CharacterId; 3], [MessageId; 6]) {
        let [a, b, c] = [(); 3].map(|()| CharacterId::new());
        let (one, two) = (Some(PersonaId::new()), Some(PersonaId::new()));
        let mut chat = Chat::new(&[a, b, c]);
        let m1 = chat.say(None, None, one, &[a, b, c], "anger");
        let m2 = chat.say(Some(m1), Some(a), one, &[], "annoyance");
        let m3 = chat.say(Some(m2), None, two, &[a], "love");
        let m4 = chat.say(Some(m3), Some(b), two, &[a], "caring");
        let s3 = chat.say(Some(m2), Some(c), one, &[a, b], "disgust");
        let s4 = chat.say(Some(s3), None, None, &[b], "sadness");
        (chat, [a, b, c], [m1, m2, m3, m4, s3, s4])
    }

    #[test]
    fn calculating_again_equals_calculating_directly_on_every_branch() {
        let (mut chat, _, messages) = two_branches();
        let direct = chat.sorted();
        for message in messages {
            chat.settle_from(message);
            assert_eq!(chat.sorted(), direct);
        }
    }

    // Parked: social events are not booked for now; roleplay and memories carry what happens between members.
    #[cfg(any())]
    #[test]
    fn an_event_acts_from_its_message_on_and_leaves_nothing_behind_when_removed() {
        let (mut chat, [a, b, c], [m1, m2, _, m4, _, s4]) = two_branches();
        let start = chat.sorted();
        let outcome = chat.social(
            m4,
            &[
                event("apology", None, a, m1),
                event("apology", None, a, m1),
                event("betrayal", Some(b), a, m2),
            ],
            None,
        );
        assert_eq!(outcome.applied.len(), 2);
        assert_eq!(outcome.dropped[0].1, GroupSocialDropReason::AlreadyApplied);
        // The event belongs to the persona of its message, not to the one of the chat now.
        let apology = &outcome.rows[0];
        assert_eq!(apology.persona_id, start[0].persona_id);
        assert!(apology.persona_id.is_some());
        assert_ne!(chat.sorted(), start);
        for (end, member) in [(m4, a), (s4, a), (m4, c), (s4, c)] {
            let old = Chat {
                rows: start.clone(),
                ..Chat::new(&[a, b, c])
            };
            let old = Chat {
                nodes: chat.nodes.clone(),
                authors: chat.authors.clone(),
                ..old
            };
            assert_ne!(chat.state(Some(end), member), old.state(Some(end), member));
        }
        for row in &chat.rows {
            validate_runtime_state(&row.calculated_state).expect("a state within its bounds");
        }
        let counts = |rows: &[GroupLogRow]| {
            rows.iter()
                .filter(|row| row.source == EffectSource::Turn)
                .map(|row| row.calculated_state.relationship_state.interaction_count)
                .collect::<Vec<_>>()
        };
        assert_eq!(counts(&chat.sorted()), counts(&start));
        chat.rows.retain(|row| row.source != EffectSource::Social);
        chat.settle_from(m1);
        assert_eq!(chat.sorted(), start);
    }

    #[test]
    fn the_message_replaced_again_and_again_never_stacks() {
        let (mut chat, [a, b, _], [_, _, m3, m4, ..]) = two_branches();
        let start = chat.sorted();
        let original = chat
            .rows
            .iter()
            .find(|row| row.message_id == m3)
            .expect("row")
            .clone();
        for label in ["anger", "grief", "love"] {
            let mut again = chat.message(
                chat.nodes[1].message_id.into(),
                None,
                original.persona_id,
                &[a],
                label,
            );
            again.message_id = m3;
            again.at = original.calculated_state.updated_at;
            chat.rows
                .retain(|row| row.message_id != m3 || row.source != EffectSource::Turn);
            chat.rows.extend(group_message_rows(&again, NOW));
            chat.settle_from(m3);
            assert_eq!(chat.sorted() == start, label == "love");
            assert_eq!(chat.rows.len(), start.len());
        }
        assert_eq!(chat.state(Some(m4), b), {
            chat.rows = start;
            chat.state(Some(m4), b)
        });
    }

    #[test]
    fn personas_have_their_own_relationship_and_share_the_mood() {
        let a = CharacterId::new();
        let other = Some(PersonaId::new());
        let mut chat = Chat::new(&[a]);
        let m1 = chat.say(None, None, None, &[a], "anger");
        let m2 = chat.say(Some(m1), None, other, &[a], "love");
        let state = chat.state(Some(m2), a);
        assert_eq!(state.persona_relationships.len(), 2);
        assert_eq!(
            state.persona_relationships[0],
            chat.state(Some(m1), a).persona_relationships[0]
        );
        let row = chat
            .rows
            .iter()
            .find(|row| row.message_id == m2)
            .expect("row");
        assert_eq!(
            row.pre_state.relationship_state,
            initial_group_relationship(chat.config(a))
        );
        assert_eq!(
            row.pre_state.emotional_state,
            chat.state(Some(m1), a).emotional_state
        );
        assert_eq!(
            chat.state(None, a),
            initial_group_member_state(chat.config(a))
        );
    }

    #[test]
    fn audience_corrections_move_no_state() {
        let (mut chat, [a, b, _], [m1, m2, m3, m4, ..]) = two_branches();
        let states = [a, b].map(|member| chat.state(Some(m4), member));
        for (message, member, change) in [
            (m2, b, GroupAudienceChange::LeftAudience),
            (m3, b, GroupAudienceChange::Overheard),
        ] {
            chat.rows.push(group_audience_row(
                message,
                chat.authors.get(&message).copied(),
                member,
                None,
                change,
                true,
                None,
                NOW,
            ));
        }
        let turns = |chat: &Chat| {
            let mut rows = chat.sorted();
            rows.retain(GroupLogRow::counts);
            rows
        };
        let before = turns(&chat);
        chat.settle_from(m1);
        assert_eq!(turns(&chat), before);
        assert_eq!([a, b].map(|member| chat.state(Some(m4), member)), states);
        let path = chat.path(m4);
        let (audience, away) = group_log_audience(
            &path,
            &chat.authors,
            chat.rows.iter().filter_map(GroupHearingMark::of_row),
        );
        assert!(
            audience[&m1].contains(&b) && !audience[&m2].contains(&b) && audience[&m3].contains(&b)
        );
        // Speaking brings the member back.
        assert!(audience[&m4].contains(&b) && away.is_empty());
    }

    #[test]
    fn migrated_rows_keep_their_outcome_and_come_back_exactly() {
        let (mut chat, [a, b, _], [m1, m2, _, m4, ..]) = two_branches();
        for row in &mut chat.rows {
            row.event.input = None;
            // An outcome the stored delta does not explain.
            let levels = &mut row.calculated_state.emotional_state.levels;
            levels.fear = (levels.fear + 7.0).min(100.0);
        }
        let mut states: HashMap<(Option<MessageId>, CharacterId), GroupCompanionMemberState> =
            HashMap::new();
        for row in chat.sorted() {
            let parent = chat
                .nodes
                .iter()
                .find(|node| node.message_id == row.message_id)
                .expect("node")
                .parent;
            let start = states
                .get(&(parent, row.character_id))
                .cloned()
                .unwrap_or_else(|| initial_group_member_state(chat.config(row.character_id)));
            let pre = group_member_runtime_state(
                &start,
                row.counterpart,
                row.persona_id,
                chat.config(row.character_id),
            );
            let stored = chat
                .rows
                .iter_mut()
                .find(|other| {
                    other.message_id == row.message_id && other.character_id == row.character_id
                })
                .expect("row");
            stored.pre_state = pre;
            let mut after = start;
            advance_group_member_state(&mut after, stored);
            states.insert((Some(row.message_id), row.character_id), after);
        }
        let start = chat.sorted();
        chat.settle_from(m1);
        assert_eq!(chat.sorted(), start);

        // A changed start moves a migrated row by what its stored delta still makes out, and back.
        let kept = chat.rows.clone();
        let first = chat
            .rows
            .iter_mut()
            .find(|row| row.message_id == m1 && row.character_id == a)
            .expect("row");
        first.calculated_state.relationship_state.trust -= 0.2;
        chat.settle_from(m2);
        let moved = chat.state(Some(m4), a);
        assert!(chat.rows.iter().any(|row| row.event.recorded.is_some()));
        for row in &chat.rows {
            validate_runtime_state(&row.calculated_state).expect("a state within its bounds");
        }
        chat.rows
            .iter_mut()
            .find(|row| row.message_id == m1 && row.character_id == a)
            .expect("row")
            .calculated_state = kept
            .iter()
            .find(|row| row.message_id == m1 && row.character_id == a)
            .expect("row")
            .calculated_state
            .clone();
        chat.settle_from(m2);
        assert_ne!(moved, chat.state(Some(m4), a));
        assert_eq!(chat.sorted(), start);
        let _ = b;
    }

    #[test]
    fn a_deleted_message_is_passed_over() {
        let a = CharacterId::new();
        let mut chat = Chat::new(&[a]);
        let m1 = chat.say(None, None, None, &[a], "joy");
        let m2 = chat.say(Some(m1), None, None, &[a], "anger");
        let m3 = chat.say(Some(m2), None, None, &[a], "love");
        chat.nodes[1].deleted = true;
        let deleted = chat.rows[1].clone();
        chat.settle_from(m2);
        let row = chat
            .rows
            .iter()
            .find(|row| row.message_id == m3)
            .expect("row");
        assert_eq!(
            row.pre_state.emotional_state,
            chat.state(Some(m1), a).emotional_state
        );
        assert!(chat.rows.contains(&deleted));
    }

    /// In a quarrel among three members a member's feelings move exactly as in a 1:1 chat with the same own messages, and rest again afterwards.
    #[test]
    fn a_quarrel_heats_a_member_like_a_direct_chat_and_settles_again() {
        let members = [(); 3].map(|()| CharacterId::new());
        let a = members[0];
        let mut chat = Chat::new(&members);
        let config = chat.config(a).clone();
        let mut direct = initial_runtime_state(&config.relationship_defaults);
        let mut end = None;
        let mut turn = |chat: &mut Chat, end: &mut Option<MessageId>, index: usize, label: &str| {
            let previous = members[(index + 2) % 3];
            let addressed = if index == 0 { vec![] } else { vec![previous] };
            *end = Some(chat.say(*end, Some(members[index % 3]), None, &addressed, label));
            if index.is_multiple_of(3) {
                direct = apply_turn(
                    &direct,
                    &config.soul.regulation_style,
                    &config.relationship_defaults,
                    &CompanionTurnInput {
                        fired: fired(label),
                        author: MessageAuthor::Companion,
                        now: TimestampMillis::new(1_000),
                    },
                )
                .current;
            }
            let group = chat.state(*end, a);
            assert_eq!(group.emotional_state.levels, direct.emotional_state.levels);
            assert!(group.member_relationships.is_empty());
            group
        };
        let mut heated = initial_group_member_state(&config);
        for index in 0..24 {
            let next = turn(&mut chat, &mut end, index, "anger");
            assert!(next.emotional_state.levels.anger >= heated.emotional_state.levels.anger);
            heated = next;
        }
        assert_eq!(heated.emotional_state.levels.anger, 100.0);
        let mut index = 24;
        loop {
            let state = turn(&mut chat, &mut end, index, "neutral");
            index += 1;
            if state.emotional_state.levels == crate::FeelingLevels::default() {
                break;
            }
            assert!(index < 400, "the quarrel never settles");
        }
    }
}
