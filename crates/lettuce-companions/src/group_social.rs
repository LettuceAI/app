use lettuce_types::{CharacterId, MessageId};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupSocialEvent {
    pub kind: String,
    /// `None` when the actor is the user's persona.
    pub from: Option<CharacterId>,
    pub to: CharacterId,
    pub source_message_id: MessageId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSocialDropReason {
    UnknownKind,
    UnknownMember,
    SelfTarget,
    NotOnPath,
    TargetNotPresent,
    AlreadyApplied,
}

// Parked: social events are not booked for now; roleplay and memories carry what happens between members.
#[cfg(any())]
mod parked {
    use std::collections::{BTreeMap, BTreeSet, HashSet};

    use lettuce_types::{CharacterId, MessageId};
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::{EmotionVector, RelationshipDelta};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct GroupSocialEventKind {
        pub kind: String,
        pub emotion: EmotionVector,
        pub relationship: RelationshipDelta,
        pub witness_emotion: Option<EmotionVector>,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct GroupSocialEventCatalog {
        kinds: BTreeMap<String, GroupSocialEventKind>,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum GroupSocialCatalogError {
        #[error("invalid social event catalog JSON: {0}")]
        Json(#[from] serde_json::Error),
        #[error("unsupported social event catalog version {0}")]
        UnsupportedVersion(u32),
        #[error("duplicate social event kind {0}")]
        DuplicateKind(String),
        #[error("social event kind {kind} has an invalid {field} value")]
        InvalidValue { kind: String, field: &'static str },
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GroupSocialEventCatalogResource {
        version: u32,
        kinds: Vec<GroupSocialEventKind>,
    }

    impl GroupSocialEventCatalog {
        /// Parses and validates the bundled catalog: version 1, unique kinds, every value finite and within [-1, 1].
        pub fn from_json(source: &str) -> Result<Self, GroupSocialCatalogError> {
            let resource: GroupSocialEventCatalogResource = serde_json::from_str(source)?;
            if resource.version != 1 {
                return Err(GroupSocialCatalogError::UnsupportedVersion(
                    resource.version,
                ));
            }
            let mut kinds = BTreeMap::new();
            for kind in resource.kinds {
                validate_social_event_kind(&kind)?;
                let name = kind.kind.clone();
                if kinds.insert(name.clone(), kind).is_some() {
                    return Err(GroupSocialCatalogError::DuplicateKind(name));
                }
            }
            Ok(Self { kinds })
        }

        pub fn kind(&self, kind: &str) -> Option<&GroupSocialEventKind> {
            self.kinds.get(kind)
        }
    }

    /// The events that count, in the order they take effect, and why the others do not.
    pub(crate) fn accept_social_events<'a>(
        member_ids: &HashSet<CharacterId>,
        path: &[MessageId],
        audience: &BTreeMap<MessageId, BTreeSet<CharacterId>>,
        already_applied: &BTreeSet<GroupSocialEvent>,
        events: &'a [GroupSocialEvent],
        catalog: &'a GroupSocialEventCatalog,
    ) -> (
        Vec<(usize, usize, &'a GroupSocialEvent, &'a GroupSocialEventKind)>,
        Vec<(GroupSocialEvent, GroupSocialDropReason)>,
    ) {
        let path_position: BTreeMap<MessageId, usize> = path
            .iter()
            .enumerate()
            .map(|(position, message_id)| (*message_id, position))
            .collect();

        let mut dropped = Vec::new();
        let mut accepted = Vec::new();
        let mut seen = HashSet::new();
        for (index, event) in events.iter().enumerate() {
            let Some(kind) = catalog.kind(&event.kind) else {
                dropped.push((event.clone(), GroupSocialDropReason::UnknownKind));
                continue;
            };
            if !member_ids.contains(&event.to)
                || event.from.is_some_and(|from| !member_ids.contains(&from))
            {
                dropped.push((event.clone(), GroupSocialDropReason::UnknownMember));
                continue;
            }
            if event.from == Some(event.to) {
                dropped.push((event.clone(), GroupSocialDropReason::SelfTarget));
                continue;
            }
            let Some(position) = path_position.get(&event.source_message_id).copied() else {
                dropped.push((event.clone(), GroupSocialDropReason::NotOnPath));
                continue;
            };
            if !audience
                .get(&event.source_message_id)
                .is_some_and(|members| members.contains(&event.to))
            {
                dropped.push((event.clone(), GroupSocialDropReason::TargetNotPresent));
                continue;
            }
            if already_applied.contains(event) || !seen.insert(event.clone()) {
                dropped.push((event.clone(), GroupSocialDropReason::AlreadyApplied));
                continue;
            }
            accepted.push((position, index, event, kind));
        }
        accepted.sort_by_key(|(position, index, _, _)| (*position, *index));
        (accepted, dropped)
    }

    fn validate_social_event_kind(
        kind: &GroupSocialEventKind,
    ) -> Result<(), GroupSocialCatalogError> {
        if !emotion_in_range(&kind.emotion) {
            return Err(GroupSocialCatalogError::InvalidValue {
                kind: kind.kind.clone(),
                field: "emotion",
            });
        }
        if !relationship_in_range(&kind.relationship) {
            return Err(GroupSocialCatalogError::InvalidValue {
                kind: kind.kind.clone(),
                field: "relationship",
            });
        }
        if kind
            .witness_emotion
            .as_ref()
            .is_some_and(|emotion| !emotion_in_range(emotion))
        {
            return Err(GroupSocialCatalogError::InvalidValue {
                kind: kind.kind.clone(),
                field: "witness_emotion",
            });
        }
        Ok(())
    }

    fn emotion_in_range(emotion: &EmotionVector) -> bool {
        [
            emotion.warmth,
            emotion.trust,
            emotion.calm,
            emotion.vulnerability,
            emotion.longing,
            emotion.hurt,
            emotion.tension,
            emotion.irritation,
            emotion.affection_intensity,
            emotion.reassurance_need,
        ]
        .into_iter()
        .all(signed)
    }

    fn relationship_in_range(relationship: &RelationshipDelta) -> bool {
        [
            relationship.closeness,
            relationship.trust,
            relationship.affection,
            relationship.tension,
            relationship.stability,
        ]
        .into_iter()
        .all(signed)
    }

    fn signed(value: f64) -> bool {
        value.is_finite() && (-1.0..=1.0).contains(&value)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn catalog() -> GroupSocialEventCatalog {
            GroupSocialEventCatalog::from_json(
            r#"{
                "version": 1,
                "kinds": [
                    {
                        "kind": "apology",
                        "emotion": { "warmth": 0.1, "hurt": -0.1, "tension": -0.1 },
                        "relationship": { "closeness": 0.06, "trust": 0.1, "affection": 0.05, "tension": -0.1, "stability": 0.05 },
                        "witness_emotion": { "warmth": 0.05, "tension": -0.05 }
                    },
                    {
                        "kind": "support",
                        "emotion": { "warmth": 0.1, "hurt": -0.06, "tension": -0.06 },
                        "relationship": { "closeness": 0.05, "trust": 0.07, "affection": 0.06, "tension": -0.07, "stability": 0.04 },
                        "witness_emotion": { "warmth": 0.04 }
                    },
                    {
                        "kind": "teasing",
                        "emotion": { "warmth": 0.05, "tension": 0.02 },
                        "relationship": { "closeness": 0.03, "trust": 0.01, "affection": 0.04, "tension": 0.02, "stability": 0.01 }
                    }
                ]
            }"#,
        )
        .expect("catalog")
        }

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
        fn each_drop_reason_is_reported_and_duplicates_count_once() {
            let [ada, bea, absent, stranger] = [(); 4].map(|()| CharacterId::new());
            let path = [MessageId::new(), MessageId::new()];
            let members = HashSet::from([ada, bea, absent]);
            let audience = BTreeMap::from(path.map(|id| (id, BTreeSet::from([ada, bea]))));
            let known = event("apology", Some(bea), ada, path[0]);
            let late = event("support", Some(bea), ada, path[1]);
            let early = event("support", None, ada, path[0]);
            let events = [
                event("unknown", Some(bea), ada, path[0]),
                event("apology", Some(stranger), ada, path[0]),
                event("apology", Some(ada), ada, path[0]),
                event("apology", Some(bea), ada, MessageId::new()),
                event("apology", Some(bea), absent, path[0]),
                known.clone(),
                late.clone(),
                late.clone(),
                early.clone(),
            ];
            let catalog = catalog();
            let (accepted, dropped) = accept_social_events(
                &members,
                &path,
                &audience,
                &BTreeSet::from([known]),
                &events,
                &catalog,
            );
            assert_eq!(
                accepted
                    .iter()
                    .map(|(_, _, event, _)| (*event).clone())
                    .collect::<Vec<_>>(),
                [early, late]
            );
            assert_eq!(
                dropped
                    .iter()
                    .map(|(_, reason)| *reason)
                    .collect::<Vec<_>>(),
                [
                    GroupSocialDropReason::UnknownKind,
                    GroupSocialDropReason::UnknownMember,
                    GroupSocialDropReason::SelfTarget,
                    GroupSocialDropReason::NotOnPath,
                    GroupSocialDropReason::TargetNotPresent,
                    GroupSocialDropReason::AlreadyApplied,
                    GroupSocialDropReason::AlreadyApplied,
                ]
            );
        }

        #[test]
        fn catalog_rejects_unknown_fields_duplicate_kinds_and_invalid_values() {
            let unknown_field = r#"{
            "version": 1,
            "kinds": [{
                "kind": "apology",
                "emotion": {},
                "relationship": { "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0 },
                "extra": 1.0
            }]
        }"#;
            assert!(GroupSocialEventCatalog::from_json(unknown_field).is_err());

            let duplicate = r#"{
            "version": 1,
            "kinds": [
                { "kind": "apology", "emotion": {}, "relationship": { "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0 } },
                { "kind": "apology", "emotion": {}, "relationship": { "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0 } }
            ]
        }"#;
            assert!(matches!(
                GroupSocialEventCatalog::from_json(duplicate),
                Err(GroupSocialCatalogError::DuplicateKind(kind)) if kind == "apology"
            ));

            let non_finite = r#"{
            "version": 1,
            "kinds": [{
                "kind": "apology",
                "emotion": { "warmth": 1e400 },
                "relationship": { "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0 }
            }]
        }"#;
            assert!(GroupSocialEventCatalog::from_json(non_finite).is_err());

            let out_of_range = r#"{
            "version": 1,
            "kinds": [{
                "kind": "apology",
                "emotion": { "warmth": 1.5 },
                "relationship": { "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0 }
            }]
        }"#;
            assert!(matches!(
                GroupSocialEventCatalog::from_json(out_of_range),
                Err(GroupSocialCatalogError::InvalidValue {
                    field: "emotion",
                    ..
                })
            ));
        }
    }
}
