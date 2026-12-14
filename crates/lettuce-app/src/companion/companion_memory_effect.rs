use std::cmp::Ordering;

use lettuce_companions::{
    CompanionMemoryChanges, CompanionMessageSheet, EmotionVector,
};

pub(crate) fn summarize_turn_effect(
    effect: &CompanionMessageSheet,
    memory_changes: &CompanionMemoryChanges,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some((key, value)) = largest_relationship_delta(effect) {
        parts.push(format!("{} {}", humanize_key(key), format_delta(value)));
    }
    if let Some((key, value)) = largest_emotion_delta(effect) {
        parts.push(format!("{} {}", humanize_key(&key), format_delta(value)));
    }
    let added_signals = effect.signal_changes.added.len();
    if added_signals > 0 {
        parts.push(format!(
            "{} signal{}",
            added_signals,
            plural_suffix(added_signals)
        ));
    }
    if !memory_changes.added.is_empty() {
        parts.push(format!(
            "{} memory{} added",
            memory_changes.added.len(),
            plural_suffix(memory_changes.added.len())
        ));
    }
    if !memory_changes.superseded.is_empty() {
        parts.push(format!(
            "{} memory{} superseded",
            memory_changes.superseded.len(),
            plural_suffix(memory_changes.superseded.len())
        ));
    }
    (!parts.is_empty()).then(|| parts.into_iter().take(3).collect::<Vec<_>>().join(", "))
}

/// The deltas are compared in alphabetical key order, and the last of equal
/// largest values is kept.
fn largest_relationship_delta(effect: &CompanionMessageSheet) -> Option<(&'static str, f64)> {
    let delta = &effect.relationship_delta;
    [
        ("affection", delta.affection),
        ("closeness", delta.closeness),
        ("stability", delta.stability),
        ("tension", delta.tension),
        ("trust", delta.trust),
    ]
    .into_iter()
    .max_by(compare_absolute_delta)
}

fn largest_emotion_delta(effect: &CompanionMessageSheet) -> Option<(String, f64)> {
    [
        ("blocked", &effect.emotion_delta.blocked),
        ("expressed", &effect.emotion_delta.expressed),
        ("felt", &effect.emotion_delta.felt),
    ]
    .into_iter()
    .flat_map(|(group, vector)| {
        emotion_values(vector).map(move |(key, value)| (format!("{group}.{key}"), value))
    })
    .max_by(compare_absolute_delta)
}

/// The emotion dimensions under their camelCase keys, alphabetically.
fn emotion_values(value: &EmotionVector) -> std::array::IntoIter<(&'static str, f64), 10> {
    [
        ("affectionIntensity", value.affection_intensity),
        ("calm", value.calm),
        ("hurt", value.hurt),
        ("irritation", value.irritation),
        ("longing", value.longing),
        ("reassuranceNeed", value.reassurance_need),
        ("tension", value.tension),
        ("trust", value.trust),
        ("vulnerability", value.vulnerability),
        ("warmth", value.warmth),
    ]
    .into_iter()
}

fn compare_absolute_delta<T>((_, left): &(T, f64), (_, right): &(T, f64)) -> Ordering {
    left.abs()
        .partial_cmp(&right.abs())
        .unwrap_or(Ordering::Equal)
}

fn format_delta(value: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let percent = (value * 100.0).round() as i64;
    if percent >= 0 {
        format!("+{percent}%")
    } else {
        format!("{percent}%")
    }
}

fn humanize_key(key: &str) -> String {
    key.replace(['_', '.'], " ")
}

const fn plural_suffix(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

