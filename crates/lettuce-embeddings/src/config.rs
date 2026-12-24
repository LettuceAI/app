use lettuce_model_hub::EmbeddingModelFamily;
use serde::Deserialize;

const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_PREFIX_BYTES: usize = 512;

/// Default semantic deduplication cosine threshold for Eidos 2 (`v6`) when
/// `embedding_config.json` does not publish an explicit `dedup_threshold`.
pub const EIDOS_V6_DEFAULT_DEDUP_THRESHOLD: f32 = 0.80;

/// Fallback semantic deduplication cosine threshold for Eidos 2 Pro (`v6-pro`)
/// if `embedding_config.json` omits `dedup_threshold`.
pub const EIDOS_V6_PRO_DEFAULT_DEDUP_THRESHOLD: f32 = 0.9729;

/// Per-model prompt prefixes and deduplication metadata loaded from
/// `embedding_config.json` for Eidos 2 (`v6`) and Eidos 2 Pro (`v6-pro`).
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingConfig {
    pub query_prefix: String,
    pub document_prefix: String,
    pub dedup_threshold: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EmbeddingConfigError {
    #[error("embedding config is not valid JSON of the expected shape: {reason}")]
    Malformed { reason: &'static str },
    #[error("embedding config contains an invalid field: {reason}")]
    Invalid { reason: &'static str },
}

#[derive(Deserialize)]
struct EmbeddingConfigFile {
    #[serde(default)]
    query_prefix: String,
    #[serde(default)]
    document_prefix: String,
    #[serde(default)]
    dedup_threshold: Option<f64>,
    #[serde(default)]
    dedup_dimension: Option<usize>,
    #[serde(default)]
    normalized: Option<bool>,
}

#[allow(clippy::cast_possible_truncation)]
fn finite_f32(value: f64) -> Option<f32> {
    let narrowed = value as f32;
    (value.is_finite() && narrowed.is_finite()).then_some(narrowed)
}

impl EmbeddingConfig {
    /// Symmetric config with empty prefixes for models that do not publish
    /// `embedding_config.json` (v4, Eidos v5).
    #[must_use]
    pub fn symmetric() -> Self {
        Self {
            query_prefix: String::new(),
            document_prefix: String::new(),
            dedup_threshold: None,
        }
    }

    /// Parses and validates a published `embedding_config.json` for `family`.
    pub fn from_json(
        family: EmbeddingModelFamily,
        bytes: &[u8],
    ) -> Result<Self, EmbeddingConfigError> {
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(EmbeddingConfigError::Malformed {
                reason: "embedding config exceeds the size limit",
            });
        }
        let file: EmbeddingConfigFile = serde_json::from_slice(bytes).map_err(|error| {
            tracing::warn!(%error, "embedding config is not the expected JSON shape");
            EmbeddingConfigError::Malformed {
                reason: "embedding config JSON could not be decoded",
            }
        })?;
        if file.query_prefix.len() > MAX_PREFIX_BYTES
            || file.document_prefix.len() > MAX_PREFIX_BYTES
        {
            return Err(EmbeddingConfigError::Invalid {
                reason: "prefix exceeds the length limit",
            });
        }
        if file.normalized == Some(false) {
            return Err(EmbeddingConfigError::Invalid {
                reason: "model outputs must be L2-normalized",
            });
        }
        if let Some(dim) = file.dedup_dimension
            && family
                .dedup_dimensions()
                .is_some_and(|expected| dim != expected)
        {
            return Err(EmbeddingConfigError::Invalid {
                reason: "dedup_dimension does not match the model family",
            });
        }
        let dedup_threshold = match file.dedup_threshold {
            None => None,
            Some(raw) => {
                let threshold = finite_f32(raw).ok_or(EmbeddingConfigError::Invalid {
                    reason: "dedup_threshold is not finite",
                })?;
                if !(0.0 < threshold && threshold <= 1.0) {
                    return Err(EmbeddingConfigError::Invalid {
                        reason: "dedup_threshold must lie in (0, 1]",
                    });
                }
                Some(threshold)
            }
        };
        Ok(Self {
            query_prefix: file.query_prefix,
            document_prefix: file.document_prefix,
            dedup_threshold,
        })
    }

    /// The model's published default deduplication threshold, when it has one
    /// distinct from the legacy v4/v5 setting.
    #[must_use]
    pub fn effective_dedup_threshold(&self, family: EmbeddingModelFamily) -> Option<f32> {
        match family {
            EmbeddingModelFamily::LettuceEmbV4 | EmbeddingModelFamily::LettuceEidosV5 => None,
            EmbeddingModelFamily::LettuceEidosV6 => self
                .dedup_threshold
                .or(Some(EIDOS_V6_DEFAULT_DEDUP_THRESHOLD)),
            EmbeddingModelFamily::LettuceEidosV6Pro => self
                .dedup_threshold
                .or(Some(EIDOS_V6_PRO_DEFAULT_DEDUP_THRESHOLD)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v6_and_v6_pro_configs() {
        let v6_json = br#"{
            "query_prefix": "query: ",
            "document_prefix": "",
            "dimensions": [768, 512, 384, 256, 128, 64],
            "max_length": 4096,
            "normalized": true,
            "vector_space_id": "abc"
        }"#;
        let v6 = EmbeddingConfig::from_json(EmbeddingModelFamily::LettuceEidosV6, v6_json)
            .expect("v6 config");
        assert_eq!(v6.query_prefix, "query: ");
        assert_eq!(v6.document_prefix, "");
        assert_eq!(
            v6.effective_dedup_threshold(EmbeddingModelFamily::LettuceEidosV6),
            Some(0.80)
        );

        let pro_json = br#"{
            "query_prefix": "Instruct: Retrieve the passage or memory referred to in the conversation.\nQuery: ",
            "document_prefix": "",
            "outputs": ["embedding", "dedup_embedding"],
            "dimensions": [1024, 768, 512, 384, 256, 128],
            "dedup_dimension": 256,
            "dedup_threshold": 0.9729,
            "max_length": 8192,
            "normalized": true,
            "architecture": "dual-branch"
        }"#;
        let pro = EmbeddingConfig::from_json(EmbeddingModelFamily::LettuceEidosV6Pro, pro_json)
            .expect("pro config");
        assert!(pro.query_prefix.starts_with("Instruct:"));
        assert_eq!(pro.dedup_threshold, Some(0.9729));
        assert_eq!(
            pro.effective_dedup_threshold(EmbeddingModelFamily::LettuceEidosV6Pro),
            Some(0.9729)
        );
    }

    #[test]
    fn rejects_invalid_embedding_config() {
        assert!(matches!(
            EmbeddingConfig::from_json(
                EmbeddingModelFamily::LettuceEidosV6Pro,
                br#"{"dedup_dimension": 128}"#
            ),
            Err(EmbeddingConfigError::Invalid { .. })
        ));
        assert!(matches!(
            EmbeddingConfig::from_json(
                EmbeddingModelFamily::LettuceEidosV6,
                br#"{"dedup_threshold": 1.5}"#
            ),
            Err(EmbeddingConfigError::Invalid { .. })
        ));
        assert!(matches!(
            EmbeddingConfig::from_json(
                EmbeddingModelFamily::LettuceEidosV6,
                br#"{"normalized": false}"#
            ),
            Err(EmbeddingConfigError::Invalid { .. })
        ));
    }
}
