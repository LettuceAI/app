//! The managed sd-server process and local generation: one server reused
//! while its model, engine build and compute policy stay the same, a native
//! job API polled every 500 ms while a generation runs, and one retry with
//! CPU-offloaded weights after an out-of-memory failure. Local work (a
//! generation, a probe, an upscale) runs one at a time; each call carries its
//! own cancellation and progress, so nothing one call does reaches another.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use lettuce_jobs::handle::CancellationToken;
use lettuce_models::{ProviderProtocol, StableDiffusionCppBinding};
use lettuce_network::{BulkHttpClient, JsonAuth};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use super::fit::{
    DeviceSource, FitDevice, FitEstimate, compute_auto_fit_estimate, file_components,
    manual_backend_specs,
};
use super::layout::{
    ActiveRuntime, DiffusionPaths, InstalledRuntime, effective_active_runtime, installed_runtimes,
    load_compute_policy, runtime_is_installed, server_executable_name,
};
use super::loras::normalize_loras;
use super::output::{
    GenerationProgress, GenerationProgressSink, OutputSegment, OutputSplitter, ProgressThrottle,
    RuntimeOutput, oom_signature_present,
};
use super::payload::{EngineGenerationInput, EngineModelLimits, build_generation_payload};
use super::policy::{
    ComputePolicy, HardwareGpu, RuntimeDevice, apply_policy_budgets, devices_for_policy,
    match_runtime_devices, max_vram_spec, parse_runtime_devices, validate_compute_policy,
};
use super::releases::{RuntimePlatform, runtime_backend};
use crate::{
    ImageError, ImageFailureKind, ImageInput, ImageProviderError, ImageProviderPort,
    LOCAL_DIFFUSION_PROVIDER_KIND, ProviderImage, ProviderImageOutput, ProviderImageRequest,
    diffusion_catalog, runtime_build_number,
};

pub const GENERATION_CANCELLED_MESSAGE: &str = "Local image generation was cancelled.";
pub(super) const DESKTOP_ONLY_MESSAGE: &str =
    "Local stable-diffusion.cpp image generation is desktop-only.";
const READINESS_ATTEMPTS: u32 = 300;
const READINESS_INTERVAL: Duration = Duration::from_secs(1);
/// stable-diffusion.cpp turned `--auto-fit` from a bare flag into an option
/// that takes an `on`/`off` value in PR #2132, first shipped in build
/// `master-962`. Older builds reject the value and newer builds reject the
/// bare flag — passing the bare flag before `--split-mode` makes the new
/// parser swallow `--split-mode` as the missing value and abort. We therefore
/// pick the form from the runtime's build number; an unrecognised tag is
/// treated as a recent build and gets the new `on` form.
const AUTO_FIT_VALUE_MIN_BUILD: u32 = 962;
/// The same PR #2132 (first in build `master-962`) also deprecated the bare
/// `--diffusion-fa` flag in favour of `--flash-attn off,diffusion=on`, which
/// enables flash attention for the diffusion model only. The old flag still
/// works as an alias but prints a deprecation warning, so newer builds use the
/// new form and an unrecognised tag is treated as a recent build.
const FLASH_ATTN_VALUE_MIN_BUILD: u32 = 962;
const POLL_ATTEMPTS: u32 = 1_200;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const DEVICE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// What the engine needs from the rest of the app.
#[async_trait]
pub trait EngineHost: Send + Sync {
    /// The system GPUs with live memory (the llama.cpp device list).
    async fn gpu_devices(&self) -> Result<Vec<HardwareGpu>, String>;
    fn available_memory_bytes(&self) -> Option<u64>;
    /// Unloads the llama.cpp model before the image server starts.
    async fn unload_local_llm(&self) -> Result<(), String>;
}

/// A registered local image model: its diffusion file and the binding the
/// installer stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineModel {
    pub display_name: String,
    pub diffusion_model_path: String,
    pub binding: StableDiffusionCppBinding,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedComputePolicy {
    pub backend: String,
    pub automatic: bool,
    pub available_devices: Vec<FitDevice>,
    pub effective_devices: Vec<FitDevice>,
}

struct ManagedServer {
    key: String,
    base_url: String,
    child: Child,
    output: Arc<RuntimeOutput>,
}

pub(super) enum GenerationJobError {
    Cancelled,
    Rejected(String),
    Failed(String),
    Infrastructure(ImageFailureKind, String),
}

/// Where the running server's console progress goes: the sink of the call
/// that holds the engine's gate, and nothing between calls.
#[derive(Default)]
pub(super) struct ProgressRoute {
    sink: Mutex<Option<Arc<dyn GenerationProgressSink>>>,
}

impl ProgressRoute {
    fn emit(&self, progress: GenerationProgress) {
        let sink = self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink.progress(progress);
        }
    }

    fn attach(self: &Arc<Self>, sink: Option<Arc<dyn GenerationProgressSink>>) -> RouteGuard {
        *self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sink;
        RouteGuard(Arc::clone(self))
    }
}

pub(super) struct RouteGuard(Arc<ProgressRoute>);

impl Drop for RouteGuard {
    fn drop(&mut self) {
        *self
            .0
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// What one local call holds while it runs: the engine's gate and its
/// progress route.
pub(super) struct LocalCall<'a> {
    _gate: tokio::sync::MutexGuard<'a, ()>,
    _route: RouteGuard,
}

pub struct LocalDiffusionEngine {
    paths: RwLock<Arc<DiffusionPaths>>,
    platform: RuntimePlatform,
    pub(super) http: BulkHttpClient,
    pub(super) host: Arc<dyn EngineHost>,
    route: Arc<ProgressRoute>,
    gate: tokio::sync::Mutex<()>,
    server: tokio::sync::Mutex<Option<ManagedServer>>,
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for LocalDiffusionEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalDiffusionEngine")
            .field("paths", &self.paths())
            .finish_non_exhaustive()
    }
}

/// Runs `future` unless `cancellation` fires first, which is `None`.
pub(super) async fn unless_cancelled<T>(
    cancellation: &CancellationToken,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => None,
        value = future => Some(value),
    }
}

pub(super) fn library_path_env(
    command: &mut Command,
    runtime_dir: &Path,
    failure: &str,
) -> Result<(), String> {
    if cfg!(target_os = "linux") {
        let existing = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
        let mut paths = vec![runtime_dir.to_path_buf()];
        paths.extend(std::env::split_paths(&existing));
        let joined = std::env::join_paths(paths).map_err(|error| format!("{failure}: {error}"))?;
        command.env("LD_LIBRARY_PATH", joined);
    }
    Ok(())
}

fn data_url(image: &ImageInput) -> String {
    format!(
        "data:{};base64,{}",
        image.mime_type,
        base64::engine::general_purpose::STANDARD.encode(&image.bytes)
    )
}

/// Whether this engine build expects `--auto-fit on` instead of the bare
/// `--auto-fit` flag. See [`AUTO_FIT_VALUE_MIN_BUILD`].
fn auto_fit_takes_value(runtime_release: &str) -> bool {
    runtime_build_number(runtime_release).is_none_or(|build| build >= AUTO_FIT_VALUE_MIN_BUILD)
}

/// The flash-attention arguments that enable flash attention for the diffusion
/// model, picking the bare `--diffusion-fa` flag or its replacement
/// `--flash-attn off,diffusion=on` based on the build. See
/// [`FLASH_ATTN_VALUE_MIN_BUILD`].
fn diffusion_flash_attn_args(runtime_release: &str) -> &'static [&'static str] {
    if runtime_build_number(runtime_release).is_none_or(|build| build >= FLASH_ATTN_VALUE_MIN_BUILD)
    {
        &["--flash-attn", "off,diffusion=on"]
    } else {
        &["--diffusion-fa"]
    }
}

pub(super) fn split_endpoint(url: &str) -> Option<(&str, &str)> {
    let authority_start = url.find("://")? + 3;
    let path_start = url[authority_start..].find('/')? + authority_start;
    Some((&url[..path_start], &url[path_start..]))
}

fn forward_output<R>(stream: R, output: Arc<RuntimeOutput>, route: Arc<ProgressRoute>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut stream = stream;
        let mut buffer = [0_u8; 4096];
        let mut splitter = OutputSplitter::default();
        let mut throttle = ProgressThrottle::default();
        let handle = |segment: &str, throttle: &mut ProgressThrottle| match output.segment(
            segment,
            throttle,
            Instant::now(),
        ) {
            (OutputSegment::Log(line), _) => {
                tracing::info!(component = "sdcpp_runtime", "{line}");
            }
            (
                OutputSegment::Progress {
                    progress: event,
                    log,
                    ..
                },
                emit,
            ) => {
                if let Some(line) = log {
                    tracing::info!(component = "sdcpp_runtime", "{line}");
                }
                if emit {
                    route.emit(event);
                }
            }
            (OutputSegment::Blank, _) => {}
        };
        loop {
            let read = match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            for segment in splitter.push(&buffer[..read]) {
                handle(&segment, &mut throttle);
            }
        }
        if let Some(segment) = splitter.finish() {
            handle(&segment, &mut throttle);
        }
    });
}

impl LocalDiffusionEngine {
    #[must_use]
    pub fn new(paths: DiffusionPaths, http: BulkHttpClient, host: Arc<dyn EngineHost>) -> Self {
        Self {
            paths: RwLock::new(Arc::new(paths)),
            platform: RuntimePlatform::current(),
            http,
            host,
            route: Arc::new(ProgressRoute::default()),
            gate: tokio::sync::Mutex::new(()),
            server: tokio::sync::Mutex::new(None),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// The folders in use now.
    #[must_use]
    pub fn paths(&self) -> Arc<DiffusionPaths> {
        Arc::clone(
            &self
                .paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Points the engine at other folders (the image models folder moved);
    /// work already running keeps the folders it started with.
    pub fn rebind(&self, paths: DiffusionPaths) {
        *self
            .paths
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(paths);
    }

    #[cfg(test)]
    pub(super) fn report(&self, progress: GenerationProgress) {
        self.route.emit(progress);
    }

    /// Waits for the engine's turn, then holds it with `progress` as the
    /// sink of the server's console progress; `None` when `cancellation`
    /// fires first.
    pub(super) async fn begin_call(
        &self,
        cancellation: &CancellationToken,
        progress: Option<Arc<dyn GenerationProgressSink>>,
    ) -> Option<LocalCall<'_>> {
        let gate = unless_cancelled(cancellation, self.gate.lock()).await?;
        Some(LocalCall {
            _gate: gate,
            _route: self.route.attach(progress),
        })
    }

    #[must_use]
    pub const fn platform(&self) -> RuntimePlatform {
        self.platform
    }

    #[must_use]
    pub fn installed_runtimes(&self) -> Vec<InstalledRuntime> {
        installed_runtimes(&self.paths(), self.platform)
    }

    /// The engine build generation uses: the saved selection, else the first
    /// installed one.
    #[must_use]
    pub fn effective_runtime(&self) -> Option<ActiveRuntime> {
        effective_active_runtime(&self.paths(), &self.installed_runtimes())
    }

    /// The GPUs an engine build reports through `--list-devices`.
    pub async fn runtime_devices(
        &self,
        release: &str,
        asset: &str,
    ) -> Result<Vec<RuntimeDevice>, String> {
        let runtime_dir = self.paths().runtime_root(release, asset);
        let mut command = Command::new(runtime_dir.join(server_executable_name()));
        command
            .current_dir(&runtime_dir)
            .arg("--list-devices")
            .kill_on_drop(true);
        library_path_env(
            &mut command,
            &runtime_dir,
            "Failed to configure engine libraries",
        )?;
        let output = tokio::time::timeout(DEVICE_QUERY_TIMEOUT, command.output())
            .await
            .map_err(|_| "Timed out while asking the selected engine for its devices.".to_owned())?
            .map_err(|error| format!("Failed to query the selected engine devices: {error}"))?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(if detail.is_empty() {
                format!(
                    "The selected engine device query exited with {}.",
                    output.status
                )
            } else {
                format!("The selected engine device query failed: {detail}")
            });
        }
        Ok(parse_runtime_devices(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    /// The engine's GPUs matched to live memory; a CPU build has none.
    pub async fn matched_runtime_devices(
        &self,
        release: &str,
        asset: &str,
    ) -> Result<Vec<FitDevice>, String> {
        let hardware = self.host.gpu_devices().await.inspect_err(|error| {
            tracing::warn!(
                component = "sdcpp_gpu",
                %error,
                "could not read the system GPU inventory for image generation",
            );
        })?;
        let backend = runtime_backend(asset, self.platform).ok_or_else(|| {
            "The selected engine variant is not supported on this platform.".to_owned()
        })?;
        if backend == "cpu" {
            return Ok(Vec::new());
        }
        let devices = self
            .runtime_devices(release, asset)
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    component = "sdcpp_gpu",
                    %error,
                    "the selected engine could not list its GPU devices",
                );
            })?;
        tracing::info!(
            component = "sdcpp_gpu",
            backend,
            system_gpus = ?hardware
                .iter()
                .map(|device| (device.index, device.name.as_str(), device.description.as_str(), device.memory_total, device.memory_free))
                .collect::<Vec<_>>(),
            engine_gpus = ?devices
                .iter()
                .map(|device| (device.name.as_str(), device.description.as_str()))
                .collect::<Vec<_>>(),
            "resolving image GPU inventory",
        );
        match match_runtime_devices(devices, &hardware) {
            Ok(matched) => {
                tracing::info!(
                    component = "sdcpp_gpu",
                    matched = ?matched
                        .iter()
                        .map(|device| (device.id, device.name.as_str()))
                        .collect::<Vec<_>>(),
                    "matched image GPU devices to the system inventory",
                );
                Ok(matched)
            }
            Err(error) => {
                tracing::warn!(
                    component = "sdcpp_gpu",
                    %error,
                    "could not match the engine's GPU devices to the system GPU inventory",
                );
                Err(error.to_string())
            }
        }
    }

    pub async fn resolve_compute_policy(
        &self,
        release: &str,
        asset: &str,
        policy: &ComputePolicy,
    ) -> Result<ResolvedComputePolicy, String> {
        let backend = runtime_backend(asset, self.platform)
            .ok_or_else(|| {
                "The selected engine variant is not supported on this platform.".to_owned()
            })?
            .to_owned();
        let mut available_devices = self.matched_runtime_devices(release, asset).await?;
        validate_compute_policy(policy, &backend, &available_devices).map_err(|error| {
            tracing::warn!(
                component = "sdcpp_gpu",
                %error,
                multi_gpu = policy.multi_gpu_enabled,
                single_gpu_device_id = ?policy.single_gpu_device_id,
                selected_device_ids = ?policy.gpu_device_ids,
                split_mode = policy.split_mode.as_str(),
                available_device_ids = ?available_devices.iter().map(|device| device.id).collect::<Vec<_>>(),
                "the saved compute policy does not fit the resolved GPU inventory",
            );
            error.to_string()
        })?;
        let effective_devices = devices_for_policy(policy, available_devices.clone());
        apply_policy_budgets(policy, &mut available_devices);
        Ok(ResolvedComputePolicy {
            backend,
            automatic: policy.is_automatic(),
            available_devices,
            effective_devices,
        })
    }

    /// The placement estimate for files on disk under a resolved policy.
    #[must_use]
    pub fn estimate_files(
        &self,
        diffusion: &Path,
        text_encoder: Option<&Path>,
        vae: Option<&Path>,
        vision_encoder: Option<&Path>,
        devices: Vec<FitDevice>,
    ) -> FitEstimate {
        let size = |path: Option<&Path>| {
            path.and_then(|path| std::fs::metadata(path).ok())
                .map_or(0, |metadata| metadata.len())
        };
        compute_auto_fit_estimate(
            &file_components(
                size(Some(diffusion)),
                size(text_encoder),
                size(vae),
                size(vision_encoder),
            ),
            devices,
            self.host.available_memory_bytes(),
            DeviceSource::ConfiguredEnginePolicy,
        )
    }

    fn runtime_for(
        &self,
        binding: &StableDiffusionCppBinding,
    ) -> Result<ActiveRuntime, ImageError> {
        match self.effective_runtime() {
            Some(active) => Ok(active),
            None => match (&binding.runtime_release, &binding.runtime_asset) {
                (Some(release), Some(asset)) => Ok(ActiveRuntime {
                    release: release.clone(),
                    asset: asset.clone(),
                }),
                _ => Err(no_runtime_installed()),
            },
        }
    }

    pub(super) async fn ensure_server(
        &self,
        model: &EngineModel,
        runtime: &ActiveRuntime,
        conservative: bool,
        cancellation: &CancellationToken,
    ) -> Result<String, ImageError> {
        if self.stopping(cancellation) {
            return Err(ImageError::cancelled());
        }
        if let Some(profile_id) = model.binding.profile_id.as_deref()
            && let Ok(profile) = diffusion_catalog().profile(profile_id)
        {
            profile.check_runtime(&runtime.release).map_err(|error| {
                ImageError::new(ImageFailureKind::RuntimeIncompatible, error.to_string())
            })?;
        }
        let paths = self.paths();
        let compute_policy = load_compute_policy(&paths, &runtime.release, &runtime.asset);
        let policy_key = serde_json::to_string(&compute_policy).map_err(|error| {
            ImageError::new(
                ImageFailureKind::Other,
                format!("Failed to fingerprint the compute policy: {error}"),
            )
        })?;
        let binding = &model.binding;
        let key = [
            model.diffusion_model_path.as_str(),
            binding.text_encoder_path.as_deref().unwrap_or(""),
            binding.vae_path.as_deref().unwrap_or(""),
            binding.vision_encoder_path.as_deref().unwrap_or(""),
            runtime.release.as_str(),
            runtime.asset.as_str(),
            policy_key.as_str(),
            if conservative { "conservative" } else { "" },
        ]
        .join("|");
        let mut managed = unless_cancelled(cancellation, self.server.lock())
            .await
            .ok_or_else(ImageError::cancelled)?;
        if let Some(server) = managed.as_mut() {
            if server.key == key && server.child.try_wait().ok().flatten().is_none() {
                return Ok(server.base_url.clone());
            }
            server.child.kill().await.ok();
            server.child.wait().await.ok();
            *managed = None;
        }

        unless_cancelled(cancellation, self.host.unload_local_llm())
            .await
            .ok_or_else(ImageError::cancelled)?
            .map_err(|message| ImageError::new(ImageFailureKind::ServerStartFailed, message))?;

        let runtime_dir = paths.runtime_root(&runtime.release, &runtime.asset);
        let executable = runtime_dir.join(server_executable_name());
        if !runtime_is_installed(&paths, &runtime.release, &runtime.asset) {
            return Err(ImageError::new(
                ImageFailureKind::RuntimeNotInstalled,
                format!(
                    "The selected stable-diffusion.cpp runtime is not fully installed: {}",
                    executable.display()
                ),
            ));
        }
        let resolved = unless_cancelled(
            cancellation,
            self.resolve_compute_policy(&runtime.release, &runtime.asset, &compute_policy),
        )
        .await
        .ok_or_else(ImageError::cancelled)?
        .map_err(|message| ImageError::new(ImageFailureKind::ServerStartFailed, message))?;
        let diffusion = PathBuf::from(model.diffusion_model_path.trim());
        let configured = |path: Option<&str>| {
            path.map(str::trim)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        };
        let text_encoder = configured(binding.text_encoder_path.as_deref()).ok_or_else(|| {
            ImageError::new(
                ImageFailureKind::ModelNotConfigured,
                format!(
                    "{} is not fully configured: set the text encoder file in the model editor first.",
                    model.display_name
                ),
            )
        })?;
        let vae = configured(binding.vae_path.as_deref()).ok_or_else(|| {
            ImageError::new(
                ImageFailureKind::ModelNotConfigured,
                format!(
                    "{} is not fully configured: set the VAE file in the model editor first.",
                    model.display_name
                ),
            )
        })?;
        let vision_encoder = configured(binding.vision_encoder_path.as_deref());
        if !diffusion.is_file() {
            return Err(ImageError::new(
                ImageFailureKind::ModelFileMissing,
                format!("Local image model file not found: {}", diffusion.display()),
            ));
        }
        for path in [Some(&text_encoder), Some(&vae), vision_encoder.as_ref()]
            .into_iter()
            .flatten()
        {
            if !path.is_file() {
                return Err(ImageError::new(
                    ImageFailureKind::ModelFileMissing,
                    format!("Local image component is missing: {}", path.display()),
                ));
            }
        }
        let manual_estimate = (!resolved.automatic && !conservative).then(|| {
            self.estimate_files(
                &diffusion,
                Some(&text_encoder),
                Some(&vae),
                vision_encoder.as_deref(),
                resolved.effective_devices.clone(),
            )
        });

        let start_failed =
            |message: String| ImageError::new(ImageFailureKind::ServerStartFailed, message);
        let port = {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|error| {
                    start_failed(format!(
                        "Failed to reserve a local image server port: {error}"
                    ))
                })?;
            listener
                .local_addr()
                .map(|address| address.port())
                .map_err(|error| {
                    start_failed(format!(
                        "Failed to read the local image server port: {error}"
                    ))
                })?
        };
        std::fs::create_dir_all(&paths.loras).map_err(|error| {
            ImageError::storage(format!("Failed to create the local LoRA library: {error}"))
        })?;
        std::fs::create_dir_all(&paths.upscalers).map_err(|error| {
            ImageError::storage(format!(
                "Failed to create the local upscaler library: {error}"
            ))
        })?;
        let mut command = Command::new(&executable);
        command
            .current_dir(&runtime_dir)
            .arg("--diffusion-model")
            .arg(&diffusion)
            .arg("--lora-model-dir")
            .arg(&paths.loras)
            .arg("--hires-upscalers-dir")
            .arg(&paths.upscalers)
            .arg("--listen-ip")
            .arg("127.0.0.1")
            .arg("--listen-port")
            .arg(port.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for arg in diffusion_flash_attn_args(&runtime.release) {
            command.arg(arg);
        }
        command.arg("--llm").arg(&text_encoder);
        command.arg("--vae").arg(&vae);
        if conservative {
            command.arg("--offload-to-cpu");
        } else if let Some(estimate) = &manual_estimate {
            let (backend_spec, params_backend_spec) = manual_backend_specs(estimate);
            command.arg("--backend").arg(backend_spec);
            if let Some(params_backend_spec) = params_backend_spec {
                command.arg("--params-backend").arg(params_backend_spec);
            }
        } else {
            command.arg("--auto-fit");
            if auto_fit_takes_value(&runtime.release) {
                command.arg("on");
            }
        }
        command.arg("--split-mode").arg(&compute_policy.split_mode);
        if let Some(max_vram) = max_vram_spec(&compute_policy, &resolved.effective_devices) {
            command.arg("--max-vram").arg(max_vram);
        }
        if let Some(vision_encoder) = vision_encoder {
            command.arg("--llm_vision").arg(vision_encoder);
        }
        library_path_env(
            &mut command,
            &runtime_dir,
            "Failed to configure stable-diffusion.cpp libraries",
        )
        .map_err(start_failed)?;
        let mut child = command.spawn().map_err(|error| {
            start_failed(format!("Failed to start stable-diffusion.cpp: {error}"))
        })?;
        let output = Arc::new(RuntimeOutput::default());
        if let Some(stdout) = child.stdout.take() {
            forward_output(stdout, Arc::clone(&output), Arc::clone(&self.route));
        }
        if let Some(stderr) = child.stderr.take() {
            forward_output(stderr, Arc::clone(&output), Arc::clone(&self.route));
        }
        let base_url = format!("http://127.0.0.1:{port}");
        let mut ready = false;
        for _ in 0..READINESS_ATTEMPTS {
            if self.stopping(cancellation) {
                discard(&mut child).await;
                return Err(ImageError::cancelled());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(start_failed(format!(
                        "stable-diffusion.cpp exited while loading the model ({status})"
                    )));
                }
                Ok(None) => {}
                Err(error) => {
                    discard(&mut child).await;
                    return Err(start_failed(format!(
                        "Failed to inspect stable-diffusion.cpp: {error}"
                    )));
                }
            }
            let Some(probe) = unless_cancelled(
                cancellation,
                self.http.get(
                    &base_url,
                    "/sdcpp/v1/capabilities",
                    &[],
                    &[],
                    JsonAuth::None,
                    Vec::new(),
                    false,
                ),
            )
            .await
            else {
                discard(&mut child).await;
                return Err(ImageError::cancelled());
            };
            if probe.is_ok_and(|response| (200..300).contains(&response.status)) {
                ready = true;
                break;
            }
            if unless_cancelled(cancellation, tokio::time::sleep(READINESS_INTERVAL))
                .await
                .is_none()
            {
                discard(&mut child).await;
                return Err(ImageError::cancelled());
            }
        }
        if !ready {
            discard(&mut child).await;
            return Err(ImageError::new(
                ImageFailureKind::ServerNotReady,
                "stable-diffusion.cpp did not become ready within five minutes",
            ));
        }
        *managed = Some(ManagedServer {
            key,
            base_url: base_url.clone(),
            child,
            output,
        });
        Ok(base_url)
    }

    /// Whether the work running now should end: its own cancellation or the
    /// app shutting down.
    pub(super) fn stopping(&self, cancellation: &CancellationToken) -> bool {
        cancellation.is_cancelled() || self.shutting_down.load(Ordering::SeqCst)
    }

    /// Runs one local generation; `model` comes from the request's model.
    pub async fn generate_images(
        &self,
        model: &EngineModel,
        request: &ProviderImageRequest,
    ) -> Result<Vec<Vec<u8>>, ImageError> {
        if model.diffusion_model_path.starts_with("sdcpp:") {
            return Err(ImageError::new(
                ImageFailureKind::OutdatedRegistration,
                format!(
                    "This local image model uses an outdated registration. Open the Local Image Generation settings page to refresh it: {}",
                    model.diffusion_model_path
                ),
            ));
        }
        let runtime = self.runtime_for(&model.binding)?;
        let profile = model
            .binding
            .profile_id
            .as_deref()
            .and_then(|id| diffusion_catalog().profile(id).ok());
        let references = request
            .input_images
            .iter()
            .map(data_url)
            .collect::<Vec<_>>();
        let mask = request.mask_image.as_ref().map(data_url);
        let paths = self.paths();
        let loras = normalize_loras(
            &paths.loras,
            &request.loras,
            profile.map(|profile| profile.id.as_str()),
        )
        .map_err(|error| ImageError::new(ImageFailureKind::LoraInvalid, error.to_string()))?;
        let payload = build_generation_payload(
            &EngineGenerationInput {
                prompt: &request.prompt,
                settings: &request.settings,
                size: request.size.as_deref(),
                count: request.count,
                references: &references,
                mask_image: mask.as_deref(),
                loras: &loras,
            },
            EngineModelLimits {
                display_name: &model.display_name,
                max_reference_images: model.binding.max_reference_images,
                requires_reference_image: model.binding.requires_reference_image.unwrap_or(false),
                supports_image_edit: model.binding.supports_image_edit.unwrap_or(false),
            },
            profile,
        )
        .map_err(|error| ImageError::new(ImageFailureKind::InvalidRequest, error.to_string()))?;
        tracing::info!(
            component = "sdcpp",
            model = %model.diffusion_model_path,
            prompt_chars = request.prompt.chars().count(),
            loras = %loras
                .iter()
                .map(|lora| format!(
                    "{}@{}{}",
                    lora.path,
                    lora.multiplier,
                    if lora.is_high_noise { ":high-noise" } else { "" }
                ))
                .collect::<Vec<_>>()
                .join(", "),
            "submitting generation"
        );
        let payload = serde_json::to_vec(&payload).map_err(|error| {
            ImageError::new(
                ImageFailureKind::InvalidRequest,
                format!("Failed to submit local image generation: {error}"),
            )
        })?;
        let automatic_policy =
            load_compute_policy(&paths, &runtime.release, &runtime.asset).is_automatic();
        let cancellation = &request.cancellation;
        let Some(_call) = self
            .begin_call(
                cancellation,
                request
                    .progress
                    .as_ref()
                    .map(|handle| Arc::clone(&handle.0)),
            )
            .await
        else {
            return Err(ImageError::cancelled());
        };
        self.route.emit(GenerationProgress::Starting);
        let mut conservative = false;
        let outcome = loop {
            let base_url = match self
                .ensure_server(model, &runtime, conservative, cancellation)
                .await
            {
                Ok(base_url) => base_url,
                Err(error) => break Err(error),
            };
            match self
                .run_generation_job(&base_url, &payload, cancellation)
                .await
            {
                Ok(images) => break Ok(images),
                Err(GenerationJobError::Cancelled) => break Err(ImageError::cancelled()),
                Err(GenerationJobError::Rejected(message)) => {
                    break Err(ImageError::new(ImageFailureKind::EngineRejected, message));
                }
                Err(GenerationJobError::Infrastructure(kind, message)) => {
                    break Err(ImageError::new(kind, message));
                }
                Err(GenerationJobError::Failed(message)) => {
                    if self.stopping(cancellation) {
                        break Err(ImageError::cancelled());
                    }
                    let tail = self
                        .server
                        .lock()
                        .await
                        .as_ref()
                        .map(|server| server.output.tail())
                        .unwrap_or_default();
                    let oom_detected = oom_signature_present(&tail)
                        || oom_signature_present(std::slice::from_ref(&message));
                    if !conservative && automatic_policy && oom_detected {
                        tracing::info!(
                            component = "sdcpp",
                            "generation ran out of memory; retrying once with CPU-offloaded weights: {message}"
                        );
                        self.route.emit(GenerationProgress::Retrying);
                        self.stop().await;
                        conservative = true;
                        continue;
                    }
                    break Err(ImageError::new(
                        if oom_detected {
                            ImageFailureKind::OutOfMemory
                        } else {
                            ImageFailureKind::EngineFailed
                        },
                        message,
                    ));
                }
            }
        };
        let images = outcome?;
        images
            .iter()
            .map(|image| {
                let encoded = image
                    .get("b64_json")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ImageError::new(
                            ImageFailureKind::EngineFailed,
                            "Local image result is missing image data",
                        )
                    })?;
                base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map_err(|error| {
                        ImageError::new(
                            ImageFailureKind::EngineFailed,
                            format!("Failed to decode base64 image: {error}"),
                        )
                    })
            })
            .collect()
    }

    pub(super) async fn run_generation_job(
        &self,
        base_url: &str,
        payload: &[u8],
        cancellation: &CancellationToken,
    ) -> Result<Vec<Value>, GenerationJobError> {
        if self.stopping(cancellation) {
            return Err(GenerationJobError::Cancelled);
        }
        let response = self
            .http
            .post_json(
                base_url,
                "/sdcpp/v1/img_gen",
                &[],
                payload.to_vec(),
                &[],
                JsonAuth::None,
                Vec::new(),
                false,
            )
            .await
            .map_err(|error| {
                GenerationJobError::Infrastructure(
                    ImageFailureKind::EngineFailed,
                    format!("Failed to submit local image generation: {error}"),
                )
            })?;
        if !(200..300).contains(&response.status) {
            return Err(GenerationJobError::Rejected(format!(
                "stable-diffusion.cpp rejected image generation ({}): {}",
                lettuce_network::status_text(response.status),
                String::from_utf8_lossy(&response.body)
            )));
        }
        let accepted = serde_json::from_slice::<Value>(&response.body).map_err(|error| {
            GenerationJobError::Infrastructure(
                ImageFailureKind::EngineFailed,
                format!("Failed to parse stable-diffusion.cpp job response: {error}"),
            )
        })?;
        let engine_job_id = accepted
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let no_poll_url = || {
            GenerationJobError::Infrastructure(
                ImageFailureKind::EngineFailed,
                "stable-diffusion.cpp response did not include a poll URL".to_owned(),
            )
        };
        let poll_url = accepted
            .get("poll_url")
            .and_then(Value::as_str)
            .ok_or_else(no_poll_url)?;
        let poll_url = if poll_url.starts_with("http://") || poll_url.starts_with("https://") {
            poll_url.to_owned()
        } else {
            format!("{base_url}{poll_url}")
        };
        let (poll_endpoint, poll_path) = split_endpoint(&poll_url).ok_or_else(no_poll_url)?;

        let mut announced_generating = false;
        let mut cancel_requested = false;
        for _ in 0..POLL_ATTEMPTS {
            if cancel_requested {
                tokio::time::sleep(POLL_INTERVAL).await;
            } else if unless_cancelled(cancellation, tokio::time::sleep(POLL_INTERVAL))
                .await
                .is_none()
                || self.shutting_down.load(Ordering::SeqCst)
            {
                cancel_requested = true;
                if !self
                    .cancel_engine_job(base_url, engine_job_id.as_deref())
                    .await
                {
                    return Err(GenerationJobError::Cancelled);
                }
                continue;
            }
            let response = match self
                .http
                .get(
                    poll_endpoint,
                    poll_path,
                    &[],
                    &[],
                    JsonAuth::None,
                    Vec::new(),
                    false,
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    if self.stopping(cancellation) {
                        return Err(GenerationJobError::Cancelled);
                    }
                    return Err(GenerationJobError::Failed(format!(
                        "Failed to poll local image generation: {error}"
                    )));
                }
            };
            if !(200..300).contains(&response.status) {
                return Err(GenerationJobError::Failed(format!(
                    "stable-diffusion.cpp job polling failed with status {}",
                    lettuce_network::status_text(response.status)
                )));
            }
            let job = serde_json::from_slice::<Value>(&response.body).map_err(|error| {
                GenerationJobError::Infrastructure(
                    ImageFailureKind::EngineFailed,
                    format!("Failed to parse local image job: {error}"),
                )
            })?;
            match job.get("status").and_then(Value::as_str) {
                Some("queued") => {
                    self.route.emit(GenerationProgress::Queued {
                        queue_position: job.get("queue_position").and_then(Value::as_u64),
                    });
                }
                Some("generating" | "running") => {
                    if !announced_generating {
                        announced_generating = true;
                        self.route.emit(GenerationProgress::Generating);
                    }
                }
                Some("completed") => {
                    if cancel_requested {
                        return Err(GenerationJobError::Cancelled);
                    }
                    return job
                        .pointer("/result/images")
                        .and_then(Value::as_array)
                        .cloned()
                        .ok_or_else(|| {
                            GenerationJobError::Failed(
                                "Local image job completed without images".to_owned(),
                            )
                        });
                }
                Some("cancelled") => {
                    if self.stopping(cancellation) {
                        return Err(GenerationJobError::Cancelled);
                    }
                    let message = job
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Local image generation was cancelled by the engine");
                    return Err(GenerationJobError::Failed(message.to_owned()));
                }
                Some("failed") => {
                    if cancel_requested {
                        return Err(GenerationJobError::Cancelled);
                    }
                    let message = job
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Local image generation failed");
                    return Err(GenerationJobError::Failed(message.to_owned()));
                }
                other => {
                    return Err(GenerationJobError::Infrastructure(
                        ImageFailureKind::EngineFailed,
                        format!("Unknown stable-diffusion.cpp job status: {other:?}"),
                    ));
                }
            }
        }
        Err(GenerationJobError::Infrastructure(
            ImageFailureKind::EngineTimedOut,
            "Local image generation timed out after ten minutes".to_owned(),
        ))
    }

    /// Cancels the engine's own job: `true` when the engine accepted it (its
    /// poll then reports the end), otherwise the server is stopped to abort
    /// the work and `false` is returned.
    pub(super) async fn cancel_engine_job(
        &self,
        base_url: &str,
        engine_job_id: Option<&str>,
    ) -> bool {
        if let Some(job_id) = engine_job_id {
            let cancelled = self
                .http
                .post_json(
                    base_url,
                    &format!("/sdcpp/v1/jobs/{job_id}/cancel"),
                    &[],
                    Vec::new(),
                    &[],
                    JsonAuth::None,
                    Vec::new(),
                    false,
                )
                .await
                .is_ok_and(|response| (200..300).contains(&response.status));
            if cancelled {
                tracing::info!(component = "sdcpp", "cancelled local image job {job_id}");
                self.route.emit(GenerationProgress::Cancelled);
                return true;
            }
        }
        tracing::info!(
            component = "sdcpp",
            "stopping stable-diffusion.cpp to abort the running generation"
        );
        self.stop().await;
        self.route.emit(GenerationProgress::Cancelled);
        false
    }

    /// Whether a local call (a generation, a probe or an upscale) holds the
    /// engine's turn right now; a cached idle server does not count.
    pub fn call_active(&self) -> bool {
        self.gate.try_lock().is_err()
    }

    /// Whether a managed server is cached, idle or not.
    pub async fn server_running(&self) -> bool {
        self.server.lock().await.is_some()
    }

    /// Stops the managed server (engine switch, delete, compute policy
    /// changes, cancellation and the out-of-memory retry).
    pub async fn stop(&self) {
        let mut managed = self.server.lock().await;
        if let Some(mut server) = managed.take() {
            server.child.kill().await.ok();
            server.child.wait().await.ok();
        }
    }

    /// Stops the server before a llama.cpp request; a failed kill fails that
    /// request.
    pub async fn stop_for_llama(&self) -> Result<(), String> {
        let mut managed = self.server.lock().await;
        if let Some(server) = managed.as_mut() {
            server
                .child
                .kill()
                .await
                .map_err(|error| format!("Failed to stop stable-diffusion.cpp: {error}"))?;
            server.child.wait().await.ok();
        }
        *managed = None;
        Ok(())
    }

    /// Refuses new servers and ends the work running now at its next step.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub async fn shutdown(&self) {
        self.stop().await;
    }
}

async fn discard(child: &mut Child) {
    child.kill().await.ok();
    child.wait().await.ok();
}

pub(super) fn no_runtime_installed() -> ImageError {
    ImageError::new(
        ImageFailureKind::RuntimeNotInstalled,
        "No stable-diffusion.cpp engine build is installed. Install an engine in the Local Image Generation settings first.",
    )
}

#[async_trait]
impl ImageProviderPort for LocalDiffusionEngine {
    async fn generate(
        &self,
        request: ProviderImageRequest,
    ) -> Result<ProviderImageOutput, ImageProviderError> {
        if request.account.protocol != ProviderProtocol::StableDiffusion
            || !request
                .account
                .provider_kind
                .eq_ignore_ascii_case(LOCAL_DIFFUSION_PROVIDER_KIND)
        {
            return Err(ImageProviderError::Unsupported(
                request.account.provider_kind.clone(),
            ));
        }
        if cfg!(any(target_os = "android", target_os = "ios")) {
            return Err(ImageProviderError::Engine(ImageError::new(
                ImageFailureKind::LocalUnsupported,
                DESKTOP_ONLY_MESSAGE,
            )));
        }
        if request.cancellation.is_cancelled() {
            return Err(ImageProviderError::Cancelled);
        }
        let model = EngineModel {
            display_name: request.model_display_name.clone(),
            diffusion_model_path: request.external_model_id.clone(),
            binding: request.settings.cpp.clone(),
        };
        match self.generate_images(&model, &request).await {
            Ok(images) => Ok(ProviderImageOutput {
                images: images
                    .into_iter()
                    .map(|bytes| ProviderImage {
                        bytes,
                        declared_mime_type: Some("image/png".to_owned()),
                        text: None,
                    })
                    .collect(),
                usage: None,
            }),
            Err(error) if error.is_cancelled() => Err(ImageProviderError::Cancelled),
            Err(error) => Err(ImageProviderError::Engine(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use lettuce_jobs::handle::CancellationToken;
    use lettuce_models::{
        ProviderAccount, ProviderConfig, StableDiffusionLora, StableDiffusionSettings,
    };
    use lettuce_settings::SecretOwnerId;
    use lettuce_types::{
        JobId, ModelProfileId, OperationId, ProviderAccountId, Revision, TimestampMillis,
    };

    use super::super::layout::{DiffusionPaths, write_runtime_manifest};
    use super::super::releases::RuntimeAsset;
    use super::*;

    #[test]
    fn auto_fit_takes_value_tracks_the_build_that_added_the_on_off_value() {
        // PR #2132 shipped in master-962: that build and everything newer take
        // the value, older builds keep the bare flag.
        assert!(auto_fit_takes_value("master-962"));
        assert!(auto_fit_takes_value("master-995"));
        assert!(!auto_fit_takes_value("master-961"));
        // An unrecognised tag is assumed to be a recent build.
        assert!(auto_fit_takes_value("latest"));
    }

    #[test]
    fn diffusion_flash_attn_args_track_the_build_that_deprecated_the_bare_flag() {
        // PR #2132 (master-962) replaced `--diffusion-fa` with the per-module
        // `--flash-attn off,diffusion=on` form.
        assert_eq!(
            diffusion_flash_attn_args("master-962"),
            ["--flash-attn", "off,diffusion=on"]
        );
        assert_eq!(
            diffusion_flash_attn_args("master-995"),
            ["--flash-attn", "off,diffusion=on"]
        );
        assert_eq!(diffusion_flash_attn_args("master-961"), ["--diffusion-fa"]);
        // An unrecognised tag is assumed to be a recent build.
        assert_eq!(
            diffusion_flash_attn_args("latest"),
            ["--flash-attn", "off,diffusion=on"]
        );
    }

    #[derive(Default)]
    struct Host {
        devices: StdMutex<Vec<HardwareGpu>>,
        unloads: StdMutex<u32>,
    }

    #[async_trait]
    impl EngineHost for Host {
        async fn gpu_devices(&self) -> Result<Vec<HardwareGpu>, String> {
            Ok(self.devices.lock().expect("devices").clone())
        }

        fn available_memory_bytes(&self) -> Option<u64> {
            None
        }

        async fn unload_local_llm(&self) -> Result<(), String> {
            *self.unloads.lock().expect("unloads") += 1;
            Ok(())
        }
    }

    #[derive(Default)]
    struct Progress(StdMutex<Vec<GenerationProgress>>);

    impl GenerationProgressSink for Progress {
        fn progress(&self, progress: GenerationProgress) {
            self.0.lock().expect("progress").push(progress);
        }
    }

    fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        (
            u32::from_be_bytes(bytes[16..20].try_into().expect("width")),
            u32::from_be_bytes(bytes[20..24].try_into().expect("height")),
        )
    }

    #[tokio::test]
    #[ignore = "needs a legacy app folder with an sd.cpp engine archive and FLUX.2 Klein 4B in LETTUCE_SD_APP_DIR"]
    async fn generates_with_the_real_engine_and_a_klein_lora() {
        let Ok(app_dir) = std::env::var("LETTUCE_SD_APP_DIR") else {
            return;
        };
        let app_dir = PathBuf::from(app_dir);
        let archive_dir = std::fs::read_dir(app_dir.join("downloads/sdcpp"))
            .expect("engine downloads")
            .flatten()
            .map(|entry| entry.path())
            .max()
            .expect("an engine release");
        let archive = std::fs::read_dir(&archive_dir)
            .expect("release folder")
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|extension| extension == "zip"))
            .expect("engine archive");
        let release = archive_dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("release")
            .to_owned();
        let asset = archive
            .file_name()
            .and_then(|name| name.to_str())
            .expect("asset")
            .to_owned();
        let root = std::env::temp_dir().join(format!("sd-engine-{}", OperationId::new()));
        let paths = DiffusionPaths::legacy_layout(&root, app_dir.join("models/image"));
        let build = paths.runtime_root(&release, &asset);
        write_runtime_manifest(
            &build,
            &RuntimeAsset {
                name: asset.clone(),
                backend: "vulkan".to_owned(),
                bytes: 1,
                sha256: None,
                download_url: String::new(),
                dependencies: Vec::new(),
            },
        )
        .expect("manifest");
        super::super::layout::extract_runtime_archive(&archive, &asset, &build).expect("extract");
        std::fs::create_dir_all(&paths.loras).expect("loras");
        std::fs::copy(
            app_dir.join("models/loras/Flux-Klein-4B-Art_10.safetensors"),
            paths.loras.join("Flux-Klein-4B-Art_10.safetensors"),
        )
        .expect("copy LoRA");

        let host = Arc::new(Host::default());
        let progress = Arc::new(Progress::default());
        let engine = LocalDiffusionEngine::new(
            paths.clone(),
            BulkHttpClient::new().expect("client"),
            Arc::clone(&host) as Arc<dyn EngineHost>,
        );
        let devices = engine
            .runtime_devices(&release, &asset)
            .await
            .expect("engine devices");
        *host.devices.lock().expect("devices") = devices
            .iter()
            .enumerate()
            .map(|(index, device)| HardwareGpu {
                index,
                name: device.name.clone(),
                description: device.description.clone(),
                memory_total: 8 << 30,
                memory_free: 6 << 30,
            })
            .collect();

        let catalog = diffusion_catalog();
        let (profile, variant) = catalog
            .find_variant("flux-2-klein-4b", "q4-0")
            .expect("klein");
        let components = profile.components(variant);
        let path_of = |role| {
            components
                .iter()
                .find(|component| component.role == role)
                .map(|component| paths.component_path(component).display().to_string())
        };
        let binding = StableDiffusionCppBinding {
            profile_id: Some(profile.id.clone()),
            variant_id: Some(variant.id.clone()),
            text_encoder_path: path_of(crate::DiffusionComponentRole::TextEncoder),
            vae_path: path_of(crate::DiffusionComponentRole::Vae),
            supports_image_edit: Some(true),
            ..StableDiffusionCppBinding::default()
        };
        let request = ProviderImageRequest {
            job_id: JobId::new(),
            model_profile_id: ModelProfileId::new(),
            account: ProviderAccount {
                id: ProviderAccountId::new(),
                secret_owner_id: SecretOwnerId::new(),
                provider_kind: "sdcpp".to_owned(),
                protocol: ProviderProtocol::StableDiffusion,
                label: "stable-diffusion.cpp".to_owned(),
                endpoint: None,
                enabled: true,
                streaming_enabled: false,
                allow_invalid_tls: false,
                api_key_ref: None,
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            external_model_id: path_of(crate::DiffusionComponentRole::DiffusionModel)
                .expect("diffusion"),
            model_display_name: profile.installed_display_name(variant),
            prompt: "a red lighthouse on a cliff at dusk, painterly".to_owned(),
            settings: StableDiffusionSettings {
                cpp: binding,
                seed: Some(7),
                ..StableDiffusionSettings::default()
            },
            loras: vec![StableDiffusionLora {
                path: "Flux-Klein-4B-Art_10.safetensors".to_owned(),
                multiplier: 0.8,
                is_high_noise: false,
                keywords: Vec::new(),
            }],
            input_images: Vec::new(),
            mask_image: None,
            size: Some("512x512".to_owned()),
            quality: None,
            style: None,
            count: 1,
            text_output: false,
            cancellation: CancellationToken::new(),
            progress: Some(crate::ProgressHandle(
                Arc::clone(&progress) as Arc<dyn GenerationProgressSink>
            )),
        };
        let output = engine.generate(request).await.expect("generation");
        assert_eq!(output.images.len(), 1);
        assert_eq!(png_dimensions(&output.images[0].bytes), (512, 512));
        assert_eq!(*host.unloads.lock().expect("unloads"), 1);
        let events = progress.0.lock().expect("progress").clone();
        assert_eq!(events.first(), Some(&GenerationProgress::Starting));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, GenerationProgress::Sampling { .. }))
        );
        let cached = std::fs::read_dir(paths.loras.join(".sdcpp-compat"))
            .expect("compat cache")
            .flatten()
            .map(|entry| entry.path())
            .next()
            .expect("a rewritten LoRA");
        if let Some(legacy) = std::fs::read_dir(app_dir.join("models/loras/.sdcpp-compat"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("Flux-Klein-4B-Art_10-"))
            })
        {
            assert!(
                std::fs::read(&cached).expect("cached") == std::fs::read(legacy).expect("legacy"),
                "the rewritten LoRA must equal legacy's cache byte for byte"
            );
        }
        std::fs::write(
            std::env::temp_dir().join("lettuce-sd-e2e.png"),
            &output.images[0].bytes,
        )
        .ok();
        engine.shutdown().await;
        std::fs::remove_dir_all(root).ok();
    }
}
