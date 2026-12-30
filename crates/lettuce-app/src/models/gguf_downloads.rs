//! GGUF models downloaded from Hugging Face: the folder they go to, the
//! pinned install of a model with its projector and MTP draft model, and the
//! llama.cpp model registered once they are on disk.

use std::path::{Path, PathBuf};

use lettuce_model_hub::{HfBrowseError, HfResource, ModelOffload, PinnedArtifact};
use lettuce_models::{
    ModelImportRepository, ModelLookup, ModelProfile, ProviderAccount, ProviderAccountRepository,
    ProviderProtocol,
};
use lettuce_settings::{DeviceSettings, SecretStore};
use lettuce_types::TimestampMillis;
use serde_json::{Map, Value, json};

use crate::{
    ArtifactInstallPlan, ArtifactSource, HuggingFaceBrowser, LOCAL_LLAMA_PROVIDER_KIND,
    LOCAL_LLAMA_PROVIDER_LABEL, ModelFileCoordinator, ModelFileError, PlannedArtifact,
};

/// Where GGUF downloads go: the device's chosen folder, else
/// `<app folder>/models/gguf`.
#[must_use]
pub fn llm_models_root(device: &DeviceSettings, app_folder: &Path) -> PathBuf {
    device
        .llm_models_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| app_folder.join("models").join("gguf"), PathBuf::from)
}

/// Where image models go: `image` below the chosen models folder, else
/// `<app folder>/models/image`.
#[must_use]
pub fn image_models_root(device: &DeviceSettings, app_folder: &Path) -> PathBuf {
    device
        .llm_models_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map_or_else(
            || app_folder.join("models").join("image"),
            |dir| PathBuf::from(dir).join("image"),
        )
}

/// The image model folders: the one in use and, when the models folder was
/// moved, the app's own one whose files stay in use.
#[must_use]
pub fn image_model_roots(device: &DeviceSettings, app_folder: &Path) -> Vec<PathBuf> {
    let configured = image_models_root(device, app_folder);
    let default = app_folder.join("models").join("image");
    if configured == default {
        vec![configured]
    } else {
        vec![configured, default]
    }
}

/// The files of one GGUF install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufDownload {
    pub model_id: String,
    pub model_file: String,
    pub mmproj_file: Option<String>,
    pub mtp_file: Option<String>,
    pub dflash_file: Option<String>,
}

impl GgufDownload {
    fn filenames(&self) -> Vec<&str> {
        std::iter::once(self.model_file.as_str())
            .chain(self.mmproj_file.as_deref())
            .chain(self.mtp_file.as_deref())
            .chain(self.dflash_file.as_deref())
            .collect()
    }

    fn local_segments(&self, filename: &str) -> Vec<String> {
        std::iter::once(self.model_id.replace('/', "--"))
            .chain(filename.split('/').map(str::to_owned))
            .collect()
    }

    /// The file name without `.gguf`, else the repository name.
    #[must_use]
    pub fn default_display_name(&self) -> String {
        let logical = lettuce_model_hub::GgufShardName::parse(&self.model_file)
            .map(|shard| shard.display_name());
        let base = logical
            .as_deref()
            .unwrap_or(&self.model_file)
            .rsplit('/')
            .next()
            .unwrap_or(&self.model_file);
        let name = base
            .len()
            .checked_sub(5)
            .and_then(|end| {
                base.get(end..)
                    .filter(|extension| extension.eq_ignore_ascii_case(".gguf"))
                    .and_then(|_| base.get(..end))
            })
            .unwrap_or(base);
        if !name.is_empty() {
            return name.to_owned();
        }
        match self.model_id.rsplit('/').next() {
            Some(short) if !short.is_empty() => short.to_owned(),
            _ => self.model_id.clone(),
        }
    }

    /// Where the installed files are below `root`.
    #[must_use]
    pub fn installed(&self, root: &Path) -> InstalledGguf {
        let path = |filename: &str| self.path(root, filename).to_string_lossy().into_owned();
        InstalledGguf {
            model_path: path(&self.model_file),
            mmproj_path: self.mmproj_file.as_deref().map(path),
            mtp_path: self.mtp_file.as_deref().map(path),
            dflash_path: self.dflash_file.as_deref().map(path),
        }
    }

    /// Where `filename` of this download lands below `root`.
    #[must_use]
    pub fn path(&self, root: &Path, filename: &str) -> PathBuf {
        self.local_segments(filename)
            .iter()
            .fold(root.to_path_buf(), |path, segment| path.join(segment))
    }
}

impl HuggingFaceBrowser {
    /// A download client signed in with the saved token, for gated
    /// repositories.
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn download_client<S: SecretStore + ?Sized>(
        secrets: &S,
    ) -> Result<lettuce_network::ArtifactDownloadClient, HfBrowseError> {
        let client = lettuce_network::ArtifactDownloadClient::new().map_err(|error| {
            HfBrowseError::Message(format!("Failed to build download client: {error}"))
        })?;
        match Self::saved_token(secrets).await? {
            Some(token) => client
                .with_hugging_face_token(token, lettuce_model_hub::HUGGING_FACE_ENDPOINT)
                .map_err(|error| {
                    HfBrowseError::Message(format!("Failed to build download client: {error}"))
                }),
            None => Ok(client),
        }
    }

    /// The download pinned to `revision` (the repository's current one when
    /// absent), with sizes and digests, below `root`.
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn gguf_install_plan<S: SecretStore + ?Sized>(
        &self,
        secrets: &S,
        root: &Path,
        download: &GgufDownload,
        revision: Option<&str>,
    ) -> Result<ArtifactInstallPlan, HfBrowseError> {
        let token = Self::saved_token(secrets).await?;
        let request = match revision
            .map(str::trim)
            .filter(|revision| !revision.is_empty())
        {
            Some(revision) => {
                lettuce_model_hub::model_revision_pin_request(&download.model_id, revision)
            }
            None => lettuce_model_hub::model_pin_request(&download.model_id),
        };
        let response = self.get(&request, token.as_ref()).await.map_err(|error| {
            HfBrowseError::offline(format!("Failed to fetch model detail: {error}"))
        })?;
        if let Some(error) = lettuce_model_hub::access_error(
            response.status,
            HfResource::Model,
            &download.model_id,
            token.is_some(),
        ) {
            return Err(error);
        }
        if !(200..300).contains(&response.status) {
            return Err(lettuce_model_hub::status_error(
                response.status,
                &download.model_id,
                token.is_some(),
                format!(
                    "Model not found ({}): {}",
                    lettuce_network::status_text(response.status),
                    download.model_id
                ),
            ));
        }
        let pinned = lettuce_model_hub::pinned_gguf_files(
            &download.model_id,
            &response.body,
            &download.filenames(),
        )?;
        if pinned.files.iter().any(|file| {
            lettuce_model_hub::GgufShardName::parse(&file.path).is_some()
                && file.sha256.as_ref().is_none_or(|digest| {
                    digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        }) {
            return Err(HfBrowseError::Message(
                "Every split model part requires a SHA-256 digest before download.".to_owned(),
            ));
        }
        let artifacts = pinned
            .files
            .into_iter()
            .map(|file| {
                let source = ArtifactSource::HuggingFace {
                    repository: download.model_id.clone(),
                    revision: pinned.revision.clone(),
                    path: file.path.clone(),
                };
                PlannedArtifact {
                    artifact: PinnedArtifact {
                        source_identity: source.identity(),
                        local_segments: download.local_segments(&file.path),
                        byte_size: file.size,
                        sha256: file.sha256,
                    },
                    source,
                }
            })
            .collect();
        Ok(ArtifactInstallPlan {
            install_id: format!("hf-gguf:{}:{}", download.model_id, download.model_file),
            root: root.to_path_buf(),
            artifacts,
        })
    }
}

/// How a downloaded GGUF model is set up, as chosen when it was queued.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GgufModelSetup {
    pub gpu_policy: Option<lettuce_contracts::HfGpuPolicy>,
    pub display_name: Option<String>,
    pub context_length: Option<u64>,
    pub kv_type: Option<String>,
    pub offload_kqv: Option<bool>,
    pub gpu_layers: Option<u32>,
    pub total_layers: Option<u32>,
    pub model_offload: ModelOffload,
    /// The model file carries its own MTP head.
    pub mtp_bundled: bool,
}

/// The installed files of a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledGguf {
    pub model_path: String,
    pub mmproj_path: Option<String>,
    pub mtp_path: Option<String>,
    pub dflash_path: Option<String>,
}

impl GgufModelSetup {
    fn advanced_model_settings(&self, installed: &InstalledGguf) -> Map<String, Value> {
        let gpu_layers = match self.model_offload {
            ModelOffload::Cpu => Some(0),
            ModelOffload::Gpu | ModelOffload::Mixed => self.gpu_layers,
            ModelOffload::Auto => None,
        };
        // A legacy GPU count at the block count means full offload. Keep
        // partial placements exact even when only the output stays on CPU.
        let cpu_layers = gpu_layers
            .zip(self.total_layers)
            .filter(|(gpu, total)| *gpu > 0 && gpu < total)
            .map(|(gpu, total)| total - gpu);
        let context_length = self
            .context_length
            .filter(|length| *length > 0)
            .unwrap_or(8192);
        let settings = json!({
            "maxOutputTokens": 2048,
            "contextLength": context_length,
            "llamaKvType": self.kv_type.as_deref().filter(|kv| !kv.is_empty()).unwrap_or("q8_0"),
            "llamaGpuLayers": gpu_layers.filter(|_| cpu_layers.is_none()),
            "llamaCpuLayers": cpu_layers,
            "llamaMultiGpuEnabled": self.gpu_policy.as_ref().map(|policy| policy.multi_gpu_enabled),
            "llamaGpuDeviceIds": self.gpu_policy.as_ref().map(|policy| &policy.gpu_device_ids),
            "llamaSingleGpuDeviceId": self.gpu_policy.as_ref().and_then(|policy| policy.single_gpu_device_id),
            "llamaGpuDistributionMode": self.gpu_policy.as_ref().and_then(|policy| policy.distribution.as_deref()),
            "llamaGpuManualLayers": self.gpu_policy.as_ref().map(|policy| policy.manual_layers.iter().map(|layer| json!({ "deviceId": layer.device_id, "layers": layer.layers })).collect::<Vec<_>>()),
            "llamaPriorityVramLimitBytes": self.gpu_policy.as_ref().and_then(|policy| policy.priority_vram_limit_bytes),
            "llamaOffloadKqv": self.offload_kqv,
            "llamaMmprojPath": installed.mmproj_path,
            "llamaMtpEnabled": (installed.mtp_path.is_some() || self.mtp_bundled).then_some(true),
            "llamaMtpModelPath": installed.mtp_path,
            "llamaDflashEnabled": installed.dflash_path.is_some().then_some(true),
            "llamaDflashModelPath": installed.dflash_path,
        });
        match settings {
            Value::Object(settings) => settings,
            _ => Map::new(),
        }
    }
}

/// The managed llama.cpp account, created or re-enabled.
pub fn local_llama_account<R>(
    repository: &R,
    now: TimestampMillis,
) -> Result<ProviderAccount, ModelFileError>
where
    R: ModelLookup + ProviderAccountRepository + ?Sized,
{
    crate::models::local_provider_accounts::LocalModelProvider::LlamaCpp
        .ensure_account(repository, now)
        .map_err(Into::into)
}

/// A llama.cpp model already using `model_path`, the oldest first.
pub fn llama_model_for_path<R>(
    repository: &R,
    model_path: &str,
) -> Result<Option<ModelProfile>, ModelFileError>
where
    R: lettuce_models::ModelCatalog + ?Sized,
{
    let llama_accounts = repository
        .provider_accounts()?
        .into_iter()
        .filter(|account| account.protocol == ProviderProtocol::LlamaCpp)
        .map(|account| account.id)
        .collect::<Vec<_>>();
    Ok(repository.model_profiles()?.into_iter().find(|profile| {
        profile.external_model_id == model_path
            && llama_accounts.contains(&profile.provider_account_id)
    }))
}

/// Adds the downloaded model as a llama.cpp chat model: image input when it
/// has a projector, MTP when it has a draft model or carries its own head.
/// Reuse an existing profile, attaching a newly requested DFlash file
/// without replacing the user's other model settings.
pub fn register_downloaded_gguf<R>(
    repository: &R,
    root: &Path,
    download: &GgufDownload,
    setup: &GgufModelSetup,
    now: TimestampMillis,
) -> Result<ModelProfile, ModelFileError>
where
    R: lettuce_models::ModelCatalog
        + ModelLookup
        + ModelImportRepository
        + lettuce_models::ModelProfileRepository
        + ProviderAccountRepository
        + ?Sized,
{
    let installed = download.installed(root);
    if let Some(mut existing) = llama_model_for_path(repository, &installed.model_path)? {
        let llama = &mut existing.config.llama_cpp;
        if let Some(path) = installed.dflash_path
            && (llama.dflash_model_path.as_ref() != Some(&path)
                || llama.dflash_enabled != Some(true))
        {
            llama.dflash_enabled = Some(true);
            llama.dflash_model_path = Some(path);
            existing.updated_at = now.max(existing.updated_at);
            let revision = existing.revision;
            return Ok(lettuce_models::ModelProfileRepository::upsert(
                repository,
                existing,
                Some(revision),
            )?);
        }
        return Ok(existing);
    }
    local_llama_account(repository, now)?;
    let input_scopes = if installed.mmproj_path.is_some() {
        vec!["text".to_owned(), "image".to_owned()]
    } else {
        vec!["text".to_owned()]
    };
    ModelFileCoordinator::new(repository)
        .create(
            lettuce_transfer::ImportedModel {
                name: installed.model_path.clone(),
                provider_id: LOCAL_LLAMA_PROVIDER_KIND.to_owned(),
                provider_label: LOCAL_LLAMA_PROVIDER_LABEL.to_owned(),
                display_name: setup
                    .display_name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| download.default_display_name()),
                input_scopes,
                output_scopes: vec!["text".to_owned()],
                advanced_model_settings: setup.advanced_model_settings(&installed),
            },
            now,
        )
        .map(|imported| imported.profile)
}

#[cfg(test)]
mod tests {
    use lettuce_models::ModelProfileRepository;
    use lettuce_settings::InMemorySecretStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn download() -> GgufDownload {
        GgufDownload {
            model_id: "org/Model-GGUF".to_owned(),
            model_file: "Q4/Model-Q4_K_M.GGUF".to_owned(),
            mmproj_file: Some("mmproj-F16.gguf".to_owned()),
            mtp_file: None,
            dflash_file: None,
        }
    }

    #[tokio::test]
    async fn a_download_is_pinned_below_the_models_folder() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).await.expect("read");
            assert!(
                String::from_utf8_lossy(&buffer[..read])
                    .starts_with("GET /api/models/org/Model-GGUF?blobs=true ")
            );
            let body = r#"{"sha": "d24c4cf2a0cd98a42f23467e27e3d76ee9438b8e", "siblings": [
                {"rfilename": "Q4/Model-Q4_K_M.GGUF", "size": 9, "lfs": {"size": 9, "sha256": "aa"}},
                {"rfilename": "mmproj-F16.gguf", "size": 4, "lfs": {"size": 4, "sha256": "bb"}}
            ]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.expect("write");
        });
        let browser = HuggingFaceBrowser::with_endpoint(
            lettuce_network::JsonClient::new().expect("client"),
            format!("http://{address}"),
        );
        let root = Path::new("/models");
        let plan = browser
            .gguf_install_plan(&InMemorySecretStore::default(), root, &download(), None)
            .await
            .expect("plan");
        assert_eq!(
            plan.install_id,
            "hf-gguf:org/Model-GGUF:Q4/Model-Q4_K_M.GGUF"
        );
        assert_eq!(plan.total_bytes(), 13);
        assert_eq!(
            plan.artifacts[0].artifact.local_segments,
            ["org--Model-GGUF", "Q4", "Model-Q4_K_M.GGUF"]
        );
        assert_eq!(
            plan.artifacts[1].artifact.source_identity,
            "hf:org/Model-GGUF@d24c4cf2a0cd98a42f23467e27e3d76ee9438b8e/mmproj-F16.gguf"
        );
    }

    #[test]
    fn a_finished_download_becomes_a_local_llama_model() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let database = backend.database();
        let root = Path::new("/models");
        let setup = GgufModelSetup {
            model_offload: ModelOffload::Cpu,
            mtp_bundled: true,
            ..GgufModelSetup::default()
        };
        let profile =
            register_downloaded_gguf(database, root, &download(), &setup, TimestampMillis::new(5))
                .expect("model");
        assert_eq!(profile.display_name, "Model-Q4_K_M");
        assert_eq!(
            lettuce_settings::GlobalSettingsStore::load(database)
                .expect("settings")
                .default_model_profile_id,
            Some(profile.id)
        );
        assert_eq!(
            profile.external_model_id,
            download()
                .path(root, "Q4/Model-Q4_K_M.GGUF")
                .to_string_lossy()
        );
        let llama = &profile.config.llama_cpp;
        assert_eq!(llama.gpu_layers, Some(0));
        assert_eq!(llama.mtp_enabled, Some(true));
        assert_eq!(
            llama.mmproj_path.as_deref(),
            Some(
                download()
                    .path(root, "mmproj-F16.gguf")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(profile.config.chat_parameters.context_length, Some(8192));
        assert_eq!(
            profile.config.capabilities.input_modalities.image,
            lettuce_models::CapabilityStatus::Supported
        );
        let with_draft = GgufDownload {
            dflash_file: Some("draft/dflash.gguf".into()),
            ..download()
        };
        let attached =
            register_downloaded_gguf(database, root, &with_draft, &setup, TimestampMillis::new(6))
                .expect("attach draft to an existing model");
        assert_eq!(attached.id, profile.id);
        assert_eq!(attached.config.llama_cpp.mtp_enabled, Some(true));
        assert_eq!(attached.config.llama_cpp.dflash_enabled, Some(true));
        assert_eq!(
            attached.config.llama_cpp.dflash_model_path,
            with_draft.installed(root).dflash_path
        );
        let mixed = GgufModelSetup {
            display_name: Some("Mine".to_owned()),
            context_length: Some(32768),
            kv_type: Some("q4_0".to_owned()),
            gpu_layers: Some(20),
            model_offload: ModelOffload::Mixed,
            ..GgufModelSetup::default()
        };
        let reused = register_downloaded_gguf(
            database,
            root,
            &GgufDownload {
                mmproj_file: None,
                ..download()
            },
            &mixed,
            TimestampMillis::new(6),
        )
        .expect("same file");
        assert_eq!(
            reused, attached,
            "legacy created a second model for every completed download of the same file"
        );
        let again = register_downloaded_gguf(
            database,
            root,
            &GgufDownload {
                model_file: "Model-Q8_0.gguf".to_owned(),
                mmproj_file: None,
                ..download()
            },
            &mixed,
            TimestampMillis::new(7),
        )
        .expect("second model");
        assert_ne!(again.id, profile.id);
        assert_eq!(again.provider_account_id, profile.provider_account_id);
        assert_eq!(again.display_name, "Mine");
        assert_eq!(again.config.llama_cpp.gpu_layers, Some(20));
        let partial = register_downloaded_gguf(
            database,
            root,
            &GgufDownload {
                model_file: "partial.gguf".to_owned(),
                ..download()
            },
            &GgufModelSetup {
                gpu_layers: Some(32),
                total_layers: Some(33),
                ..mixed.clone()
            },
            TimestampMillis::new(8),
        )
        .expect("partial model");
        let stored = ModelProfileRepository::get(database, partial.id)
            .expect("get")
            .expect("stored")
            .config
            .llama_cpp;
        assert_eq!(stored.gpu_layers, None);
        assert_eq!(stored.cpu_layers, Some(1));
        assert_eq!(again.config.llama_cpp.mtp_enabled, None);
        assert_eq!(
            ModelProfileRepository::get(database, again.id)
                .expect("get")
                .expect("stored")
                .config
                .chat_parameters
                .context_length,
            Some(32768)
        );
    }
    #[tokio::test]
    async fn split_install_pins_all_parts_as_one_job_and_requires_every_sha256() {
        for with_hashes in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let address = listener.local_addr().expect("address");
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer).await.expect("request");
                let siblings: Vec<_> = (1..=2).map(|index| {
                    let mut file = json!({"rfilename":format!("nested/model-Q8_0-{index:05}-of-00002.gguf"),"size":index*10,"blobId":"c".repeat(40)});
                    if with_hashes { file["lfs"] = json!({"size":index*10,"sha256":"a".repeat(64)}); }
                    file
                }).collect();
                let body = json!({"sha":"b".repeat(40),"siblings":siblings}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            });
            let browser = HuggingFaceBrowser::with_endpoint(
                lettuce_network::JsonClient::new().expect("client"),
                format!("http://{address}"),
            );
            let download = GgufDownload {
                model_id: "org/model".to_owned(),
                model_file: "nested/model-Q8_0-00001-of-00002.gguf".to_owned(),
                mmproj_file: None,
                mtp_file: None,
                dflash_file: None,
            };
            let result = browser
                .gguf_install_plan(
                    &InMemorySecretStore::default(),
                    Path::new("/models"),
                    &download,
                    None,
                )
                .await;
            if !with_hashes {
                assert!(result.is_err());
                continue;
            }
            let plan = result.expect("complete pinned install");
            assert_eq!(plan.artifacts.len(), 2);
            assert_eq!(plan.total_bytes(), 30);
            assert!(plan.artifacts.iter().all(|part| {
                part.artifact
                    .sha256
                    .as_ref()
                    .is_some_and(|digest| digest.len() == 64)
            }));
            assert_eq!(
                plan.install_id,
                "hf-gguf:org/model:nested/model-Q8_0-00001-of-00002.gguf"
            );
            assert!(
                download
                    .installed(Path::new("/models"))
                    .model_path
                    .ends_with("nested/model-Q8_0-00001-of-00002.gguf")
            );
            assert_eq!(download.default_display_name(), "model-Q8_0");
        }
    }
}
