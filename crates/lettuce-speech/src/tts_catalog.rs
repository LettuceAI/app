use std::collections::BTreeMap;

use crate::AudioProviderKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsCatalogModel {
    pub id: &'static str,
    pub name: &'static str,
    pub provider_kind: AudioProviderKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsCatalogVoice {
    pub id: &'static str,
    pub name: &'static str,
    pub labels: BTreeMap<&'static str, &'static str>,
}

#[must_use]
pub fn tts_catalog_models(provider_kind: AudioProviderKind) -> Vec<TtsCatalogModel> {
    if provider_kind == AudioProviderKind::Kokoro {
        return lettuce_model_hub::kokoro_supported_model_variants()
            .into_iter()
            .map(|variant| TtsCatalogModel {
                id: variant.id,
                name: variant.label,
                provider_kind,
            })
            .collect();
    }
    if provider_kind == AudioProviderKind::FishSpeech {
        return vec![TtsCatalogModel {
            id: "server-default",
            name: "Server Default (configured at startup)",
            provider_kind,
        }];
    }
    Vec::new()
}

#[must_use]
pub fn tts_catalog_voices(provider_kind: AudioProviderKind) -> Vec<TtsCatalogVoice> {
    if !matches!(
        provider_kind,
        AudioProviderKind::GeminiTts | AudioProviderKind::GeminiAudio
    ) {
        return Vec::new();
    }
    [
        ("kore", "Kore", "female", "Warm and friendly"),
        ("aoede", "Aoede", "female", "Bright and articulate"),
        ("algieba", "Algieba", "male", "Professional and clear"),
        (
            "callirrhoe",
            "Callirrhoe",
            "female",
            "Expressive and dynamic",
        ),
        ("leda", "Leda", "female", "Calm and soothing"),
        ("puck", "Puck", "male", "Energetic and youthful"),
        ("charon", "Charon", "male", "Deep and authoritative"),
        ("fenrir", "Fenrir", "male", "Strong and bold"),
        ("orus", "Orus", "male", "Warm and resonant"),
        ("zephyr", "Zephyr", "neutral", "Light and airy"),
    ]
    .into_iter()
    .map(|(id, name, gender, description)| TtsCatalogVoice {
        id,
        name,
        labels: BTreeMap::from([("gender", gender), ("description", description)]),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_engines_have_built_in_models() {
        assert!(!tts_catalog_models(AudioProviderKind::Kokoro).is_empty());
        assert_eq!(
            tts_catalog_models(AudioProviderKind::FishSpeech)[0].id,
            "server-default"
        );
        for kind in [
            AudioProviderKind::GeminiTts,
            AudioProviderKind::Elevenlabs,
            AudioProviderKind::FishTts,
            AudioProviderKind::OpenAiTts,
        ] {
            assert!(tts_catalog_models(kind).is_empty());
        }
    }

    #[test]
    fn exposes_only_the_exact_built_in_gemini_voices() {
        let voices = tts_catalog_voices(AudioProviderKind::GeminiTts);
        assert_eq!(voices.len(), 10);
        assert_eq!(voices[0].id, "kore");
        assert_eq!(voices[0].labels["gender"], "female");
        assert_eq!(voices.last().expect("last voice").id, "zephyr");
        assert!(tts_catalog_voices(AudioProviderKind::Elevenlabs).is_empty());
    }
}
