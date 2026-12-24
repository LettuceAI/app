//! llama.cpp bindings for the offload planner: the process-wide backend,
//! model metadata, KV geometry and per-unit weights read from a model file,
//! and compute buffers measured without allocating. Results are cached per
//! model path for the life of the process.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use llama_cpp_2::context::params::{KvCacheType, LlamaContextParams};
use llama_cpp_2::gguf::GgufContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::{LlamaModelParams, MemoryProjection};
use llama_cpp_sys_2::llama_flash_attn_type;

use crate::offload::{
    FlashAttentionPolicy, KvCacheGeometry, KvCacheTypes, KvLayerGeometry, LlamaModelMetadata,
    ModelOffloadCosts, OffloadModel, OffloadRequest, SmartGpuOffloadPlan,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlamaRuntimeError {
    #[error("Failed to initialize llama backend: {0}")]
    Backend(String),
    #[error("Failed to cache shared llama backend")]
    BackendCache,
    #[error("Failed to load llama model metadata for smart offload: {0}")]
    ModelLoad(String),
    #[error("llama.cpp metadata cache lock poisoned")]
    CachePoisoned,
}

static SHARED_BACKEND: OnceLock<Result<Arc<LlamaBackend>, LlamaRuntimeError>> = OnceLock::new();

pub fn gguf_tensor_storage(kind: u32) -> Option<(u64, u64)> {
    // GGUF stores u32, while bindgen's C enum is signed on MSVC and unsigned elsewhere.
    let kind = llama_cpp_sys_2::ggml_type::try_from(u64::from(kind)).ok()?;
    if kind >= llama_cpp_sys_2::GGML_TYPE_COUNT {
        return None;
    }
    let block = unsafe { llama_cpp_sys_2::ggml_blck_size(kind) };
    let bytes = unsafe { llama_cpp_sys_2::ggml_type_size(kind) };
    if block <= 0 || bytes == 0 {
        return None;
    }
    Some((u64::try_from(block).ok()?, u64::try_from(bytes).ok()?))
}

/// The process-wide llama.cpp backend; llama.cpp allows one.
pub fn shared_backend() -> Result<Arc<LlamaBackend>, LlamaRuntimeError> {
    SHARED_BACKEND
        .get_or_init(|| {
            LlamaBackend::init()
                .map(Arc::new)
                .map_err(|error| LlamaRuntimeError::Backend(error.to_string()))
        })
        .clone()
}

#[must_use]
pub fn flash_attention_type(policy: FlashAttentionPolicy) -> llama_flash_attn_type {
    match policy {
        FlashAttentionPolicy::Auto => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_AUTO,
        FlashAttentionPolicy::Disabled => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_DISABLED,
        FlashAttentionPolicy::Enabled => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_ENABLED,
    }
}

#[must_use]
pub fn parse_kv_cache_type(value: &str) -> Option<KvCacheType> {
    match value.trim().to_ascii_lowercase().as_str() {
        "f32" => Some(KvCacheType::F32),
        "f16" => Some(KvCacheType::F16),
        "q8_1" => Some(KvCacheType::Q8_1),
        "q8_0" => Some(KvCacheType::Q8_0),
        "q6_k" => Some(KvCacheType::Q6_K),
        "q5_k" => Some(KvCacheType::Q5_K),
        "q5_1" => Some(KvCacheType::Q5_1),
        "q5_0" => Some(KvCacheType::Q5_0),
        "q4_k" => Some(KvCacheType::Q4_K),
        "q4_1" => Some(KvCacheType::Q4_1),
        "q4_0" => Some(KvCacheType::Q4_0),
        "q3_k" => Some(KvCacheType::Q3_K),
        "q2_k" => Some(KvCacheType::Q2_K),
        "iq4_nl" => Some(KvCacheType::IQ4_NL),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProjectionKey {
    model_path_hash: u64,
    n_gpu_layers: u32,
    planned_context: u32,
    n_batch: u32,
    offload_kqv: Option<bool>,
    flash_attention_policy: FlashAttentionPolicy,
    kv_type_hash: u64,
    swa_full: Option<bool>,
}

type Cache<K, V> = OnceLock<Mutex<HashMap<K, V>>>;

static PROJECTION_CACHE: Cache<ProjectionKey, Option<MemoryProjection>> = OnceLock::new();
static KV_GEOMETRY_CACHE: Cache<String, Option<KvCacheGeometry>> = OnceLock::new();
static MODEL_OFFLOAD_COSTS_CACHE: Cache<String, Option<ModelOffloadCosts>> = OnceLock::new();
static MODEL_METADATA_CACHE: Cache<String, LlamaModelMetadata> = OnceLock::new();

fn cache<K, V>(cell: &'static Cache<K, V>) -> &'static Mutex<HashMap<K, V>> {
    cell.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stable_hash(value: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The context shape llama.cpp is asked to project memory for.
#[derive(Clone, Copy, Debug)]
pub struct ProjectionShape<'a> {
    pub n_gpu_layers: u32,
    pub planned_context: u32,
    pub n_batch: u32,
    pub offload_kqv: Option<bool>,
    pub kv_types: KvCacheTypes<'a>,
    pub flash_attention_policy: FlashAttentionPolicy,
    pub swa_full: Option<bool>,
}

/// What llama.cpp would allocate for this shape on the devices and on the
/// host, projected from the model's tensor index without allocating or
/// reading weights, so a metadata-only file projects like the full one.
pub fn project_memory(model_path: &str, shape: ProjectionShape<'_>) -> Option<MemoryProjection> {
    let key = ProjectionKey {
        model_path_hash: stable_hash(model_path),
        n_gpu_layers: shape.n_gpu_layers,
        planned_context: shape.planned_context,
        n_batch: shape.n_batch,
        offload_kqv: shape.offload_kqv,
        flash_attention_policy: shape.flash_attention_policy,
        kv_type_hash: stable_hash(shape.kv_types.label().as_deref().unwrap_or("")),
        swa_full: shape.swa_full,
    };
    if let Some(cached) = cache(&PROJECTION_CACHE).lock().ok()?.get(&key).copied() {
        return cached;
    }

    let mut model_params = LlamaModelParams::default().with_n_gpu_layers(shape.n_gpu_layers);
    let mut context_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(shape.planned_context.max(1)))
        .with_n_batch(shape.n_batch.max(1))
        .with_n_ubatch(shape.n_batch.max(1))
        .with_flash_attention_policy(flash_attention_type(shape.flash_attention_policy));
    if let Some(offload) = shape.offload_kqv {
        context_params = context_params.with_offload_kqv(offload);
    }
    if let Some(swa_full) = shape.swa_full {
        context_params = context_params.with_swa_full(swa_full);
    }
    if let Some(k_type) = shape.kv_types.k.and_then(parse_kv_cache_type) {
        context_params = context_params.with_type_k(k_type);
    }
    if let Some(v_type) = shape.kv_types.v.and_then(parse_kv_cache_type) {
        context_params = context_params.with_type_v(v_type);
    }
    model_params = model_params.with_no_alloc(true);

    let projected = model_params.project_memory(Path::new(model_path), &context_params);

    if let Ok(mut cache) = cache(&PROJECTION_CACHE).lock() {
        cache.insert(key, projected);
    }
    projected
}

/// The device compute buffer llama.cpp would allocate for this shape,
/// projected without allocating memory.
pub fn measure_device_compute_bytes(model_path: &str, shape: ProjectionShape<'_>) -> Option<u64> {
    project_memory(model_path, shape)
        .map(|projection| projection.device_compute)
        .filter(|bytes| *bytes > 0)
}

fn load_kv_geometry_from_model(model: &LlamaModel) -> Option<KvCacheGeometry> {
    let geometry = model.kv_geometry()?;
    KvCacheGeometry::new(
        geometry
            .layers
            .into_iter()
            .map(|layer| KvLayerGeometry {
                n_head_kv: layer.n_head_kv,
                n_embd_head_k: layer.n_embd_head_k,
                n_embd_head_v: layer.n_embd_head_v,
                is_swa: layer.is_swa,
            })
            .collect(),
        geometry.n_swa,
    )
}

/// The model's per-layer KV shape, read when its metadata is first loaded.
pub fn load_kv_geometry(model_path: &str) -> Option<KvCacheGeometry> {
    if let Some(cached) = cache(&KV_GEOMETRY_CACHE)
        .lock()
        .ok()?
        .get(model_path)
        .cloned()
    {
        return cached;
    }
    load_model_metadata(model_path).ok()?;
    cache(&KV_GEOMETRY_CACHE)
        .lock()
        .ok()?
        .get(model_path)
        .cloned()?
}

fn load_offload_costs_uncached(model_path: &str) -> Option<ModelOffloadCosts> {
    let mut tensors = Vec::new();
    let mut names = std::collections::HashSet::new();
    for path in crate::model_files::gguf_model_paths(Path::new(model_path)) {
        let gguf = GgufContext::from_file(&path)?;
        for index in 0..gguf.n_tensors() {
            let name = gguf.tensor_name(index)?.to_owned();
            if !names.insert(name.clone()) {
                return None;
            }
            tensors.push((name, gguf.tensor_size(index)? as u64));
        }
    }
    ModelOffloadCosts::from_tensors(tensors.iter().map(|(name, size)| (name.as_str(), *size)))
}

/// Per-unit weight bytes from the model's GGUF tensor index.
pub fn load_offload_costs(model_path: &str) -> Option<ModelOffloadCosts> {
    if let Some(costs) = cache(&MODEL_OFFLOAD_COSTS_CACHE)
        .lock()
        .ok()?
        .get(model_path)
        .cloned()
    {
        return costs;
    }
    let costs = load_offload_costs_uncached(model_path);
    cache(&MODEL_OFFLOAD_COSTS_CACHE)
        .lock()
        .ok()?
        .insert(model_path.to_string(), costs.clone());
    costs
}

struct GgufAttention {
    key_length: u64,
    value_length: u64,
    shared_kv_layers: u32,
}

fn gguf_attention(model_path: &str, fallback: u64) -> GgufAttention {
    let default = GgufAttention {
        key_length: fallback,
        value_length: fallback,
        shared_kv_layers: 0,
    };
    let Some(gguf) = GgufContext::from_file(Path::new(model_path)) else {
        return default;
    };
    let arch_idx = gguf.find_key("general.architecture");
    if arch_idx < 0 {
        return default;
    }
    let Some(arch) = gguf.val_str(arch_idx) else {
        return default;
    };
    let read = |suffix: &str| -> Option<u32> {
        let idx = gguf.find_key(&format!("{arch}.attention.{suffix}"));
        if idx < 0 {
            return None;
        }
        let value = gguf.val_u32(idx);
        (value > 0).then_some(value)
    };
    GgufAttention {
        key_length: read("key_length").map_or(fallback, u64::from),
        value_length: read("value_length").map_or(fallback, u64::from),
        shared_kv_layers: read("shared_kv_layers").unwrap_or(0),
    }
}

#[derive(Clone, Debug)]
pub struct ModelPreviewData {
    pub metadata: LlamaModelMetadata,
    pub costs: Option<ModelOffloadCosts>,
    pub geometry: Option<KvCacheGeometry>,
}

pub fn load_model_preview(model_path: &str) -> Result<ModelPreviewData, LlamaRuntimeError> {
    let backend = shared_backend()?;
    let model = LlamaModel::load_from_file(
        backend.as_ref(),
        model_path,
        &LlamaModelParams::default()
            .with_n_gpu_layers(0)
            .with_no_alloc(true),
    )
    .map_err(|error| LlamaRuntimeError::ModelLoad(error.to_string()))?;

    let n_embd = u64::try_from(model.n_embd()).unwrap_or(0).max(1);
    let n_head = u64::from(model.n_head()).max(1);
    let implied_head_dim = (n_embd / n_head).max(1);
    let attention = gguf_attention(model_path, implied_head_dim);

    let geometry = load_kv_geometry_from_model(&model)
        .map(|geometry| geometry.with_shared_kv_layers(attention.shared_kv_layers));

    Ok(ModelPreviewData {
        costs: load_offload_costs_uncached(model_path),
        geometry,
        metadata: LlamaModelMetadata {
            model_size_bytes: model.size(),
            layer_count: model.n_layer().max(1),
            nextn_layer_count: model.n_layer_nextn(),
            max_context_length: model.n_ctx_train().max(1),
            n_embd,
            n_head,
            n_head_kv: u64::from(model.n_head_kv()).max(1),
            n_embd_head_k: attention.key_length,
            n_embd_head_v: attention.value_length,
        },
    })
}

fn load_model_metadata_uncached(model_path: &str) -> Result<LlamaModelMetadata, LlamaRuntimeError> {
    let preview = load_model_preview(model_path)?;
    if let Ok(mut geometry) = cache(&KV_GEOMETRY_CACHE).lock() {
        geometry.insert(model_path.to_owned(), preview.geometry);
    }
    if let Ok(mut costs) = cache(&MODEL_OFFLOAD_COSTS_CACHE).lock() {
        costs.insert(model_path.to_owned(), preview.costs);
    }
    Ok(preview.metadata)
}

/// The model's shape, loaded once per path without allocating weights.
pub fn load_model_metadata(model_path: &str) -> Result<LlamaModelMetadata, LlamaRuntimeError> {
    if let Some(metadata) = cache(&MODEL_METADATA_CACHE)
        .lock()
        .map_err(|_| LlamaRuntimeError::CachePoisoned)?
        .get(model_path)
        .copied()
    {
        return Ok(metadata);
    }
    let metadata = load_model_metadata_uncached(model_path)?;
    cache(&MODEL_METADATA_CACHE)
        .lock()
        .map_err(|_| LlamaRuntimeError::CachePoisoned)?
        .insert(model_path.to_string(), metadata);
    Ok(metadata)
}

/// Plans GPU offload for a model file, measuring its compute buffer.
pub fn plan_smart_gpu_offload(
    model_path: &str,
    request: OffloadRequest<'_>,
) -> Result<SmartGpuOffloadPlan, LlamaRuntimeError> {
    let metadata = load_model_metadata(model_path)?;
    let costs = load_offload_costs(model_path);
    let geometry = load_kv_geometry(model_path);
    Ok(crate::offload::plan_smart_gpu_offload(
        OffloadModel {
            metadata,
            costs: costs.as_ref(),
            geometry: geometry.as_ref(),
        },
        request,
        |n_gpu_layers, planned_context| {
            measure_device_compute_bytes(
                model_path,
                ProjectionShape {
                    n_gpu_layers,
                    planned_context,
                    n_batch: request.n_batch,
                    offload_kqv: request.resolved_offload_kqv,
                    kv_types: request.kv_types,
                    flash_attention_policy: request.flash_attention_policy,
                    swa_full: Some(request.swa_full),
                },
            )
        },
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmbeddedTemplateError {
    #[error("llama.cpp model path is empty")]
    EmptyPath,
    #[error("llama.cpp model path not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Backend(#[from] LlamaRuntimeError),
    #[error("Failed to load llama model for embedded template read: {0}")]
    Load(String),
    #[error("No embedded GGUF chat template found: {0}")]
    Missing(String),
    #[error("Failed to decode embedded GGUF chat template: {0}")]
    Decode(String),
}

/// The chat template the model file carries, as the model editor shows it.
/// The model is loaded (on the CPU) because llama.cpp names a template for
/// some models that carry none.
pub fn embedded_chat_template(model_path: &str) -> Result<String, EmbeddedTemplateError> {
    if model_path.trim().is_empty() {
        return Err(EmbeddedTemplateError::EmptyPath);
    }
    if !Path::new(model_path).exists() {
        return Err(EmbeddedTemplateError::NotFound(model_path.to_string()));
    }
    let backend = shared_backend()?;
    let model = LlamaModel::load_from_file(
        backend.as_ref(),
        model_path,
        &LlamaModelParams::default().with_n_gpu_layers(0),
    )
    .map_err(|error| EmbeddedTemplateError::Load(error.to_string()))?;
    let template = model
        .chat_template(None)
        .map_err(|error| EmbeddedTemplateError::Missing(error.to_string()))?;
    template
        .to_string()
        .map_err(|error| EmbeddedTemplateError::Decode(error.to_string()))
}

/// VRAM a bundled MTP draft of this model needs.
pub fn estimate_mtp_gpu_reserve_bytes(
    model_path: &str,
    planned_context: u32,
    n_ubatch: u32,
    kv_types: KvCacheTypes<'_>,
) -> Result<u64, LlamaRuntimeError> {
    let metadata = load_model_metadata(model_path)?;
    Ok(crate::offload::estimate_mtp_gpu_reserve_bytes(
        &metadata,
        load_kv_geometry(model_path).as_ref(),
        planned_context,
        n_ubatch,
        kv_types,
    ))
}

#[cfg(test)]
mod real_model_plan {
    use super::*;

    #[test]
    #[ignore = "needs a local GGUF model in LETTUCE_PLAN_MODEL"]
    fn print_plan_for_real_model() {
        let Ok(path) = std::env::var("LETTUCE_PLAN_MODEL") else {
            return;
        };
        let free_vram: u64 = std::env::var("LETTUCE_PLAN_FREE_VRAM")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(6_759_383_040);
        let ctx: u32 = std::env::var("LETTUCE_PLAN_CTX")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(16_384);
        let bundled = std::env::var("LETTUCE_PLAN_MTP").is_ok();

        let costs = load_offload_costs(&path).expect("unit costs");
        let metadata = load_model_metadata(&path).expect("metadata");
        let geometry = load_kv_geometry(&path);
        println!(
            "units={} layer_count={} head_k={} head_v={}",
            costs.unit_count(),
            metadata.layer_count,
            metadata.n_embd_head_k,
            metadata.n_embd_head_v
        );
        if let Some(geometry) = geometry.as_ref() {
            println!(
                "kv_total@ctx={}",
                geometry.total_bytes(ctx, 512, KvCacheTypes::uniform(Some("q8_0")))
            );
        }
        println!("output unit bytes={}", costs.gpu_bytes(1));
        let plan = plan_smart_gpu_offload(
            &path,
            OffloadRequest {
                available_memory_bytes: Some(32 * 1024 * 1024 * 1024),
                available_vram_bytes: Some(free_vram),
                requested_context: Some(ctx),
                n_batch: 512,
                resolved_offload_kqv: Some(true),
                kv_types: KvCacheTypes::uniform(Some("q8_0")),
                flash_attention_policy: FlashAttentionPolicy::Auto,
                sidecar_vram_reserve_bytes: 0,
                bundled_mtp_draft: bundled,
                swa_full: false,
            },
        )
        .expect("plan");
        println!(
            "PLAN layers={} of {} ctx={} kv={} runtime_reserve={} budget={}",
            plan.estimated_gpu_layers,
            plan.total_layers,
            plan.planned_context,
            plan.estimated_kv_bytes,
            plan.estimated_runtime_reserve_bytes,
            plan.effective_vram_budget_bytes
        );
    }
}

#[cfg(test)]
mod tensor_storage_tests {
    use super::gguf_tensor_storage;

    #[test]
    fn concurrent_callers_share_one_backend() {
        use std::sync::Arc;
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    super::shared_backend().expect("shared backend")
                })
            })
            .collect();
        let instances: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("caller"))
            .collect();
        assert!(
            instances
                .iter()
                .all(|instance| Arc::ptr_eq(instance, &instances[0]))
        );
    }

    #[test]
    fn tensor_storage_reads_float_and_quantized_types() {
        assert_eq!(gguf_tensor_storage(0), Some((1, 4)));
        assert_eq!(gguf_tensor_storage(1), Some((1, 2)));
        assert_eq!(gguf_tensor_storage(2), Some((32, 18)));
        assert_eq!(gguf_tensor_storage(8), Some((32, 34)));
    }

    #[test]
    fn tensor_storage_rejects_out_of_range_types() {
        let count =
            u32::try_from(i64::from(llama_cpp_sys_2::GGML_TYPE_COUNT)).expect("GGML type count");
        for kind in [
            count,
            count + 1,
            i32::MAX as u32,
            (i32::MAX as u32) + 1,
            u32::MAX,
        ] {
            assert_eq!(gguf_tensor_storage(kind), None, "GGUF tensor type {kind}");
        }
    }
}
