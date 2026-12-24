use serde::{Deserialize, Serialize};

use crate::{
    EmotionLabelScore, RelationshipAxis, RelationshipDefaults, RelationshipDelta,
    RelationshipState, move_axis,
};

pub const FEELING_BUCKET_COUNT: usize = 6;
pub const FEELING_LEVEL_MAX: f64 = 100.0;
/// A level at or below this is gone.
const FEELING_LEVEL_FLOOR: f64 = 5.0;
const POINTS_PER_STEP: f64 = 10.0;
const SLIGHT_FROM: f64 = 10.0;
const CLEAR_FROM: f64 = 30.0;
const STRONG_FROM: f64 = 60.0;
const RELATIONSHIP_STEP: f64 = 0.003;
const TENSION_STEP: f64 = 0.030;
const TENSION_FADE: f64 = 0.005;
const USER_MESSAGE_WEIGHT: f64 = 0.7;
const USER_SECOND_DRIVER_STEPS: f64 = 2.0;
const ANGER_LABEL: &str = "anger";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeelingBucket {
    Joy,
    Warmth,
    Affection,
    Sadness,
    Anger,
    Fear,
}

impl FeelingBucket {
    pub const ALL: [Self; FEELING_BUCKET_COUNT] = [
        Self::Joy,
        Self::Warmth,
        Self::Affection,
        Self::Sadness,
        Self::Anger,
        Self::Fear,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Joy => "joy",
            Self::Warmth => "warmth",
            Self::Affection => "affection",
            Self::Sadness => "sadness",
            Self::Anger => "anger",
            Self::Fear => "fear",
        }
    }
}

/// How full each bucket is, 0 to 100; every bucket rests at 0.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeelingLevels {
    pub joy: f64,
    pub warmth: f64,
    pub affection: f64,
    pub sadness: f64,
    pub anger: f64,
    pub fear: f64,
}

impl FeelingLevels {
    #[must_use]
    pub const fn from_array(values: [f64; FEELING_BUCKET_COUNT]) -> Self {
        Self {
            joy: values[0],
            warmth: values[1],
            affection: values[2],
            sadness: values[3],
            anger: values[4],
            fear: values[5],
        }
    }

    #[must_use]
    pub const fn to_array(&self) -> [f64; FEELING_BUCKET_COUNT] {
        [
            self.joy,
            self.warmth,
            self.affection,
            self.sadness,
            self.anger,
            self.fear,
        ]
    }

    #[must_use]
    pub const fn level(&self, bucket: FeelingBucket) -> f64 {
        self.to_array()[bucket.index()]
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.to_array()
            .into_iter()
            .all(|value| value.is_finite() && (0.0..=FEELING_LEVEL_MAX).contains(&value))
    }
}

/// How fast feelings fade, as the number of messages that halve an unfed bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmotionRegulation {
    Fast,
    #[default]
    Medium,
    Slow,
}

impl EmotionRegulation {
    #[must_use]
    pub const fn half_life_messages(self) -> f64 {
        match self {
            Self::Fast => 4.0,
            Self::Medium => 6.0,
            Self::Slow => 10.0,
        }
    }
}

/// How hard a message moves the buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Emotionality {
    Even,
    #[default]
    Standard,
    Spirited,
}

impl Emotionality {
    #[must_use]
    pub const fn multiplier(self) -> f64 {
        match self {
            Self::Even => 0.7,
            Self::Standard => 1.0,
            Self::Spirited => 1.2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictBehavior {
    StandGround,
    #[default]
    Standard,
    Diplomatic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Openness {
    #[default]
    Standard,
    Vocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeelingStrength {
    Slight,
    Clear,
    Strong,
}

impl FeelingStrength {
    #[must_use]
    pub fn of(level: f64) -> Option<Self> {
        if level >= STRONG_FROM {
            Some(Self::Strong)
        } else if level >= CLEAR_FROM {
            Some(Self::Clear)
        } else if level >= SLIGHT_FROM {
            Some(Self::Slight)
        } else {
            None
        }
    }
}

/// Steps per bucket (joy, warmth, affection, sadness, anger, fear) for a label that fires; unlisted labels move nothing.
#[must_use]
pub fn label_steps(label: &str) -> Option<[f64; FEELING_BUCKET_COUNT]> {
    Some(match label {
        "joy" => [3.0, 1.0, 1.0, -2.0, -3.0, -2.0],
        "excitement" => [2.0, 1.0, 0.0, -2.0, -2.0, -1.0],
        "pride" => [2.0, 0.0, 0.0, -2.0, -1.0, -3.0],
        "amusement" => [1.0, 1.0, 0.0, -1.0, -1.0, -1.0],
        "optimism" => [1.0, 1.0, 1.0, -1.0, -1.0, -1.0],
        "relief" => [0.0, 0.0, 0.0, -2.0, -1.0, -3.0],
        "realization" => [0.0, 0.0, 0.0, -1.0, -1.0, -1.0],
        "gratitude" => [1.0, 2.0, 0.5, 0.0, 0.0, 0.0],
        "caring" => [1.0, 2.0, 0.5, -1.0, -1.0, -1.0],
        "admiration" => [0.0, 1.0, 1.0, 0.0, 0.0, 0.0],
        "love" => [0.0, 1.0, 2.0, 0.0, 0.0, -1.0],
        "desire" => [0.0, 1.0, 1.0, 0.0, 0.0, -2.0],
        "sadness" => [-3.0, -2.0, -1.0, 3.0, 1.0, 1.0],
        "grief" => [-2.0, -1.0, 0.0, 2.0, 1.0, 0.0],
        "disappointment" => [-2.0, -2.0, -1.0, 1.0, 1.0, 1.0],
        "remorse" => [0.0, 0.0, 0.0, 1.0, 0.0, 2.0],
        "anger" => [-3.0, -2.0, -1.0, 1.0, 3.0, -1.0],
        "disgust" => [-2.0, -1.0, -1.0, 0.0, 1.0, 1.0],
        "fear" => [-2.0, -1.0, -1.0, 1.0, 1.0, 3.0],
        "nervousness" | "embarrassment" => [0.0, 0.0, 0.0, 0.0, 0.0, 2.0],
        "confusion" => [0.0, 0.0, 0.0, 1.0, 0.0, 1.0],
        _ => return None,
    })
}

/// The fired label that resolves an ambiguous one: beside a label that feeds joy, warmth or affection, embarrassment, nervousness and confusion are excitement, not fear.
#[must_use]
pub fn resolved_by<'a, S: AsRef<str>>(label: &str, fired: &'a [S]) -> Option<&'a str> {
    if !matches!(label, "embarrassment" | "nervousness" | "confusion") {
        return None;
    }
    fired.iter().map(AsRef::as_ref).find(|other| {
        label_steps(other).is_some_and(|steps| steps[..3].iter().any(|step| *step > 0.0))
    })
}

/// The labels a message fires, from the classifier's scores per text window.
#[must_use]
pub fn fired_labels(windows: &[Vec<EmotionLabelScore>]) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for window in windows {
        for item in window {
            if item.score < item.threshold {
                continue;
            }
            match counts.iter_mut().find(|(label, _)| label == &item.label) {
                Some((_, count)) => *count += 1,
                None => counts.push((item.label.clone(), 1)),
            }
        }
    }
    // Anger misfires on single phrases in long messages, so there it needs a second window.
    let anger_needs = if windows.len() <= 2 { 1 } else { 2 };
    counts
        .into_iter()
        .filter(|(label, count)| label != ANGER_LABEL || *count >= anger_needs)
        .map(|(label, _)| label)
        .collect()
}

/// The summed steps of everything a message fires and nothing resolves; that a label fires counts, not how strongly.
#[must_use]
pub fn message_steps<S: AsRef<str>>(fired: &[S]) -> [f64; FEELING_BUCKET_COUNT] {
    let mut steps = [0.0; FEELING_BUCKET_COUNT];
    for label in fired {
        if resolved_by(label.as_ref(), fired).is_some() {
            continue;
        }
        if let Some(row) = label_steps(label.as_ref()) {
            for (sum, step) in steps.iter_mut().zip(row) {
                *sum += step;
            }
        }
    }
    steps
}

fn fade_factor(bucket: FeelingBucket, regulation: EmotionRegulation) -> f64 {
    let half_life = match bucket {
        // Warmth has to be kept up.
        FeelingBucket::Warmth => regulation.half_life_messages() / 2.0,
        _ => regulation.half_life_messages(),
    };
    (-std::f64::consts::LN_2 / half_life).exp()
}

/// The buckets after one of the companion's own messages: a bucket the message moves takes its points and does not fade, every other one fades.
#[must_use]
pub fn advance_feelings(
    levels: &FeelingLevels,
    steps: &[f64; FEELING_BUCKET_COUNT],
    regulation: EmotionRegulation,
    emotionality: Emotionality,
) -> FeelingLevels {
    let current = levels.to_array();
    let mut next = [0.0; FEELING_BUCKET_COUNT];
    for bucket in FeelingBucket::ALL {
        let index = bucket.index();
        let points = steps[index] * POINTS_PER_STEP * emotionality.multiplier();
        next[index] = if points == 0.0 {
            let faded = current[index] * fade_factor(bucket, regulation);
            if faded <= FEELING_LEVEL_FLOOR {
                0.0
            } else {
                faded
            }
        } else {
            (current[index] + points).clamp(0.0, FEELING_LEVEL_MAX)
        };
    }
    FeelingLevels::from_array(next)
}

/// The buckets a message lowers that were at least slight before it.
#[must_use]
pub fn fading_buckets(
    before: &FeelingLevels,
    steps: &[f64; FEELING_BUCKET_COUNT],
) -> Vec<FeelingBucket> {
    FeelingBucket::ALL
        .into_iter()
        .filter(|bucket| steps[bucket.index()] < 0.0 && before.level(*bucket) >= SLIGHT_FROM)
        .collect()
}

/// The companion's two strongest buckets, as far as they are at least clear; sadness, anger and fear only drive while the message feeds them.
#[must_use]
pub fn companion_drivers(
    levels: &FeelingLevels,
    steps: &[f64; FEELING_BUCKET_COUNT],
) -> Vec<FeelingBucket> {
    let mut driving = levels.to_array();
    for bucket in [
        FeelingBucket::Sadness,
        FeelingBucket::Anger,
        FeelingBucket::Fear,
    ] {
        if steps[bucket.index()] <= 0.0 {
            driving[bucket.index()] = 0.0;
        }
    }
    top_two(&driving, CLEAR_FROM)
}

/// The bucket a user message raises most, and the next one if the message raises it by at least two steps: a single label's side step is no driver.
#[must_use]
pub fn user_message_drivers(steps: &[f64; FEELING_BUCKET_COUNT]) -> Vec<FeelingBucket> {
    let mut drivers = top_two(steps, f64::MIN_POSITIVE);
    if drivers
        .get(1)
        .is_some_and(|second| steps[second.index()] < USER_SECOND_DRIVER_STEPS)
    {
        drivers.truncate(1);
    }
    drivers
}

fn top_two(values: &[f64; FEELING_BUCKET_COUNT], at_least: f64) -> Vec<FeelingBucket> {
    let mut order = FeelingBucket::ALL;
    order.sort_by(|a, b| values[b.index()].total_cmp(&values[a.index()]));
    order
        .into_iter()
        .take(2)
        .filter(|bucket| values[bucket.index()] >= at_least)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAuthor {
    Companion,
    User,
}

/// Steps on closeness, trust, affection, tension, stability.
fn relationship_steps(bucket: FeelingBucket, warm: bool) -> [f64; 5] {
    match bucket {
        FeelingBucket::Joy => [1.0, 0.5, 0.1, 0.0, 0.5],
        FeelingBucket::Warmth => [1.0, 1.0, 0.7, -1.0, 1.0],
        FeelingBucket::Affection => [1.0, 1.0, 1.0, -1.0, 1.0],
        FeelingBucket::Sadness | FeelingBucket::Fear if warm => [1.0, 1.0, 0.1, 0.0, 0.0],
        FeelingBucket::Sadness => [-1.0, -1.0, -1.0, 1.0, -1.0],
        FeelingBucket::Anger => [-1.0, -1.0, -1.0, 2.0, -1.0],
        FeelingBucket::Fear => [-2.0, -1.0, -1.0, 1.0, -1.0],
    }
}

/// What a message's driving buckets do to the relationship.
#[must_use]
pub fn relationship_delta_from_drivers(
    drivers: &[FeelingBucket],
    author: MessageAuthor,
) -> RelationshipDelta {
    // Sadness and fear draw closer beside warmth or affection; a user who shows them confides.
    let warm = author == MessageAuthor::User
        || drivers
            .iter()
            .any(|bucket| matches!(bucket, FeelingBucket::Warmth | FeelingBucket::Affection));
    let weight = match author {
        MessageAuthor::Companion => 1.0,
        MessageAuthor::User => USER_MESSAGE_WEIGHT,
    };
    let mut sum = [0.0; 5];
    for bucket in drivers {
        for (total, step) in sum.iter_mut().zip(relationship_steps(*bucket, warm)) {
            *total += step;
        }
    }
    RelationshipDelta {
        closeness: sum[0] * RELATIONSHIP_STEP * weight,
        trust: sum[1] * RELATIONSHIP_STEP * weight,
        affection: sum[2] * RELATIONSHIP_STEP * weight,
        tension: sum[3] * TENSION_STEP * weight,
        stability: sum[4] * RELATIONSHIP_STEP * weight,
    }
}

/// The relationship after a message; tension that nothing feeds fades toward its authored start.
#[must_use]
pub fn advance_relationship(
    relationship: &RelationshipState,
    defaults: &RelationshipDefaults,
    delta: &RelationshipDelta,
) -> RelationshipState {
    let mut next = relationship.clone();
    next.closeness = move_axis(
        RelationshipAxis::Closeness,
        relationship.closeness,
        delta.closeness,
        defaults.closeness,
    );
    next.trust = move_axis(
        RelationshipAxis::Trust,
        relationship.trust,
        delta.trust,
        defaults.trust,
    );
    next.affection = move_axis(
        RelationshipAxis::Affection,
        relationship.affection,
        delta.affection,
        defaults.affection,
    );
    let mut tension = relationship.tension;
    if delta.tension <= 0.0 && tension > defaults.tension {
        tension = (tension - TENSION_FADE).max(defaults.tension);
    }
    next.tension = (tension + delta.tension).clamp(0.0, 1.0);
    next.stability = (relationship.stability + delta.stability).clamp(0.0, 1.0);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use lettuce_types::TimestampMillis;

    fn score(label: &str, fires: bool) -> EmotionLabelScore {
        EmotionLabelScore {
            label: label.to_owned(),
            score: if fires { 0.9 } else { 0.1 },
            threshold: 0.5,
        }
    }

    fn relationship() -> RelationshipState {
        RelationshipState {
            closeness: 0.1,
            trust: 0.1,
            affection: 0.05,
            tension: 0.0,
            stability: 0.5,
            interaction_count: 0,
            last_interaction_at: TimestampMillis::UNIX_EPOCH,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn every_label_moves_the_buckets_by_the_agreed_steps() {
        // Order: joy, warmth, affection, sadness, anger, fear.
        let table: [(&str, [f64; 6]); 22] = [
            ("joy", [3.0, 1.0, 1.0, -2.0, -3.0, -2.0]),
            ("excitement", [2.0, 1.0, 0.0, -2.0, -2.0, -1.0]),
            ("pride", [2.0, 0.0, 0.0, -2.0, -1.0, -3.0]),
            ("amusement", [1.0, 1.0, 0.0, -1.0, -1.0, -1.0]),
            ("optimism", [1.0, 1.0, 1.0, -1.0, -1.0, -1.0]),
            ("relief", [0.0, 0.0, 0.0, -2.0, -1.0, -3.0]),
            ("realization", [0.0, 0.0, 0.0, -1.0, -1.0, -1.0]),
            ("gratitude", [1.0, 2.0, 0.5, 0.0, 0.0, 0.0]),
            ("caring", [1.0, 2.0, 0.5, -1.0, -1.0, -1.0]),
            ("admiration", [0.0, 1.0, 1.0, 0.0, 0.0, 0.0]),
            ("love", [0.0, 1.0, 2.0, 0.0, 0.0, -1.0]),
            ("desire", [0.0, 1.0, 1.0, 0.0, 0.0, -2.0]),
            ("sadness", [-3.0, -2.0, -1.0, 3.0, 1.0, 1.0]),
            ("grief", [-2.0, -1.0, 0.0, 2.0, 1.0, 0.0]),
            ("disappointment", [-2.0, -2.0, -1.0, 1.0, 1.0, 1.0]),
            ("remorse", [0.0, 0.0, 0.0, 1.0, 0.0, 2.0]),
            ("anger", [-3.0, -2.0, -1.0, 1.0, 3.0, -1.0]),
            ("disgust", [-2.0, -1.0, -1.0, 0.0, 1.0, 1.0]),
            ("fear", [-2.0, -1.0, -1.0, 1.0, 1.0, 3.0]),
            ("nervousness", [0.0, 0.0, 0.0, 0.0, 0.0, 2.0]),
            ("embarrassment", [0.0, 0.0, 0.0, 0.0, 0.0, 2.0]),
            ("confusion", [0.0, 0.0, 0.0, 1.0, 0.0, 1.0]),
        ];
        for (label, steps) in table {
            assert_eq!(label_steps(label), Some(steps), "{label}");
        }
        let all = [
            "admiration",
            "amusement",
            "anger",
            "annoyance",
            "approval",
            "caring",
            "confusion",
            "curiosity",
            "desire",
            "disappointment",
            "disapproval",
            "disgust",
            "embarrassment",
            "excitement",
            "fear",
            "gratitude",
            "grief",
            "joy",
            "love",
            "nervousness",
            "optimism",
            "pride",
            "realization",
            "relief",
            "remorse",
            "sadness",
            "surprise",
            "neutral",
        ];
        let moving: Vec<_> = all
            .into_iter()
            .filter(|label| label_steps(label).is_some())
            .collect();
        assert_eq!(moving.len(), table.len());
    }

    #[test]
    fn excluded_and_unknown_labels_move_nothing() {
        for label in [
            "annoyance",
            "disapproval",
            "surprise",
            "neutral",
            "curiosity",
            "approval",
            "x",
        ] {
            assert_eq!(label_steps(label), None, "{label}");
        }
        assert_eq!(message_steps(&["neutral", "curiosity"]), [0.0; 6]);
    }

    #[test]
    fn joy_and_anger_cancel_in_their_own_buckets() {
        let steps = message_steps(&["joy", "anger"]);
        assert_eq!(steps[FeelingBucket::Joy.index()], 0.0);
        assert_eq!(steps[FeelingBucket::Anger.index()], 0.0);
        assert_eq!(steps, [0.0, -1.0, 0.0, -1.0, 0.0, -3.0]);
    }

    #[test]
    fn a_label_fires_when_any_window_reaches_its_threshold() {
        let windows = vec![
            vec![score("joy", false), score("love", true)],
            vec![score("joy", true)],
        ];
        assert_eq!(fired_labels(&windows), ["love", "joy"]);
    }

    #[test]
    fn anger_needs_two_windows_in_a_long_message_only() {
        let angry = vec![score("anger", true)];
        let calm = vec![score("anger", false)];
        assert_eq!(fired_labels(&[angry.clone(), calm.clone()]), ["anger"]);
        assert!(fired_labels(&[angry.clone(), calm.clone(), calm.clone()]).is_empty());
        assert_eq!(fired_labels(&[angry.clone(), calm, angry]), ["anger"]);
    }

    #[test]
    fn a_fed_bucket_rises_and_does_not_fade() {
        let levels = FeelingLevels {
            joy: 40.0,
            ..FeelingLevels::default()
        };
        let next = advance_feelings(
            &levels,
            &message_steps(&["joy"]),
            EmotionRegulation::Medium,
            Emotionality::Standard,
        );
        assert_close(next.joy, 70.0);
        assert_close(next.warmth, 10.0);
        assert_close(next.affection, 10.0);
        assert_close(next.sadness, 0.0);
    }

    #[test]
    fn emotionality_scales_the_step() {
        let steps = message_steps(&["joy"]);
        let level = |emotionality| {
            advance_feelings(
                &FeelingLevels::default(),
                &steps,
                EmotionRegulation::Medium,
                emotionality,
            )
            .joy
        };
        assert_close(level(Emotionality::Even), 21.0);
        assert_close(level(Emotionality::Standard), 30.0);
        assert_close(level(Emotionality::Spirited), 36.0);
    }

    #[test]
    fn an_unfed_bucket_halves_over_its_half_life_and_warmth_in_half_that() {
        for (regulation, messages) in [
            (EmotionRegulation::Fast, 4),
            (EmotionRegulation::Medium, 6),
            (EmotionRegulation::Slow, 10),
        ] {
            let mut levels = FeelingLevels {
                joy: 80.0,
                warmth: 80.0,
                ..FeelingLevels::default()
            };
            for _ in 0..messages / 2 {
                levels = advance_feelings(&levels, &[0.0; 6], regulation, Emotionality::Standard);
            }
            assert_close(levels.warmth, 40.0);
            for _ in 0..messages / 2 {
                levels = advance_feelings(&levels, &[0.0; 6], regulation, Emotionality::Standard);
            }
            assert_close(levels.joy, 40.0);
        }
    }

    #[test]
    fn a_faded_bucket_lands_on_zero_and_a_minus_takes_only_what_is_there() {
        let levels = FeelingLevels {
            joy: 5.5,
            anger: 20.0,
            ..FeelingLevels::default()
        };
        let next = advance_feelings(
            &levels,
            &message_steps(&["joy"]),
            EmotionRegulation::Medium,
            Emotionality::Standard,
        );
        assert_close(next.anger, 0.0);
        let quiet = advance_feelings(
            &levels,
            &[0.0; 6],
            EmotionRegulation::Medium,
            Emotionality::Standard,
        );
        assert_close(quiet.joy, 0.0);
        assert!(quiet.is_valid());
    }

    #[test]
    fn a_lowered_bucket_loses_its_points_and_does_not_fade_on_top() {
        let levels = FeelingLevels {
            joy: 50.0,
            anger: 50.0,
            sadness: 50.0,
            ..FeelingLevels::default()
        };
        let mut steps = [0.0; 6];
        steps[FeelingBucket::Anger.index()] = -1.0;
        steps[FeelingBucket::Sadness.index()] = -9.0;
        let next = advance_feelings(
            &levels,
            &steps,
            EmotionRegulation::Medium,
            Emotionality::Standard,
        );
        assert_close(next.anger, 40.0);
        assert_close(next.sadness, 0.0);
        assert!(next.joy < 50.0);
    }

    #[test]
    fn a_warm_label_resolves_embarrassment_nervousness_and_confusion_and_nothing_else() {
        let fired = ["embarrassment", "optimism", "confusion"];
        assert_eq!(resolved_by("embarrassment", &fired), Some("optimism"));
        assert_eq!(message_steps(&fired), message_steps(&["optimism"]));
        assert_eq!(
            resolved_by("nervousness", &["nervousness", "love"]),
            Some("love")
        );
        for cold in ["relief", "realization", "fear", "curiosity"] {
            assert_eq!(resolved_by("nervousness", &["nervousness", cold]), None);
        }
        for kept in ["fear", "remorse", "sadness", "anger", "disgust"] {
            assert_eq!(resolved_by(kept, &[kept, "joy"]), None);
        }
        assert_eq!(
            message_steps(&["nervousness", "confusion"])[FeelingBucket::Fear.index()],
            3.0
        );
    }

    #[test]
    fn a_bucket_stops_at_the_top() {
        let levels = FeelingLevels {
            joy: 95.0,
            ..FeelingLevels::default()
        };
        let next = advance_feelings(
            &levels,
            &message_steps(&["joy"]),
            EmotionRegulation::Medium,
            Emotionality::Spirited,
        );
        assert_close(next.joy, 100.0);
    }

    #[test]
    fn strength_words_follow_the_level() {
        assert_eq!(FeelingStrength::of(9.9), None);
        assert_eq!(FeelingStrength::of(10.0), Some(FeelingStrength::Slight));
        assert_eq!(FeelingStrength::of(30.0), Some(FeelingStrength::Clear));
        assert_eq!(FeelingStrength::of(60.0), Some(FeelingStrength::Strong));
    }

    #[test]
    fn only_the_two_strongest_clear_buckets_drive_the_companion_side() {
        let levels = FeelingLevels {
            joy: 35.0,
            warmth: 64.0,
            affection: 31.0,
            anger: 29.0,
            ..FeelingLevels::default()
        };
        assert_eq!(
            companion_drivers(&levels, &[0.0; 6]),
            [FeelingBucket::Warmth, FeelingBucket::Joy]
        );
        let faint = FeelingLevels {
            warmth: 29.9,
            ..FeelingLevels::default()
        };
        assert!(companion_drivers(&faint, &[0.0; 6]).is_empty());
    }

    #[test]
    fn sadness_anger_and_fear_drive_only_while_the_message_feeds_them() {
        let levels = FeelingLevels {
            joy: 18.0,
            warmth: 23.0,
            fear: 33.0,
            anger: 50.0,
            ..FeelingLevels::default()
        };
        assert!(companion_drivers(&levels, &message_steps(&["amusement"])).is_empty());
        assert!(companion_drivers(&levels, &[0.0; 6]).is_empty());
        assert_eq!(
            companion_drivers(&levels, &message_steps(&["nervousness"])),
            [FeelingBucket::Fear]
        );
        let warm = FeelingLevels {
            warmth: 40.0,
            fear: 60.0,
            sadness: 45.0,
            ..FeelingLevels::default()
        };
        assert_eq!(
            companion_drivers(&warm, &message_steps(&["amusement"])),
            [FeelingBucket::Warmth]
        );
    }

    #[test]
    fn a_user_message_drives_with_its_strongest_bucket_and_a_second_only_from_two_steps() {
        assert_eq!(
            user_message_drivers(&message_steps(&["gratitude"])),
            [FeelingBucket::Warmth]
        );
        assert_eq!(
            user_message_drivers(&message_steps(&["anger"])),
            [FeelingBucket::Anger]
        );
        assert_eq!(
            user_message_drivers(&message_steps(&["sadness"])),
            [FeelingBucket::Sadness]
        );
        assert_eq!(
            user_message_drivers(&message_steps(&["grief"])),
            [FeelingBucket::Sadness]
        );
        assert_eq!(
            user_message_drivers(&message_steps(&["gratitude", "joy"])),
            [FeelingBucket::Joy, FeelingBucket::Warmth]
        );
        assert!(user_message_drivers(&[0.0; 6]).is_empty());
        assert_eq!(
            user_message_drivers(&message_steps(&["nervousness"])),
            [FeelingBucket::Fear]
        );
    }

    #[test]
    fn warm_buckets_build_the_relationship_in_points_of_a_thousand() {
        let delta = relationship_delta_from_drivers(
            &[FeelingBucket::Warmth, FeelingBucket::Joy],
            MessageAuthor::Companion,
        );
        assert_close(delta.closeness, 0.006);
        assert_close(delta.trust, 0.0045);
        assert_close(delta.affection, 0.0024);
        assert_close(delta.tension, -0.030);
        assert_close(delta.stability, 0.0045);
    }

    #[test]
    fn companion_sadness_and_fear_draw_closer_only_beside_warmth_or_affection() {
        let warm = relationship_delta_from_drivers(
            &[FeelingBucket::Affection, FeelingBucket::Fear],
            MessageAuthor::Companion,
        );
        assert_close(warm.closeness, 0.006);
        assert_close(warm.tension, -0.030);
        let cold = relationship_delta_from_drivers(
            &[FeelingBucket::Sadness, FeelingBucket::Fear],
            MessageAuthor::Companion,
        );
        assert_close(cold.closeness, -0.009);
        assert_close(cold.trust, -0.006);
        assert_close(cold.tension, 0.060);
        assert_close(cold.stability, -0.006);
    }

    #[test]
    fn user_sadness_and_fear_always_count_as_confiding_and_weigh_less() {
        let delta = relationship_delta_from_drivers(
            &[FeelingBucket::Sadness, FeelingBucket::Fear],
            MessageAuthor::User,
        );
        assert_close(delta.closeness, 0.006 * 0.7);
        assert_close(delta.tension, 0.0);
        let angry = relationship_delta_from_drivers(&[FeelingBucket::Anger], MessageAuthor::User);
        assert_close(angry.closeness, -0.003 * 0.7);
        assert_close(angry.tension, 0.060 * 0.7);
    }

    #[test]
    fn three_angry_messages_reach_mild_friction() {
        let defaults = RelationshipDefaults::default();
        let mut state = relationship();
        for author in [
            MessageAuthor::Companion,
            MessageAuthor::User,
            MessageAuthor::Companion,
        ] {
            let delta = relationship_delta_from_drivers(&[FeelingBucket::Anger], author);
            state = advance_relationship(&state, &defaults, &delta);
        }
        assert_close(state.tension, 0.162);
        assert!(state.closeness < 0.1 && state.trust < state.closeness);
    }

    #[test]
    fn unfed_tension_fades_by_five_points_down_to_its_start_and_stability_only_moves_with_buckets()
    {
        let defaults = RelationshipDefaults {
            tension: 0.1,
            ..RelationshipDefaults::default()
        };
        let mut state = RelationshipState {
            tension: 0.108,
            ..relationship()
        };
        state = advance_relationship(&state, &defaults, &RelationshipDelta::default());
        assert_close(state.tension, 0.103);
        state = advance_relationship(&state, &defaults, &RelationshipDelta::default());
        assert_close(state.tension, 0.1);
        assert_close(state.stability, 0.5);
        let calm = RelationshipState {
            tension: 0.04,
            ..relationship()
        };
        assert_close(
            advance_relationship(&calm, &defaults, &RelationshipDelta::default()).tension,
            0.04,
        );
    }
}
