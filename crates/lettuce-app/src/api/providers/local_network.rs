use std::{
    net::{IpAddr, Ipv6Addr},
    time::Duration,
};

use lettuce_models::ModelCatalog;
use lettuce_speech::{AudioProviderConfig, TtsConfigurationRepository};
use url::{Host, Url};

use crate::api::ApiContext;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether an enabled provider account or a voice provider is served from the
/// local network.
pub async fn uses_local_network(context: &ApiContext) -> bool {
    let endpoints = context
        .blocking(|context| {
            let accounts = context.backend().database().provider_accounts();
            let voices = context.backend().database().list_audio_providers();
            Ok(accounts
                .unwrap_or_default()
                .into_iter()
                .filter(|account| account.enabled)
                .filter_map(|account| account.endpoint)
                .chain(voices.unwrap_or_default().into_iter().filter_map(
                    |voice| match voice.config {
                        AudioProviderConfig::FishSpeech { base_url, .. }
                        | AudioProviderConfig::OpenAiCompatible { base_url, .. } => base_url,
                        _ => None,
                    },
                ))
                .collect::<std::collections::BTreeSet<_>>())
        })
        .await
        .unwrap_or_default();
    let mut lookups = tokio::task::JoinSet::new();
    for endpoint in endpoints {
        lookups.spawn(async move { is_local_network_endpoint(&endpoint).await });
    }
    while let Some(local) = lookups.join_next().await {
        if local.unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Whether a server address is on the local network, also when its name only
/// resolves to a local address. Loopback does not count.
pub async fn is_local_network_endpoint(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint.trim()) else {
        return false;
    };
    let name = match url.host() {
        Some(Host::Ipv4(ip)) => return is_local_network_address(ip.into()),
        Some(Host::Ipv6(ip)) => return is_local_network_address(ip.into()),
        Some(Host::Domain(name)) => name.trim_end_matches('.').to_owned(),
        None => return false,
    };
    if name.eq_ignore_ascii_case("localhost") {
        return false;
    }
    if !name.contains('.') || name.to_ascii_lowercase().ends_with(".local") {
        return true;
    }
    let port = url.port_or_known_default().unwrap_or(443);
    match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((name, port))).await {
        Ok(Ok(mut addresses)) => addresses.any(|address| is_local_network_address(address.ip())),
        _ => false,
    }
}

fn is_local_network_address(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_private() || ip.is_link_local() || (first == 100 && (64..128).contains(&second))
        }
        IpAddr::V6(ip) => ip != Ipv6Addr::LOCALHOST && matches!(ip.segments()[0], 0xfc00..=0xfebf),
    }
}

#[cfg(test)]
mod tests {
    use super::is_local_network_endpoint;

    #[tokio::test]
    async fn only_servers_on_the_local_network_need_access_to_it() {
        for endpoint in [
            "http://192.168.1.164:13305/",
            "http://10.0.0.2",
            "http://172.20.0.4:8000/v1",
            "http://100.101.2.3:11434",
            "http://169.254.1.1",
            "http://[fd00::12]:8080",
            "http://[fe80::1]:8080",
            "http://server.local:1234",
            "http://nas:1234",
        ] {
            assert!(is_local_network_endpoint(endpoint).await, "{endpoint}");
        }
        for endpoint in [
            "http://127.0.0.1:1234",
            "http://localhost:1234",
            "http://[::1]:1234",
            "https://1.1.1.1/v1",
            "http://172.32.0.1",
            "not an address",
        ] {
            assert!(!is_local_network_endpoint(endpoint).await, "{endpoint}");
        }
    }
}
