use crate::descriptor::ProviderDescriptor;

/// Remote connection kinds this crate supports, including image servers.
pub fn provider_descriptors() -> &'static [&'static ProviderDescriptor] {
    &[
        &crate::providers::chutes::DESCRIPTOR,
        &crate::providers::openai::DESCRIPTOR,
        &crate::providers::cerebras::DESCRIPTOR,
        &crate::providers::anthropic::DESCRIPTOR,
        &crate::providers::openrouter::DESCRIPTOR,
        &crate::providers::literouter::DESCRIPTOR,
        &crate::providers::pollinations::DESCRIPTOR,
        &crate::providers::mistral::DESCRIPTOR,
        &crate::providers::deepseek::DESCRIPTOR,
        &crate::providers::nanogpt::DESCRIPTOR,
        &crate::providers::xai::DESCRIPTOR,
        &crate::providers::gemini::DESCRIPTOR,
        &crate::providers::gemini_express::DESCRIPTOR,
        &crate::providers::zai::DESCRIPTOR,
        &crate::providers::moonshot::DESCRIPTOR,
        &crate::providers::featherless::DESCRIPTOR,
        &crate::providers::qwen::DESCRIPTOR,
        &crate::providers::nvidia::DESCRIPTOR,
        &crate::providers::anannas::DESCRIPTOR,
        &crate::providers::groq::DESCRIPTOR,
        &crate::providers::ollama::DESCRIPTOR,
        &crate::providers::lmstudio::DESCRIPTOR,
        &crate::providers::intenserp::DESCRIPTOR,
        &crate::providers::custom::DESCRIPTOR,
        &crate::providers::custom_anthropic::DESCRIPTOR,
        &crate::images::local::COMFYUI,
        &crate::images::local::AUTOMATIC1111,
    ]
}

/// Resolves a canonical kind or one of its aliases.
pub fn provider_descriptor(kind: &str) -> Option<&'static ProviderDescriptor> {
    let kind = kind.trim();
    provider_descriptors().iter().copied().find(|descriptor| {
        descriptor.kind.eq_ignore_ascii_case(kind)
            || descriptor
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(kind))
    })
}

/// The address requests to this provider kind go to: the configured one, or
/// the provider's own.
#[must_use]
pub fn provider_endpoint(kind: &str, configured: Option<&str>) -> Option<String> {
    let descriptor = provider_descriptor(kind)?;
    let endpoint = configured
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .or(descriptor.default_endpoint)?;
    Some(
        if descriptor.kind == crate::providers::gemini::DESCRIPTOR.kind {
            crate::providers::gemini::versioned_endpoint(endpoint).into_owned()
        } else {
            endpoint.trim_end_matches('/').to_owned()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn chats_ask_for_a_key_exactly_when_the_catalog_requires_one() {
        use crate::descriptor::ApiKeyRequirement;
        for descriptor in provider_descriptors() {
            if ["custom", "custom-anthropic"].contains(&descriptor.kind)
                || descriptor.protocol == lettuce_models::ProviderProtocol::StableDiffusion
            {
                continue;
            }
            assert_eq!(
                lettuce_models::chat_requires_api_key(descriptor.kind, descriptor.protocol),
                descriptor.api_key == ApiKeyRequirement::Required,
                "{}",
                descriptor.kind
            );
        }
    }

    #[test]
    fn catalog_kinds_and_aliases_are_unique_and_resolvable() {
        let mut seen = HashSet::new();
        for descriptor in provider_descriptors() {
            assert!(seen.insert(descriptor.kind), "{}", descriptor.kind);
            for alias in descriptor.aliases {
                assert!(seen.insert(alias), "{alias}");
                assert_eq!(
                    provider_descriptor(alias).map(|d| d.kind),
                    Some(descriptor.kind)
                );
            }
            assert_eq!(
                provider_descriptor(descriptor.kind).map(|d| d.kind),
                Some(descriptor.kind)
            );
        }
        assert_eq!(provider_descriptors().len(), 27);
        assert!(provider_descriptor("lettuce-host").is_none());
        assert!(provider_descriptor("lettuce-engine").is_none());
        assert!(provider_descriptor("").is_none());
    }
}
