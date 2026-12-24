use std::cmp::Ordering;

use lettuce_companions::{CompanionMemoryChanges, CompanionMessageSheet, FeelingBucket};

pub(crate) fn summarize_turn_effect(
    effect: &CompanionMessageSheet,
    memory_changes: &CompanionMemoryChanges,
) -> Option<String> {
    let mut parts = Vec::new();
    // A change that rounds to no point is left out.
    if let Some((key, value)) = largest_relationship_delta(effect)
        && (value * 1000.0).round() != 0.0
    {
        parts.push(format!(
            "{} {}",
            humanize_key(key),
            format_points(value * 1000.0)
        ));
    }
    if let Some((key, value)) = largest_emotion_delta(effect)
        && value.round() != 0.0
    {
        parts.push(format!("{} {}", humanize_key(&key), format_points(value)));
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
    let mut deltas = FeelingBucket::ALL
        .into_iter()
        .zip(effect.emotion_delta.to_array())
        .map(|(bucket, value)| (bucket.key().to_owned(), value))
        .collect::<Vec<_>>();
    deltas.sort_by(|left, right| left.0.cmp(&right.0));
    deltas.into_iter().max_by(compare_absolute_delta)
}

fn compare_absolute_delta<T>((_, left): &(T, f64), (_, right): &(T, f64)) -> Ordering {
    left.abs()
        .partial_cmp(&right.abs())
        .unwrap_or(Ordering::Equal)
}

/// A change in points: of a thousand for the relationship, of a hundred for a feeling.
fn format_points(value: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let points = value.round() as i64;
    if points >= 0 {
        format!("+{points}")
    } else {
        format!("{points}")
    }
}

fn humanize_key(key: &str) -> String {
    key.replace(['_', '.'], " ")
}

const fn plural_suffix(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}
