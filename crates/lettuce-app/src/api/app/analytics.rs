//! Anonymous app start and exit events, sent to Aptabase.

use std::sync::Arc;
use std::time::Duration;

use lettuce_contracts::{self as dto, ApiError};
use lettuce_network::{JsonAuth, JsonClient, JsonSecretHeader, RequestPolicy, TlsPolicy};
use lettuce_settings::{DeviceUiStateStore, GlobalSettingsStore, HeaderName, SecretValue};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::settings_error;
use crate::api::ApiContext;

const EVENTS_PATH: &str = "/api/v0/events";
const RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);
const EXIT_BUDGET: Duration = Duration::from_secs(3);
const MIGRATION_KEY: &str = "legacyMigration";

type ContextSource = Box<dyn Fn() -> Option<Arc<ApiContext>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    key: String,
    endpoint: String,
}

impl Target {
    fn parse(key: &str) -> Option<Self> {
        let key = key.trim();
        let mut parts = key.split('-');
        let (Some(_), Some(region), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let endpoint = match region {
            "EU" => "https://eu.aptabase.com",
            "US" => "https://us.aptabase.com",
            "DEV" => "http://localhost:3000",
            _ => return None,
        };
        Some(Self {
            key: key.to_owned(),
            endpoint: endpoint.to_owned(),
        })
    }

    fn configured() -> Option<Self> {
        option_env!("APTABASE_KEY").and_then(Self::parse)
    }
}

pub(super) fn available() -> bool {
    Target::configured().is_some()
}

fn migration_pending(context: &ApiContext) -> Result<bool, ApiError> {
    let state = context
        .backend()
        .database()
        .load_device_ui_state()
        .map_err(settings_error)?;
    if matches!(
        state.get(MIGRATION_KEY).and_then(Value::as_str),
        Some("declined" | "migrated")
    ) {
        return Ok(false);
    }
    Ok(!matches!(
        super::legacy_state::detect(context)?,
        dto::LegacyState::Absent
    ))
}

fn permitted(context: &ApiContext) -> Result<Option<TlsPolicy>, ApiError> {
    let database = context.backend().database();
    let stored = GlobalSettingsStore::load(database).map_err(settings_error)?;
    if !stored.settings.analytics_enabled || migration_pending(context)? {
        return Ok(None);
    }
    context
        .backend()
        .tls_policy()
        .map(Some)
        .map_err(settings_error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Done,
    Retry,
}

/// One launch of the app, reported as `app_started` and `app_exited`.
pub struct Analytics {
    target: Target,
    context: ContextSource,
    session: String,
    system: Value,
    user_agent: String,
    started: Mutex<Option<Value>>,
}

impl std::fmt::Debug for Analytics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Analytics").finish_non_exhaustive()
    }
}

impl Analytics {
    /// `None` when this build has no valid Aptabase key.
    pub fn new(
        engine_name: &str,
        engine_version: &str,
        context: impl Fn() -> Option<Arc<ApiContext>> + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        Some(Self::with_target(
            Target::configured()?,
            engine_name,
            engine_version,
            Box::new(context),
        ))
    }

    fn with_target(
        target: Target,
        engine_name: &str,
        engine_version: &str,
        context: ContextSource,
    ) -> Arc<Self> {
        let identity = lettuce_platform::system_identity();
        let user_agent = format!(
            "{}/{} {engine_name}/{engine_version} {}",
            identity.os_name, identity.os_version, identity.locale
        )
        .chars()
        .filter(|character| character.is_ascii_graphic() || *character == ' ')
        .collect::<String>()
        .trim()
        .to_owned();
        let session = chrono::Utc::now().timestamp().unsigned_abs() * 100_000_000
            + u64::from(rand::random::<u32>() % 100_000_000);
        let mut analytics = Self {
            target,
            context,
            session: session.to_string(),
            system: json!({
                "isDebug": cfg!(debug_assertions),
                "osName": identity.os_name,
                "osVersion": identity.os_version,
                "locale": identity.locale,
                "engineName": engine_name,
                "engineVersion": engine_version,
                "appVersion": crate::app_version(env!("CARGO_PKG_VERSION")),
                "sdkVersion": concat!("lettuceai@", env!("CARGO_PKG_VERSION")),
            }),
            user_agent,
            started: Mutex::new(None),
        };
        let started = analytics.event("app_started");
        *analytics.started.get_mut() = Some(started);
        Arc::new(analytics)
    }

    fn event(&self, name: &str) -> Value {
        json!({
            "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "sessionId": self.session,
            "eventName": name,
            "systemProps": self.system,
            "props": null,
        })
    }

    fn permission(&self) -> Option<TlsPolicy> {
        let context = (self.context)()?;
        permitted(&context).unwrap_or_else(|error| {
            tracing::debug!(message = %error.message, "the analytics setting could not be read");
            None
        })
    }

    async fn send(&self, tls: &TlsPolicy, events: &[Value]) -> Delivery {
        let request = || {
            let body = serde_json::to_vec(events).ok()?;
            let auth = JsonAuth::Header {
                name: HeaderName::new("App-Key").ok()?,
                value: SecretValue::new(self.target.key.as_str()).ok()?,
            };
            let user_agent = JsonSecretHeader {
                name: HeaderName::new("User-Agent").ok()?,
                value: SecretValue::new(self.user_agent.as_str()).ok()?,
            };
            Some((JsonClient::with_tls(tls).ok()?, body, auth, user_agent))
        };
        let Some((client, body, auth, user_agent)) = request() else {
            return Delivery::Done;
        };
        match client
            .post_json(
                &self.target.endpoint,
                EVENTS_PATH,
                body,
                &[],
                auth,
                vec![user_agent],
                RequestPolicy::PROBE,
            )
            .await
        {
            Ok(response) if response.status >= 500 => Delivery::Retry,
            Ok(response) => {
                if !(200..300).contains(&response.status) {
                    tracing::warn!(status = response.status, "analytics events were refused");
                }
                Delivery::Done
            }
            Err(_) => Delivery::Retry,
        }
    }

    /// Delivers the start event, waiting while analytics is off or the
    /// server is unreachable.
    pub async fn run(self: Arc<Self>) {
        let mut delay = RETRY_DELAY;
        loop {
            {
                let mut started = self.started.lock().await;
                let Some(event) = started.as_ref() else {
                    return;
                };
                let analytics = Arc::clone(&self);
                let permission = tokio::task::spawn_blocking(move || analytics.permission())
                    .await
                    .unwrap_or_default();
                if let Some(tls) = permission {
                    let delivery = self.send(&tls, std::slice::from_ref(event)).await;
                    if delivery == Delivery::Done {
                        *started = None;
                        return;
                    }
                    delay = (delay * 2).min(MAX_RETRY_DELAY);
                } else {
                    delay = RETRY_DELAY;
                }
            }
            tokio::time::sleep(delay).await;
        }
    }

    /// Reads the setting now, while the database is open; the returned
    /// future then delivers the exit event within a few seconds or gives up.
    pub fn finish(self: &Arc<Self>) -> impl Future<Output = ()> + Send + use<> {
        let permission = self.permission();
        let analytics = Arc::clone(self);
        async move {
            let Some(tls) = permission else {
                return;
            };
            let deliver = async {
                let mut started = analytics.started.lock().await;
                let events: Vec<Value> = started
                    .take()
                    .into_iter()
                    .chain([analytics.event("app_exited")])
                    .collect();
                analytics.send(&tls, &events).await
            };
            if tokio::time::timeout(EXIT_BUDGET, deliver).await.is_err() {
                tracing::debug!("the exit event was not delivered in time");
            }
        }
    }
}

#[cfg(test)]
#[path = "analytics_tests.rs"]
mod tests;
