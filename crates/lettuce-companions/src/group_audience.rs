use std::collections::{BTreeMap, BTreeSet};

use lettuce_types::{CharacterId, MessageId};

use crate::{EffectSource, GroupAudienceChange, GroupLogEventKind, GroupLogRow};

/// Who heard what on the visible path of a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupBranchAudience {
    /// The visible messages of the branch, oldest first.
    pub path: Vec<MessageId>,
    pub authors: BTreeMap<MessageId, CharacterId>,
    pub audience: BTreeMap<MessageId, BTreeSet<CharacterId>>,
    /// Members away after the last message.
    pub away: BTreeSet<CharacterId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMessageAudienceMember {
    pub character_id: CharacterId,
    pub heard: bool,
    pub away_after: bool,
}

/// What one log row says about who heard its message; `None` is the turn row itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupHearingMark {
    pub message_id: MessageId,
    pub character_id: CharacterId,
    pub ordinal: u32,
    pub change: Option<GroupAudienceChange>,
}

impl GroupHearingMark {
    #[must_use]
    pub fn of_row(row: &GroupLogRow) -> Option<Self> {
        let change = match (&row.event.kind, row.source) {
            (GroupLogEventKind::Audience { change, .. }, _) => Some(*change),
            (_, EffectSource::Turn) => None,
            _ => return None,
        };
        Some(Self {
            message_id: row.message_id,
            character_id: row.character_id,
            ordinal: row.ordinal,
            change,
        })
    }
}

/// Who heard each message of `path` by its log rows, and who is away after the last one.
///
/// A member heard a message when it has a turn row there and is not away. The correction with the
/// highest ordinal changes that: `LeftAudience` makes the member away from that message on and
/// `JoinedAudience` ends it; `Unheard` and `Overheard` change only that message. The message's
/// author always heard it and is no longer away.
#[must_use]
pub fn group_log_audience(
    path: &[MessageId],
    authors: &BTreeMap<MessageId, CharacterId>,
    hearing: impl IntoIterator<Item = GroupHearingMark>,
) -> (
    BTreeMap<MessageId, BTreeSet<CharacterId>>,
    BTreeSet<CharacterId>,
) {
    let mut marks = Marks::new();
    for entry in hearing {
        let mark = marks
            .entry(entry.message_id)
            .or_default()
            .entry(entry.character_id)
            .or_default();
        match entry.change {
            Some(change) => {
                if mark
                    .change
                    .is_none_or(|(ordinal, _)| ordinal < entry.ordinal)
                {
                    mark.change = Some((entry.ordinal, change));
                }
            }
            None => mark.present = true,
        }
    }
    walk(path, authors, &marks)
}

/// What is stored about a member's hearing of one message.
#[derive(Default)]
struct Mark {
    present: bool,
    change: Option<(u32, GroupAudienceChange)>,
}

type Marks = BTreeMap<MessageId, BTreeMap<CharacterId, Mark>>;

fn walk(
    path: &[MessageId],
    authors: &BTreeMap<MessageId, CharacterId>,
    by_message: &Marks,
) -> (
    BTreeMap<MessageId, BTreeSet<CharacterId>>,
    BTreeSet<CharacterId>,
) {
    let empty = BTreeMap::new();
    let mut audience_by_message = BTreeMap::new();
    let mut away = BTreeSet::new();
    for message_id in path {
        let author = authors.get(message_id).copied();
        let at_message = by_message.get(message_id).unwrap_or(&empty);
        let mut members = at_message.keys().copied().collect::<BTreeSet<_>>();
        members.extend(away.iter().copied());
        if let Some(author) = author {
            members.insert(author);
            away.remove(&author);
        }
        let mut audience = BTreeSet::new();
        for member in members {
            if Some(member) == author {
                away.remove(&member);
                audience.insert(member);
                continue;
            }
            let mark = at_message.get(&member);
            let mut heard = mark.is_some_and(|mark| mark.present) && !away.contains(&member);
            if let Some((_, change)) = mark.and_then(|mark| mark.change) {
                match change {
                    GroupAudienceChange::Unheard => heard = false,
                    GroupAudienceChange::Overheard => heard = true,
                    GroupAudienceChange::LeftAudience => {
                        heard = false;
                        away.insert(member);
                    }
                    GroupAudienceChange::JoinedAudience => {
                        heard = true;
                        away.remove(&member);
                    }
                }
            }
            if heard {
                audience.insert(member);
            }
        }
        audience_by_message.insert(*message_id, audience);
    }
    (audience_by_message, away)
}

#[cfg(test)]
mod tests {
    use super::*;
    use GroupAudienceChange::{JoinedAudience, LeftAudience, Overheard, Unheard};

    type Heard = (
        BTreeMap<MessageId, BTreeSet<CharacterId>>,
        BTreeSet<CharacterId>,
    );

    fn heard(
        path: &[MessageId],
        authors: &[(MessageId, CharacterId)],
        marks: &[(MessageId, CharacterId, Option<GroupAudienceChange>)],
    ) -> Heard {
        let marks = marks
            .iter()
            .zip(0..)
            .map(
                |((message_id, character_id, change), ordinal)| GroupHearingMark {
                    message_id: *message_id,
                    character_id: *character_id,
                    ordinal,
                    change: *change,
                },
            );
        group_log_audience(path, &authors.iter().copied().collect(), marks)
    }

    #[test]
    fn left_audience_hides_later_messages_until_the_member_speaks() {
        let path = [(); 3].map(|()| MessageId::new());
        let (left, other) = (CharacterId::new(), CharacterId::new());
        let marks = [
            (path[0], left, None),
            (path[0], other, None),
            (path[1], left, None),
            (path[1], left, Some(LeftAudience)),
            (path[2], other, None),
        ];
        let (audience, away) = heard(&path, &[], &marks);
        assert!(audience[&path[0]].contains(&left));
        assert!(!audience[&path[1]].contains(&left));
        assert_eq!(audience[&path[2]], BTreeSet::from([other]));
        assert_eq!(away, BTreeSet::from([left]));

        let (audience, away) = heard(&path, &[(path[2], left)], &marks);
        assert!(audience[&path[2]].contains(&left));
        assert!(away.is_empty());
    }

    #[test]
    fn joined_audience_returns_a_member_without_speaking() {
        let path = [(); 3].map(|()| MessageId::new());
        let member = CharacterId::new();
        let (audience, away) = heard(
            &path,
            &[],
            &[
                (path[0], member, Some(LeftAudience)),
                (path[2], member, Some(JoinedAudience)),
            ],
        );
        assert_eq!(
            path.map(|id| audience[&id].contains(&member)),
            [false, false, true]
        );
        assert!(away.is_empty());
    }

    #[test]
    fn unheard_and_overheard_change_only_their_message() {
        let path = [(); 3].map(|()| MessageId::new());
        let member = CharacterId::new();
        let turns = path.map(|id| (id, member, None));
        let mut marks = turns.to_vec();
        marks.push((path[1], member, Some(Unheard)));
        let (audience, _) = heard(&path, &[], &marks);
        assert_eq!(
            path.map(|id| audience[&id].contains(&member)),
            [true, false, true]
        );

        let mut marks = turns.to_vec();
        marks.push((path[0], member, Some(LeftAudience)));
        marks.push((path[1], member, Some(Overheard)));
        let (audience, away) = heard(&path, &[], &marks);
        assert_eq!(
            path.map(|id| audience[&id].contains(&member)),
            [false, true, false]
        );
        assert!(away.contains(&member));
    }

    #[test]
    fn only_the_newest_correction_of_a_message_counts() {
        let path = [(); 2].map(|()| MessageId::new());
        let member = CharacterId::new();
        let mut marks = path.map(|id| (id, member, None)).to_vec();
        marks.push((path[0], member, Some(LeftAudience)));
        marks.push((path[0], member, Some(Unheard)));
        let (audience, away) = heard(&path, &[], &marks);
        assert_eq!(
            path.map(|id| audience[&id].contains(&member)),
            [false, true]
        );
        assert!(away.is_empty());
    }

    #[test]
    fn a_member_without_rows_is_never_in_the_audience() {
        let path = [(); 2].map(|()| MessageId::new());
        let other = CharacterId::new();
        let (audience, _) = heard(&path, &[], &[(path[0], other, None)]);
        assert_eq!(audience[&path[0]], BTreeSet::from([other]));
        assert!(audience[&path[1]].is_empty());
    }

    #[test]
    fn the_author_outranks_a_correction_at_the_same_message() {
        let path = [MessageId::new()];
        let member = CharacterId::new();
        let (audience, away) = heard(
            &path,
            &[(path[0], member)],
            &[(path[0], member, Some(LeftAudience))],
        );
        assert!(audience[&path[0]].contains(&member));
        assert!(away.is_empty());
    }
}
