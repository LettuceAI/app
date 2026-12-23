use crate::fired_labels;

#[derive(Debug, Clone, PartialEq)]
pub struct EmotionLabelScore {
    pub label: String,
    pub score: f32,
    /// The classifier's calibrated decision threshold for this label; the
    /// label applies when `score >= threshold`.
    pub threshold: f32,
}

/// What the emotion classifier read in a message, one list of scores per text window.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EmotionClassification {
    pub windows: Vec<Vec<EmotionLabelScore>>,
}

impl EmotionClassification {
    #[must_use]
    pub fn fired(&self) -> Vec<String> {
        fired_labels(&self.windows)
    }
}
