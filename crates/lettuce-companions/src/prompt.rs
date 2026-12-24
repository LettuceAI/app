use lettuce_types::TimestampMillis;

use crate::{
    CompanionRuntimeState, CompanionSoulIdentity, ConflictBehavior, FeelingBucket, FeelingLevels,
    FeelingStrength, Openness, RelationshipAxis, SoulCategory, SoulState,
};

#[derive(Debug)]
pub struct CompanionPromptStateInput<'a> {
    pub soul: &'a CompanionSoulIdentity,
    pub soul_state: &'a SoulState,
    pub runtime_state: &'a CompanionRuntimeState,
    pub style_notes: &'a str,
    pub continuity_episode: u32,
    pub effective_at: TimestampMillis,
}

/// The value below which an axis leaves its neutral zone. Trust and
/// closeness keep a positive-skewed neutral zone; affection's is symmetric.
const fn neutral_floor(axis: RelationshipAxis) -> f64 {
    match axis {
        RelationshipAxis::Closeness | RelationshipAxis::Trust => -0.15,
        RelationshipAxis::Affection => -0.25,
    }
}

/// The seven-step band of a signed relationship axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipBand {
    Lowest,
    Lower,
    Low,
    Neutral,
    High,
    Higher,
    Highest,
}

impl RelationshipBand {
    #[must_use]
    pub fn of(axis: RelationshipAxis, value: f64) -> Self {
        if value < -0.75 {
            Self::Lowest
        } else if value < -0.5 {
            Self::Lower
        } else if value < neutral_floor(axis) {
            Self::Low
        } else if value <= 0.25 {
            Self::Neutral
        } else if value <= 0.5 {
            Self::High
        } else if value <= 0.75 {
            Self::Higher
        } else {
            Self::Highest
        }
    }
}

/// The five-step band of the unsigned tension axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TensionBand {
    Calm,
    MildFriction,
    Tense,
    Strained,
    BreakingPoint,
}

impl TensionBand {
    #[must_use]
    pub fn of(value: f64) -> Self {
        if value <= 0.15 {
            Self::Calm
        } else if value <= 0.40 {
            Self::MildFriction
        } else if value <= 0.65 {
            Self::Tense
        } else if value <= 0.85 {
            Self::Strained
        } else {
            Self::BreakingPoint
        }
    }
}

/// A relationship axis value together with the band it falls in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelationshipReading {
    pub band: RelationshipBand,
    pub value: f64,
}

impl RelationshipReading {
    #[must_use]
    pub fn of(axis: RelationshipAxis, value: f64) -> Self {
        Self {
            band: RelationshipBand::of(axis, value),
            value,
        }
    }
}

/// The tension value together with the band it falls in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TensionReading {
    pub band: TensionBand,
    pub value: f64,
}

impl TensionReading {
    #[must_use]
    pub fn of(value: f64) -> Self {
        Self {
            band: TensionBand::of(value),
            value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeelingReading {
    pub bucket: FeelingBucket,
    pub strength: FeelingStrength,
}

/// One durable Soul fact as the growth and consolidation prompts list it.
#[derive(Debug, Clone, PartialEq)]
pub struct SoulFactLine {
    pub id: String,
    pub category: SoulCategory,
    pub policy: crate::SoulFactPolicy,
    /// The fact's slot, or its category name when the slot is empty.
    pub slot: String,
    pub confidence: f64,
    pub weight: f64,
    pub locked: bool,
    pub value: String,
}

impl SoulFactLine {
    #[must_use]
    pub fn of(fact: &crate::SoulFact) -> Self {
        Self {
            id: fact.id.clone(),
            category: fact.category,
            policy: fact.policy,
            slot: if fact.slot.is_empty() {
                fact.category.as_str().to_owned()
            } else {
                fact.slot.clone()
            },
            confidence: fact.confidence,
            weight: fact.weight,
            locked: fact.locked,
            value: fact.value.trim().to_owned(),
        }
    }
}

const MAX_FEELING_DRIVERS: usize = 3;

/// Soul lines in the order the prompt lists them.
pub const SOUL_PROMPT_ORDER: [SoulCategory; 12] = [
    SoulCategory::Essence,
    SoulCategory::Traits,
    SoulCategory::Backstory,
    SoulCategory::Appearance,
    SoulCategory::Goals,
    SoulCategory::Likes,
    SoulCategory::Voice,
    SoulCategory::RelationalStyle,
    SoulCategory::Vulnerabilities,
    SoulCategory::Fears,
    SoulCategory::Habits,
    SoulCategory::Boundaries,
];

/// What the companion state block says, decided with fixed thresholds; the
/// application renders each part from the prompt catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionPromptState {
    pub interaction_count: u32,
    pub closeness: RelationshipReading,
    pub trust: RelationshipReading,
    pub affection: RelationshipReading,
    pub tension: TensionReading,
    /// The strongest feelings, at most three, strongest first.
    pub feelings: Vec<FeelingReading>,
    /// The other feelings that are at least slight.
    pub fainter_feelings: Vec<FeelingReading>,
    /// What the last own message lowered; these are named without a strength.
    pub fading_feelings: Vec<FeelingBucket>,
    pub continuity_episode: Option<u32>,
    pub soul: Vec<(SoulCategory, String)>,
    pub style_notes: Option<String>,
    pub conflict_behavior: ConflictBehavior,
    pub openness: Openness,
}

#[must_use]
pub fn prompt_state(input: &CompanionPromptStateInput<'_>) -> CompanionPromptState {
    let state = input.runtime_state;
    let regulation = &input.soul.regulation_style;
    let fading_feelings = state.emotional_state.fading.clone();
    let mut readings = feeling_readings(&state.emotional_state.levels, &fading_feelings);
    let fainter_feelings = readings.split_off(readings.len().min(MAX_FEELING_DRIVERS));
    let rel = &state.relationship_state;
    CompanionPromptState {
        interaction_count: rel.interaction_count,
        closeness: RelationshipReading::of(RelationshipAxis::Closeness, rel.closeness),
        trust: RelationshipReading::of(RelationshipAxis::Trust, rel.trust),
        affection: RelationshipReading::of(RelationshipAxis::Affection, rel.affection),
        tension: TensionReading::of(rel.tension),
        feelings: readings,
        fainter_feelings,
        fading_feelings,
        continuity_episode: (input.continuity_episode > 0).then_some(input.continuity_episode),
        soul: SOUL_PROMPT_ORDER
            .into_iter()
            .filter_map(|category| {
                let value = effective_soul_value(
                    soul_base(input.soul, category),
                    category,
                    input.soul_state,
                    input.effective_at,
                );
                let trimmed = value.trim();
                (!trimmed.is_empty()).then(|| (category, trimmed.to_owned()))
            })
            .collect(),
        style_notes: Some(input.style_notes.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        conflict_behavior: regulation.conflict_behavior,
        openness: regulation.openness,
    }
}

pub(crate) fn soul_base(soul: &CompanionSoulIdentity, category: SoulCategory) -> &str {
    match category {
        SoulCategory::Essence => &soul.essence,
        SoulCategory::Traits => &soul.traits,
        SoulCategory::Backstory => &soul.backstory,
        SoulCategory::Appearance => &soul.appearance,
        SoulCategory::Goals => &soul.goals,
        SoulCategory::Likes => &soul.likes,
        SoulCategory::Voice => &soul.voice,
        SoulCategory::RelationalStyle => &soul.relational_style,
        SoulCategory::Vulnerabilities => &soul.vulnerabilities,
        SoulCategory::Fears => &soul.fears,
        SoulCategory::Habits => &soul.habits,
        SoulCategory::Boundaries => &soul.boundaries,
    }
}

pub fn effective_soul_value(
    base: &str,
    category: SoulCategory,
    state: &SoulState,
    effective_at: TimestampMillis,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let trimmed = base.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    let mut entries = state
        .facts
        .iter()
        .filter(|entry| entry.category == category && entry.is_effective_at(effective_at))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        let left_score = left.weight.clamp(0.0, 1.0) * left.confidence.clamp(0.0, 1.0);
        let right_score = right.weight.clamp(0.0, 1.0) * right.confidence.clamp(0.0, 1.0);
        right_score.total_cmp(&left_score)
    });
    for entry in entries {
        let value = entry.value.trim();
        if !value.is_empty() {
            parts.push(value.to_string());
        }
    }
    parts.join(" ")
}

/// Every feeling that is at least slight, strongest first; a fading one only while it is still clear.
fn feeling_readings(levels: &FeelingLevels, fading: &[FeelingBucket]) -> Vec<FeelingReading> {
    let mut readings: Vec<(f64, FeelingReading)> = FeelingBucket::ALL
        .into_iter()
        .filter_map(|bucket| {
            let level = levels.level(bucket);
            FeelingStrength::of(level).map(|strength| (level, FeelingReading { bucket, strength }))
        })
        .filter(|(_, reading)| {
            reading.strength != FeelingStrength::Slight || !fading.contains(&reading.bucket)
        })
        .collect();
    readings.sort_by(|a, b| b.0.total_cmp(&a.0));
    readings.into_iter().map(|(_, reading)| reading).collect()
}

#[cfg(test)]
mod tests {
    use lettuce_types::Revision;

    use super::*;
    use crate::{
        CompanionSoulIdentity, RegulationStyle, RelationshipDefaults, SoulFact, SoulFactKind,
        SoulFactPolicy, initial_runtime_state,
    };

    fn state() -> CompanionRuntimeState {
        initial_runtime_state(&RelationshipDefaults::default())
    }

    fn soul_state(facts: Vec<SoulFact>) -> SoulState {
        SoulState {
            revision: Revision::INITIAL,
            facts,
        }
    }

    fn fact(id: &str, value: &str, weight: f64, confidence: f64) -> SoulFact {
        SoulFact {
            id: id.into(),
            category: SoulCategory::Likes,
            value: value.into(),
            kind: SoulFactKind::Add,
            policy: SoulFactPolicy::Adaptive,
            slot: id.into(),
            confidence,
            evidence_count: 1,
            weight,
            valid_from: TimestampMillis::new(10),
            valid_until: None,
            locked: false,
            source_memory_ids: Vec::new(),
            created_at: TimestampMillis::new(10),
            supersedes: Vec::new(),
            superseded_by: None,
            superseded_at: None,
        }
    }

    fn reading(bucket: FeelingBucket, strength: FeelingStrength) -> FeelingReading {
        FeelingReading { bucket, strength }
    }

    #[test]
    fn a_fresh_state_names_no_feeling_and_no_hint() {
        let soul = CompanionSoulIdentity::default();
        let soul_state = soul_state(Vec::new());
        let state = prompt_state(&CompanionPromptStateInput {
            soul: &soul,
            soul_state: &soul_state,
            runtime_state: &state(),
            style_notes: "  ",
            continuity_episode: 0,
            effective_at: TimestampMillis::new(20),
        });
        assert_eq!(
            state,
            CompanionPromptState {
                interaction_count: 0,
                closeness: RelationshipReading::of(RelationshipAxis::Closeness, 0.1),
                trust: RelationshipReading::of(RelationshipAxis::Trust, 0.1),
                affection: RelationshipReading::of(RelationshipAxis::Affection, 0.05),
                tension: TensionReading::of(0.0),
                feelings: Vec::new(),
                fainter_feelings: Vec::new(),
                fading_feelings: Vec::new(),
                continuity_episode: None,
                soul: Vec::new(),
                style_notes: None,
                conflict_behavior: ConflictBehavior::Standard,
                openness: Openness::Standard,
            }
        );
    }

    #[test]
    fn effective_soul_facts_copy_legacy_score_order_and_validity() {
        let soul = CompanionSoulIdentity {
            likes: " Tea ".into(),
            boundaries: "No lies".into(),
            essence: "Curious".into(),
            ..CompanionSoulIdentity::default()
        };
        let mut future = fact("future", "Future", 1.0, 1.0);
        future.valid_from = TimestampMillis::new(30);
        let mut ended = fact("ended", "Ended", 1.0, 1.0);
        ended.valid_until = Some(TimestampMillis::new(20));
        let soul_state = soul_state(vec![
            fact("lower", "Rain", 0.5, 0.5),
            fact("first-equal", "Harbors", 0.5, 1.0),
            fact("second-equal", "Letters", 1.0, 0.5),
            future,
            ended,
        ]);
        let state = prompt_state(&CompanionPromptStateInput {
            soul: &soul,
            soul_state: &soul_state,
            runtime_state: &state(),
            style_notes: " restrained ",
            continuity_episode: 2,
            effective_at: TimestampMillis::new(20),
        });
        assert_eq!(
            state.soul,
            vec![
                (SoulCategory::Essence, "Curious".to_owned()),
                (SoulCategory::Likes, "Tea Harbors Letters Rain".to_owned()),
                (SoulCategory::Boundaries, "No lies".to_owned()),
            ]
        );
        assert_eq!(state.style_notes.as_deref(), Some("restrained"));
        assert_eq!(state.continuity_episode, Some(2));
    }

    #[test]
    fn feelings_are_named_by_level_and_fading_ones_without_a_strength() {
        let soul = CompanionSoulIdentity {
            regulation_style: RegulationStyle {
                conflict_behavior: ConflictBehavior::Diplomatic,
                openness: Openness::Vocal,
                ..RegulationStyle::default()
            },
            ..CompanionSoulIdentity::default()
        };
        let mut runtime = state();
        runtime.relationship_state.closeness = -0.51;
        runtime.relationship_state.trust = -0.5;
        runtime.relationship_state.affection = 0.51;
        runtime.relationship_state.interaction_count = 1;
        runtime.emotional_state.levels = FeelingLevels {
            joy: 35.0,
            warmth: 64.0,
            affection: 18.0,
            sadness: 12.0,
            anger: 22.0,
            fear: 9.9,
        };
        runtime.emotional_state.fading = vec![FeelingBucket::Anger, FeelingBucket::Fear];
        let soul_state = soul_state(Vec::new());
        let state = prompt_state(&CompanionPromptStateInput {
            soul: &soul,
            soul_state: &soul_state,
            runtime_state: &runtime,
            style_notes: "",
            continuity_episode: 0,
            effective_at: TimestampMillis::new(20),
        });
        assert_eq!(
            state.closeness,
            RelationshipReading {
                band: RelationshipBand::Lower,
                value: -0.51,
            }
        );
        assert_eq!(state.trust.band, RelationshipBand::Low);
        assert_eq!(state.affection.band, RelationshipBand::Higher);
        assert_eq!(
            state.feelings,
            vec![
                reading(FeelingBucket::Warmth, FeelingStrength::Strong),
                reading(FeelingBucket::Joy, FeelingStrength::Clear),
                reading(FeelingBucket::Affection, FeelingStrength::Slight),
            ]
        );
        assert_eq!(
            state.fainter_feelings,
            vec![reading(FeelingBucket::Sadness, FeelingStrength::Slight)]
        );
        assert_eq!(
            state.fading_feelings,
            vec![FeelingBucket::Anger, FeelingBucket::Fear]
        );
        assert_eq!(state.conflict_behavior, ConflictBehavior::Diplomatic);
        assert_eq!(state.openness, Openness::Vocal);
    }

    #[test]
    fn a_fading_feeling_keeps_its_strength_while_it_is_still_clear() {
        let mut runtime = state();
        runtime.emotional_state.levels = FeelingLevels {
            anger: 60.0,
            sadness: 30.0,
            fear: 29.0,
            ..FeelingLevels::default()
        };
        runtime.emotional_state.fading = vec![
            FeelingBucket::Sadness,
            FeelingBucket::Anger,
            FeelingBucket::Fear,
        ];
        let soul = CompanionSoulIdentity::default();
        let soul_state = soul_state(Vec::new());
        let state = prompt_state(&CompanionPromptStateInput {
            soul: &soul,
            soul_state: &soul_state,
            runtime_state: &runtime,
            style_notes: "",
            continuity_episode: 0,
            effective_at: TimestampMillis::new(20),
        });
        assert_eq!(
            state.feelings,
            vec![
                reading(FeelingBucket::Anger, FeelingStrength::Strong),
                reading(FeelingBucket::Sadness, FeelingStrength::Clear),
            ]
        );
        assert!(state.fainter_feelings.is_empty());
        assert_eq!(
            state.fading_feelings,
            vec![
                FeelingBucket::Sadness,
                FeelingBucket::Anger,
                FeelingBucket::Fear
            ]
        );
    }

    #[test]
    fn every_relationship_band_boundary_is_exact() {
        for (value, signed, affection) in [
            (-0.76, RelationshipBand::Lowest, RelationshipBand::Lowest),
            (-0.75, RelationshipBand::Lower, RelationshipBand::Lower),
            (-0.51, RelationshipBand::Lower, RelationshipBand::Lower),
            (-0.5, RelationshipBand::Low, RelationshipBand::Low),
            (-0.26, RelationshipBand::Low, RelationshipBand::Low),
            (-0.25, RelationshipBand::Low, RelationshipBand::Neutral),
            (-0.16, RelationshipBand::Low, RelationshipBand::Neutral),
            (-0.15, RelationshipBand::Neutral, RelationshipBand::Neutral),
            (0.25, RelationshipBand::Neutral, RelationshipBand::Neutral),
            (0.26, RelationshipBand::High, RelationshipBand::High),
            (0.5, RelationshipBand::High, RelationshipBand::High),
            (0.51, RelationshipBand::Higher, RelationshipBand::Higher),
            (0.75, RelationshipBand::Higher, RelationshipBand::Higher),
            (0.76, RelationshipBand::Highest, RelationshipBand::Highest),
            (
                f64::NAN,
                RelationshipBand::Highest,
                RelationshipBand::Highest,
            ),
        ] {
            assert_eq!(
                RelationshipBand::of(RelationshipAxis::Closeness, value),
                signed,
                "{value}"
            );
            assert_eq!(
                RelationshipBand::of(RelationshipAxis::Trust, value),
                signed,
                "{value}"
            );
            assert_eq!(
                RelationshipBand::of(RelationshipAxis::Affection, value),
                affection,
                "{value}"
            );
        }
    }

    #[test]
    fn every_tension_band_boundary_is_exact() {
        for (value, band) in [
            (0.0, TensionBand::Calm),
            (0.15, TensionBand::Calm),
            (0.16, TensionBand::MildFriction),
            (0.40, TensionBand::MildFriction),
            (0.41, TensionBand::Tense),
            (0.65, TensionBand::Tense),
            (0.66, TensionBand::Strained),
            (0.85, TensionBand::Strained),
            (0.86, TensionBand::BreakingPoint),
            (f64::NAN, TensionBand::BreakingPoint),
        ] {
            assert_eq!(TensionBand::of(value), band, "{value}");
        }
    }

    #[test]
    fn a_feeling_below_slight_is_not_named() {
        let levels = FeelingLevels {
            joy: 9.9,
            warmth: 10.0,
            ..FeelingLevels::default()
        };
        assert_eq!(
            feeling_readings(&levels, &[]),
            vec![reading(FeelingBucket::Warmth, FeelingStrength::Slight)]
        );
    }
}
