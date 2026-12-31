//! Provider accounts and user-configured model profiles.

#![deny(unsafe_op_in_unsafe_fn)]

mod capabilities;
mod llama_resolution;
mod local_provider;
mod local_runtime;
mod model_paths;
mod parameters;
mod resolution;

pub use capabilities::*;
pub use llama_resolution::*;
pub use local_provider::*;
pub use local_runtime::*;
pub use model_paths::*;
pub use parameters::*;
pub use resolution::*;

use lettuce_settings::{HeaderName, SecretOwnerId, SecretRef};
use lettuce_types::{
    CharacterId, GroupId, ModelProfileId, ProviderAccountId, Revision, TimestampMillis,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;

const MAX_PROVIDER_KIND_BYTES: usize = 128;
const MAX_PROVIDER_ENDPOINT_BYTES: usize = 4096;
const MAX_PROVIDER_PATH_BYTES: usize = 1024;
const MAX_PROVIDER_QUERY_PARAMETER_BYTES: usize = 128;
const MAX_WIRE_ROLE_BYTES: usize = 64;
const MAX_JSON_PATH_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    OpenAiCompatible,
    Anthropic,
    Gemini,
    Ollama,
    LlamaCpp,
    StableDiffusion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretHeader {
    pub name: HeaderName,
    pub secret_ref: SecretRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[expect(
    clippy::large_enum_variant,
    reason = "accounts are few and read whole; boxing would break the struct patterns"
)]
pub enum ProviderConfig {
    Standard,
    Custom(CustomProviderConfig),
    #[serde(rename = "comfyui")]
    ComfyUi(ComfyUiConfig),
    Ollama(OllamaConfig),
}

/// An Ollama account's settings beyond the standard ones (`sproutEnabled` /
/// `sproutUrl` / `sproutApiKey` in the credential config).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OllamaConfig {
    #[serde(default)]
    pub sprout: Option<SproutConfig>,
}

/// The Sprout hardware probe next to a remote Ollama server; its API key is
/// the account's `SproutApiKey` secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SproutConfig {
    pub enabled: bool,
    pub url: String,
    #[serde(default)]
    pub api_key_ref: Option<SecretRef>,
}

impl ProviderConfig {
    /// The account's Sprout probe when it is switched on and has a URL.
    #[must_use]
    pub fn active_sprout(&self) -> Option<&SproutConfig> {
        match self {
            Self::Ollama(OllamaConfig {
                sprout: Some(sprout),
            }) if sprout.enabled && !sprout.url.trim().is_empty() => Some(sprout),
            _ => None,
        }
    }
}

/// The API-format ComfyUI workflows a ComfyUI account runs (`txt2imgWorkflow`
/// / `img2imgWorkflow` in the credential config).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComfyUiConfig {
    #[serde(default)]
    pub txt2img_workflow: Option<String>,
    #[serde(default)]
    pub img2img_workflow: Option<String>,
}

const MAX_COMFYUI_WORKFLOW_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;

/// The custom (OpenAI- or Anthropic-format) provider settings.
/// `models_path` being `None` means model fetching is disabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomProviderConfig {
    pub chat_path: String,
    pub models_path: Option<String>,
    #[serde(default)]
    pub model_list: CustomModelList,
    pub streaming: bool,
    pub auth: CustomAuth,
    #[serde(default)]
    pub roles: CustomRoles,
    #[serde(default = "default_true")]
    pub merge_same_role_messages: bool,
    #[serde(default)]
    pub send_chat_template_kwargs: bool,
    #[serde(default)]
    pub tool_choice_mode: CustomToolChoiceMode,
    #[serde(default)]
    pub image: CustomImageConfig,
}

/// OpenAI-style image routes, with configurable JSON response paths and
/// provider-specific request parameters. Authentication is shared with chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CustomImageConfig {
    pub generation_path: String,
    pub edit_path: Option<String>,
    pub edit_format: CustomImageEditFormat,
    pub list_path: Option<JsonPath>,
    pub url_path: Option<JsonPath>,
    pub b64_path: Option<JsonPath>,
    pub extra_body: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomImageEditFormat {
    #[default]
    Multipart,
    JsonDataUrls,
}

impl Default for CustomImageConfig {
    fn default() -> Self {
        Self {
            generation_path: "/v1/images/generations".into(),
            edit_path: Some("/v1/images/edits".into()),
            edit_format: CustomImageEditFormat::Multipart,
            list_path: Some(JsonPath::new("data").expect("static path")),
            url_path: Some(JsonPath::new("url").expect("static path")),
            b64_path: Some(JsonPath::new("b64_json").expect("static path")),
            extra_body: Default::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

impl Default for CustomProviderConfig {
    fn default() -> Self {
        Self {
            chat_path: "/v1/chat/completions".to_owned(),
            models_path: None,
            model_list: CustomModelList::default(),
            streaming: true,
            auth: CustomAuth::Header {
                name: HeaderName::new("x-api-key").expect("static header name"),
            },
            roles: CustomRoles::default(),
            merge_same_role_messages: true,
            send_chat_template_kwargs: false,
            tool_choice_mode: CustomToolChoiceMode::Auto,
            image: CustomImageConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CustomRoles {
    pub system: Option<WireRole>,
    pub user: Option<WireRole>,
    pub assistant: Option<WireRole>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CustomToolChoiceMode {
    #[default]
    Auto,
    Required,
    None,
    Omit,
    Passthrough,
}

/// Dotted JSON paths used to read a custom provider's model list response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomModelList {
    pub list_path: JsonPath,
    pub id_path: JsonPath,
    pub display_name_path: Option<JsonPath>,
    pub description_path: Option<JsonPath>,
    pub context_length_path: Option<JsonPath>,
}

impl Default for CustomModelList {
    fn default() -> Self {
        Self {
            list_path: JsonPath::new("data").expect("static path"),
            id_path: JsonPath::new("id").expect("static path"),
            display_name_path: Some(JsonPath::new("name").expect("static path")),
            description_path: Some(JsonPath::new("description").expect("static path")),
            context_length_path: None,
        }
    }
}

/// A bounded wire role name for custom provider role remapping.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct WireRole(String);

impl WireRole {
    pub fn new(value: impl Into<String>) -> Result<Self, WireRoleError> {
        let value = value.into();
        if value.is_empty() || value.len() > MAX_WIRE_ROLE_BYTES {
            return Err(WireRoleError::InvalidLength);
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(WireRoleError::InvalidCharacter);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for WireRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WireRoleError {
    #[error("wire role has an invalid length")]
    InvalidLength,
    #[error("wire role contains an invalid character")]
    InvalidCharacter,
}

/// A bounded dotted JSON path such as `data`, `models[0].id`, or `result.items`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct JsonPath(String);

impl JsonPath {
    pub fn new(value: impl Into<String>) -> Result<Self, JsonPathError> {
        let value = value.into();
        if value.is_empty() || value.len() > MAX_JSON_PATH_BYTES {
            return Err(JsonPathError::InvalidLength);
        }
        if !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'[' | b']')
        }) {
            return Err(JsonPathError::InvalidCharacter);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for JsonPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum JsonPathError {
    #[error("JSON path has an invalid length")]
    InvalidLength,
    #[error("JSON path contains an invalid character")]
    InvalidCharacter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomAuth {
    Bearer,
    Header { name: HeaderName },
    Query { name: QueryParameterName },
    None,
}

/// A bounded query parameter name for custom provider authentication.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct QueryParameterName(String);

impl QueryParameterName {
    pub fn new(value: impl Into<String>) -> Result<Self, QueryParameterNameError> {
        let value = value.into();
        if value.is_empty() || value.len() > MAX_PROVIDER_QUERY_PARAMETER_BYTES {
            return Err(QueryParameterNameError::InvalidLength);
        }
        if !value.bytes().all(is_query_parameter_byte) {
            return Err(QueryParameterNameError::InvalidCharacter);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for QueryParameterName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

fn is_query_parameter_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!$%'*+-.^_`|~".contains(&byte)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueryParameterNameError {
    #[error("query parameter name has an invalid length")]
    InvalidLength,
    #[error("query parameter name contains an invalid character")]
    InvalidCharacter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderAccount {
    pub id: ProviderAccountId,
    pub secret_owner_id: SecretOwnerId,
    pub provider_kind: String,
    pub protocol: ProviderProtocol,
    pub label: String,
    pub endpoint: Option<String>,
    pub enabled: bool,
    pub streaming_enabled: bool,
    pub allow_invalid_tls: bool,
    pub api_key_ref: Option<SecretRef>,
    pub secret_headers: Vec<SecretHeader>,
    pub config: ProviderConfig,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderConnectionValidationError {
    ProviderKind,
    Endpoint,
    Path,
    Authentication,
    SecretHeaders,
    Workflow,
    Sprout,
}

/// Validates the non-secret connection metadata shared by storage and
/// resolution. Secret values are deliberately outside this contract.
pub fn validate_provider_connection(
    account: &ProviderAccount,
) -> Result<(), ProviderConnectionValidationError> {
    if account.provider_kind.trim().is_empty()
        || account.provider_kind.len() > MAX_PROVIDER_KIND_BYTES
    {
        return Err(ProviderConnectionValidationError::ProviderKind);
    }
    if let Some(endpoint) = account.endpoint.as_deref() {
        validate_endpoint(endpoint)?;
    }
    if let ProviderConfig::ComfyUi(config) = &account.config
        && (!account.provider_kind.eq_ignore_ascii_case("comfyui")
            || [&config.txt2img_workflow, &config.img2img_workflow]
                .into_iter()
                .flatten()
                .any(|workflow| workflow.len() > MAX_COMFYUI_WORKFLOW_BYTES))
    {
        return Err(ProviderConnectionValidationError::Workflow);
    }
    if let ProviderConfig::Ollama(config) = &account.config {
        if !account.provider_kind.eq_ignore_ascii_case("ollama") {
            return Err(ProviderConnectionValidationError::Sprout);
        }
        if let Some(sprout) = &config.sprout {
            let url = sprout.url.trim();
            if !url.is_empty() {
                validate_endpoint(url).map_err(|_| ProviderConnectionValidationError::Sprout)?;
            }
            if sprout.api_key_ref.is_some() && sprout.api_key_ref == account.api_key_ref {
                return Err(ProviderConnectionValidationError::Sprout);
            }
        }
    }
    if let ProviderConfig::Custom(CustomProviderConfig {
        chat_path,
        models_path,
        auth,
        image,
        ..
    }) = &account.config
    {
        if account.endpoint.is_none() {
            return Err(ProviderConnectionValidationError::Endpoint);
        }
        validate_path(chat_path)?;
        validate_path(&image.generation_path)?;
        if let Some(path) = &image.edit_path {
            validate_path(path)?;
        }
        if image.url_path.is_none() && image.b64_path.is_none() {
            return Err(ProviderConnectionValidationError::Path);
        }
        if image.extra_body.len() > 4096
            || serde_json::to_vec(&image.extra_body).map_or(true, |bytes| {
                bytes.len() > lettuce_types::limits::MAX_TEXT_BYTES
            })
        {
            return Err(ProviderConnectionValidationError::Path);
        }
        if let Some(models_path) = models_path {
            validate_path(models_path)?;
        }
        if let CustomAuth::Header { name } = auth
            && is_dangerous_header_name(name)
        {
            return Err(ProviderConnectionValidationError::Authentication);
        }
    }
    validate_secret_headers(account)?;
    Ok(())
}

fn validate_secret_headers(
    account: &ProviderAccount,
) -> Result<(), ProviderConnectionValidationError> {
    let mut names = HashSet::with_capacity(account.secret_headers.len());
    let mut refs = HashSet::with_capacity(account.secret_headers.len());
    for header in &account.secret_headers {
        let normalized_name = header.name.as_str().to_ascii_lowercase();
        if !names.insert(normalized_name)
            || !refs.insert(header.secret_ref)
            || is_dangerous_header_name(&header.name)
            || account
                .api_key_ref
                .is_some_and(|api_key_ref| api_key_ref == header.secret_ref)
        {
            return Err(ProviderConnectionValidationError::SecretHeaders);
        }
    }
    if let ProviderConfig::Ollama(OllamaConfig {
        sprout:
            Some(SproutConfig {
                api_key_ref: Some(sprout_ref),
                ..
            }),
    }) = &account.config
        && refs.contains(sprout_ref)
    {
        return Err(ProviderConnectionValidationError::Sprout);
    }
    Ok(())
}

/// Headers a provider account may not set because the client sends its own.
#[must_use]
pub fn is_dangerous_header_name(name: &HeaderName) -> bool {
    matches_ignore_ascii_case(
        name.as_str(),
        [
            "host",
            "content-length",
            "content-type",
            "transfer-encoding",
            "connection",
            "upgrade",
            "keep-alive",
            "te",
            "trailer",
            "proxy-authorization",
            "proxy-connection",
        ],
    )
}

fn matches_ignore_ascii_case<const N: usize>(value: &str, candidates: [&str; N]) -> bool {
    candidates
        .into_iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

/// Whether a provider (or Sprout) URL passes the connection rules.
#[must_use]
pub fn is_valid_provider_endpoint(endpoint: &str) -> bool {
    validate_endpoint(endpoint).is_ok()
}

fn validate_endpoint(endpoint: &str) -> Result<(), ProviderConnectionValidationError> {
    if endpoint.trim() != endpoint
        || endpoint.is_empty()
        || endpoint.len() > MAX_PROVIDER_ENDPOINT_BYTES
        || endpoint
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        || endpoint.contains(['?', '#'])
    {
        return Err(ProviderConnectionValidationError::Endpoint);
    }
    let Some(scheme_end) = endpoint.find("://") else {
        return Err(ProviderConnectionValidationError::Endpoint);
    };
    if !matches!(
        &endpoint[..scheme_end],
        scheme if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    ) {
        return Err(ProviderConnectionValidationError::Endpoint);
    }
    let authority_start = scheme_end + 3;
    let authority_end = endpoint[authority_start..]
        .find('/')
        .map_or(endpoint.len(), |offset| authority_start + offset);
    let authority = &endpoint[authority_start..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(ProviderConnectionValidationError::Endpoint);
    }
    Ok(())
}

/// A custom provider path: `/route` with an optional fixed query
/// (`?api-version=...`), or a whole `http(s)://` URL that replaces the
/// account endpoint.
fn validate_path(path: &str) -> Result<(), ProviderConnectionValidationError> {
    if path.trim() != path
        || path.is_empty()
        || path.len() > MAX_PROVIDER_PATH_BYTES
        || path.contains('#')
        || path
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(ProviderConnectionValidationError::Path);
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        let authority_start = path.find("://").map_or(0, |index| index + 3);
        let origin_end = path[authority_start..]
            .find(['/', '?'])
            .map_or(path.len(), |index| authority_start + index);
        return validate_endpoint(&path[..origin_end])
            .map_err(|_| ProviderConnectionValidationError::Path);
    }
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    if !route.starts_with('/') || route.starts_with("//") {
        return Err(ProviderConnectionValidationError::Path);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    Chat,
    Image,
    Embedding,
    Speech,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "ModelProfileConfigRecord")]
pub struct ModelProfileConfig {
    #[serde(default)]
    pub chat_parameters: ChatParameterProfile,
    #[serde(default, skip_serializing_if = "FeatureParameters::is_empty")]
    pub feature_parameters: FeatureParameters,
    pub capabilities: ModelCapabilities,
    #[serde(default, skip_serializing_if = "LlamaCppSettings::is_empty")]
    pub llama_cpp: LlamaCppSettings,
    #[serde(default, skip_serializing_if = "StableDiffusionSettings::is_empty")]
    pub stable_diffusion: StableDiffusionSettings,
}

/// The stored shape of [`ModelProfileConfig`]. Configs written before the
/// feature slots existed carry `lorebook_generator_parameters`, which moves to
/// the lorebook generator slot; the raw `legacy_advanced_settings` field is
/// ignored because its keys are migrated from their source.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProfileConfigRecord {
    #[serde(default)]
    chat_parameters: ChatParameterProfile,
    #[serde(default)]
    feature_parameters: FeatureParameters,
    #[serde(default)]
    lorebook_generator_parameters: Option<ChatParameterOverrides>,
    #[serde(default)]
    legacy_advanced_settings: Option<serde::de::IgnoredAny>,
    capabilities: ModelCapabilities,
    #[serde(default)]
    llama_cpp: LlamaCppSettings,
    #[serde(default)]
    stable_diffusion: StableDiffusionSettings,
}

impl From<ModelProfileConfigRecord> for ModelProfileConfig {
    fn from(record: ModelProfileConfigRecord) -> Self {
        let mut feature_parameters = record.feature_parameters;
        if let Some(parameters) = record.lorebook_generator_parameters
            && feature_parameters.lorebook_generator.parameters == ChatParameterOverrides::default()
        {
            feature_parameters.lorebook_generator.parameters = parameters;
        }
        let _ = record.legacy_advanced_settings;
        // `LlamaCppSettings` migrates its own legacy `force_gemma4_reasoning` field.
        Self {
            chat_parameters: record.chat_parameters,
            feature_parameters,
            capabilities: record.capabilities,
            llama_cpp: record.llama_cpp,
            stable_diffusion: record.stable_diffusion,
        }
    }
}

impl ModelProfileConfig {
    /// Validates every parameter group of the profile; capabilities validate
    /// separately.
    pub fn validate_parameters(&self) -> Result<(), ParameterValidationError> {
        self.chat_parameters.validate()?;
        self.feature_parameters.validate()?;
        self.llama_cpp.validate()?;
        self.stable_diffusion.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProfile {
    pub id: ModelProfileId,
    pub provider_account_id: ProviderAccountId,
    pub external_model_id: String,
    pub display_name: String,
    pub kind: ModelKind,
    pub config: ModelProfileConfig,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

/// A typed owner that prevents deleting a model profile still referenced by
/// authored aggregates. This vocabulary deliberately lives in the model
/// domain so storage adapters need not depend on the characters crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ModelDependencyReference {
    CharacterDefault {
        character_id: CharacterId,
    },
    GroupMemberOverride {
        group_id: GroupId,
        character_id: CharacterId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelRepositoryError {
    #[error("record was not found")]
    NotFound,
    #[error("update has a stale revision")]
    StaleRevision,
    #[error("a record with this identity already exists")]
    AlreadyExists,
    #[error("provider account is still used by model profiles")]
    AccountInUse(Vec<ModelProfileId>),
    #[error("model profile is still in use")]
    InUse(Vec<ModelDependencyReference>),
    #[error("provider account does not exist")]
    AccountMissing,
    #[error("stored model data are invalid: {reason}")]
    InvalidData { reason: String },
    #[error("model storage failed: {reason}")]
    Storage { reason: String },
}

/// App-wide model settings underneath every model's own
/// (`advanced_model_settings`), stored with the global settings row and
/// revisioned with it.
pub trait GlobalModelSettingsRepository: Send + Sync {
    fn global_model_settings(&self)
    -> Result<(ModelSettingsLayer, Revision), ModelRepositoryError>;
    fn save_global_model_settings(
        &self,
        settings: ModelSettingsLayer,
        expected_revision: Revision,
        at: TimestampMillis,
    ) -> Result<Revision, ModelRepositoryError>;
}

pub trait ProviderAccountRepository: Send + Sync {
    fn upsert(
        &self,
        account: ProviderAccount,
        expected_revision: Option<Revision>,
    ) -> Result<ProviderAccount, ModelRepositoryError>;
    fn get(&self, id: ProviderAccountId) -> Result<Option<ProviderAccount>, ModelRepositoryError>;
    fn delete(&self, id: ProviderAccountId) -> Result<(), ModelRepositoryError>;
    /// Atomically clears the global default, removes dependent profiles, and
    /// removes the account. Secret cleanup is a separate workflow.
    fn delete_with_profiles(&self, id: ProviderAccountId) -> Result<(), ModelRepositoryError>;
}

/// Finds records by their natural identity, for installers that register
/// the same account or model again (by provider and label, and by model
/// name).
pub trait ModelLookup: Send + Sync {
    fn account_by_kind_and_label(
        &self,
        provider_kind: &str,
        label: &str,
    ) -> Result<Option<ProviderAccount>, ModelRepositoryError>;
    fn profile_by_external_id(
        &self,
        provider_account_id: ProviderAccountId,
        external_model_id: &str,
    ) -> Result<Option<ModelProfile>, ModelRepositoryError>;
}

/// Every provider account and model profile, oldest first like the old
/// settings list (`ORDER BY created_at`), ties by id.
pub trait ModelCatalog: Send + Sync {
    fn provider_accounts(&self) -> Result<Vec<ProviderAccount>, ModelRepositoryError>;
    fn model_profiles(&self) -> Result<Vec<ModelProfile>, ModelRepositoryError>;
}

pub trait ModelProfileRepository: Send + Sync {
    fn upsert(
        &self,
        profile: ModelProfile,
        expected_revision: Option<Revision>,
    ) -> Result<ModelProfile, ModelRepositoryError>;
    fn get(&self, id: ModelProfileId) -> Result<Option<ModelProfile>, ModelRepositoryError>;
    /// Deletes a profile and clears the global default in the same transaction.
    fn delete_and_clear_default(&self, id: ModelProfileId) -> Result<(), ModelRepositoryError>;
}

/// Imports a model and its managed local account atomically, selecting the
/// model as default when none is set. Existing accounts are left unchanged.
pub trait ModelImportRepository: Send + Sync {
    fn import_model_profile(
        &self,
        profile: ModelProfile,
        account: ProviderAccount,
    ) -> Result<ModelProfile, ModelRepositoryError>;
}

#[cfg(test)]
mod tests {
    use super::{
        CustomAuth, CustomProviderConfig, ModelDependencyReference, ModelRepositoryError,
        ProviderAccount, ProviderConfig, ProviderConnectionValidationError, ProviderProtocol,
        QueryParameterName, SecretHeader, validate_provider_connection,
    };
    use lettuce_settings::{HeaderName, SecretOwnerId, SecretRef};
    use lettuce_types::CharacterId;
    use lettuce_types::{ProviderAccountId, Revision, TimestampMillis};

    #[test]
    fn configs_stored_before_the_feature_slots_still_read() {
        let mut stored = serde_json::to_value(super::ModelProfileConfig {
            chat_parameters: Default::default(),
            feature_parameters: Default::default(),
            capabilities: super::ModelCapabilities::default(),
            llama_cpp: Default::default(),
            stable_diffusion: Default::default(),
        })
        .expect("config JSON");
        let object = stored.as_object_mut().expect("object");
        object.insert(
            "lorebook_generator_parameters".into(),
            serde_json::json!({"temperature": {"kind": "set", "value": 0.6}}),
        );
        object.insert(
            "legacy_advanced_settings".into(),
            serde_json::json!({"llamaGpuLayers": 12}),
        );
        let config: super::ModelProfileConfig =
            serde_json::from_value(stored).expect("old config reads");
        assert_eq!(
            config
                .feature_parameters
                .lorebook_generator
                .parameters
                .temperature,
            super::ParameterOverride::Set(0.6)
        );
        let rewritten = serde_json::to_value(&config).expect("rewritten config");
        assert!(rewritten.get("lorebook_generator_parameters").is_none());
        assert_eq!(
            serde_json::from_value::<super::ModelProfileConfig>(rewritten).expect("reread"),
            config
        );
    }

    #[test]
    fn the_legacy_force_gemma4_boolean_migrates_to_the_gemma_prefill() {
        let mut stored = serde_json::to_value(super::ModelProfileConfig {
            chat_parameters: Default::default(),
            feature_parameters: Default::default(),
            capabilities: super::ModelCapabilities::default(),
            llama_cpp: Default::default(),
            stable_diffusion: Default::default(),
        })
        .expect("config JSON");
        stored.as_object_mut().expect("object").insert(
            "llama_cpp".into(),
            serde_json::json!({ "force_gemma4_reasoning": true }),
        );
        let config: super::ModelProfileConfig =
            serde_json::from_value(stored).expect("old config reads");
        assert_eq!(
            config.llama_cpp.reasoning_prefill,
            Some(crate::local_runtime::ForcedReasoningPrefill::Gemma)
        );
        // The legacy boolean never round-trips back into storage.
        let rewritten = serde_json::to_value(&config).expect("rewritten config");
        let llama = rewritten.get("llama_cpp").expect("llama_cpp");
        assert!(llama.get("force_gemma4_reasoning").is_none());
        assert_eq!(
            llama.get("reasoning_prefill"),
            Some(&serde_json::json!("gemma"))
        );
    }

    fn account() -> ProviderAccount {
        ProviderAccount {
            id: ProviderAccountId::new(),
            secret_owner_id: SecretOwnerId::new(),
            provider_kind: "test".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            label: "Test".into(),
            endpoint: Some("https://example.invalid".into()),
            enabled: true,
            streaming_enabled: true,
            allow_invalid_tls: false,
            api_key_ref: Some(SecretRef::new()),
            secret_headers: Vec::new(),
            config: ProviderConfig::Standard,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        }
    }

    #[test]
    fn model_dependencies_are_typed_and_closed() {
        let reference = ModelDependencyReference::CharacterDefault {
            character_id: CharacterId::new(),
        };
        let encoded = serde_json::to_string(&reference).expect("dependency serializes");
        assert_eq!(
            serde_json::from_str::<ModelDependencyReference>(&encoded).expect("dependency decodes"),
            reference
        );
        assert!(serde_json::from_str::<ModelDependencyReference>(
            r#"{"kind":"character_default","id":"00000000-0000-0000-0000-000000000000","extra":true}"#
        )
        .is_err());
        assert_eq!(
            ModelRepositoryError::InUse(vec![reference]).to_string(),
            "model profile is still in use"
        );

        let group_override = ModelDependencyReference::GroupMemberOverride {
            group_id: lettuce_types::GroupId::new(),
            character_id: CharacterId::new(),
        };
        let encoded = serde_json::to_string(&group_override).expect("dependency serializes");
        assert_eq!(
            serde_json::from_str::<ModelDependencyReference>(&encoded).expect("dependency decodes"),
            group_override
        );
        assert!(serde_json::from_str::<ModelDependencyReference>(
            r#"{"kind":"group_member_override","id":{"group_id":"00000000-0000-0000-0000-000000000000","character_id":"00000000-0000-0000-0000-000000000000","extra":true}}"#
        )
        .is_err());
    }

    #[test]
    fn custom_auth_metadata_is_typed_and_exactly_serialized() {
        let header = CustomAuth::Header {
            name: HeaderName::new("X-API-Key").expect("header name"),
        };
        assert_eq!(
            serde_json::to_value(&header).expect("header auth serializes"),
            serde_json::json!({"header": {"name": "X-API-Key"}})
        );
        let query = CustomAuth::Query {
            name: QueryParameterName::new("api_key").expect("query name"),
        };
        assert_eq!(
            serde_json::to_value(&query).expect("query auth serializes"),
            serde_json::json!({"query": {"name": "api_key"}})
        );
        assert_eq!(
            serde_json::from_value::<CustomAuth>(serde_json::json!({
                "query": {"name": "api_key"}
            }))
            .expect("query auth decodes"),
            query
        );
        for name in [
            "", "api key", "api&key", "api=key", "api?key", "api#key", "é",
        ] {
            assert!(
                QueryParameterName::new(name).is_err(),
                "invalid query name should be rejected: {name:?}"
            );
        }
    }

    #[test]
    fn provider_connection_validates_custom_auth_and_secret_header_metadata() {
        let mut account = account();
        account.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: Some("/models".into()),
            streaming: true,
            auth: CustomAuth::Header {
                name: HeaderName::new("X-API-Key").expect("header name"),
            },
            ..Default::default()
        });
        assert!(validate_provider_connection(&account).is_ok());

        account.api_key_ref = None;
        assert!(
            validate_provider_connection(&account).is_ok(),
            "legacy custom.rs left auth off for keyless accounts"
        );
        account.api_key_ref = Some(SecretRef::new());
        account.endpoint = None;
        assert_eq!(
            validate_provider_connection(&account),
            Err(ProviderConnectionValidationError::Endpoint)
        );

        account.endpoint = Some("https://example.invalid".into());
        account.secret_headers = vec![SecretHeader {
            name: HeaderName::new("x-api-key").expect("header name"),
            secret_ref: SecretRef::new(),
        }];
        assert!(
            validate_provider_connection(&account).is_ok(),
            "legacy extra headers override the auth header"
        );

        account.secret_headers = (0..40)
            .map(|index| SecretHeader {
                name: HeaderName::new(format!("x-custom-{index}")).expect("header name"),
                secret_ref: SecretRef::new(),
            })
            .collect();
        assert!(
            validate_provider_connection(&account).is_ok(),
            "legacy did not limit the number of custom headers"
        );
        account.secret_headers.truncate(1);

        account.secret_headers[0].name = HeaderName::new("Host").expect("header name");
        assert_eq!(
            validate_provider_connection(&account),
            Err(ProviderConnectionValidationError::SecretHeaders)
        );

        account.secret_headers = vec![SecretHeader {
            name: HeaderName::new("X-Other").expect("header name"),
            secret_ref: account.api_key_ref.expect("api key ref"),
        }];
        assert_eq!(
            validate_provider_connection(&account),
            Err(ProviderConnectionValidationError::SecretHeaders)
        );

        account.secret_headers[0].secret_ref = SecretRef::new();
        account.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: None,
            streaming: false,
            auth: CustomAuth::Bearer,
            ..Default::default()
        });
        account.secret_headers[0].name = HeaderName::new("AUTHORIZATION").expect("header name");
        assert!(validate_provider_connection(&account).is_ok());
    }

    #[test]
    fn custom_none_allows_missing_api_key_and_custom_paths_remain_required() {
        let mut account = account();
        account.api_key_ref = None;
        account.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: None,
            streaming: false,
            auth: CustomAuth::None,
            ..Default::default()
        });
        assert!(validate_provider_connection(&account).is_ok());

        account.endpoint = None;
        assert_eq!(
            validate_provider_connection(&account),
            Err(ProviderConnectionValidationError::Endpoint)
        );
        account.endpoint = Some("https://example.invalid".into());
        for (path, valid) in [
            ("chat", false),
            ("//chat", false),
            ("/chat#frag", false),
            (" /chat", false),
            (
                "/openai/deployments/d/chat/completions?api-version=2024-10-21",
                true,
            ),
            ("https://other.host/v1/chat/completions", true),
            ("https://user@other.host/chat", false),
        ] {
            account.config = ProviderConfig::Custom(CustomProviderConfig {
                chat_path: path.into(),
                models_path: None,
                streaming: false,
                auth: CustomAuth::None,
                ..Default::default()
            });
            assert_eq!(
                validate_provider_connection(&account).is_ok(),
                valid,
                "{path}"
            );
        }
    }
}
