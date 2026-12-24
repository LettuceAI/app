use std::sync::Arc;

use lettuce_contracts::{self as dto, ApiErrorCode, ApiErrorDetails};
use lettuce_jobs::SystemClock;
use lettuce_types::{OperationId, TimestampMillis};
use serde_json::json;

use super::tests::{Reply, harness, harness_in, media_store, png_bytes};
use super::{
    app_status, app_ui_state_update, assets_ingest, files_inspect, purge_notice_dismiss,
    purge_notices_list,
};

fn temp_root(label: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("lettuce-api-{label}-{}", OperationId::new()));
    std::fs::create_dir_all(&root).expect("root");
    root
}

fn open_desktop_context(path: &std::path::Path) -> Result<super::ApiContext, dto::ApiError> {
    super::ApiContext::open_desktop(
        path,
        None,
        Arc::new(lettuce_settings::InMemorySecretStore::new()),
        Arc::new(super::tests::RecordingEvents::default()),
        Arc::new(super::tests::StdFiles),
        "lettuce-asset://localhost".into(),
        None,
    )
}

#[tokio::test]
async fn open_desktop_creates_missing_app_data_directory() {
    let root = temp_root("desktop-root");
    let app_data = root.join("missing/app-data");
    let context = open_desktop_context(&app_data).expect("open new app data directory");
    assert!(
        app_status(&context)
            .await
            .expect("status")
            .ui_state
            .is_empty()
    );
    drop(context);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::test]
async fn desktop_restore_keeps_local_provider_access_from_a_backup_without_it() {
    use lettuce_image_generation::sd_runtime::layout::{DiffusionPaths, server_executable_name};
    use lettuce_models::{
        LOCAL_DIFFUSION_PROVIDER_KIND, LOCAL_LLAMA_PROVIDER_KIND, ProviderProtocol,
    };

    let root = temp_root("restore-desktop-llama");
    let source_path = root.join("source.sqlite3");
    let source =
        crate::AppBackend::open(&source_path, TimestampMillis::new(1)).expect("source backend");
    crate::launch::tests::seed_model(source.database(), ProviderProtocol::Ollama, "ollama");
    let secrets = lettuce_settings::InMemorySecretStore::new();
    let media = lettuce_media::LocalSyncMediaStore::open(
        root.join("source-blobs"),
        lettuce_database::Database::open(&source_path).expect("source blobs"),
        lettuce_database::Database::open(&source_path).expect("source assets"),
    )
    .expect("source media");
    let archive = source
        .provider_backup(&secrets, &media)
        .export("1.0", TimestampMillis::new(2), "password")
        .await
        .expect("backup without local providers");
    drop(media);
    drop(source);

    let app_data = root
        .canonicalize()
        .expect("canonical temp directory")
        .join("desktop");
    let paths = DiffusionPaths::legacy_layout(&app_data, app_data.join("models/image"));
    let release = "master-778-a";
    let asset = "a.zip";
    let runtime = paths.runtime_root(release, asset);
    std::fs::create_dir_all(&runtime).expect("runtime folder");
    std::fs::write(runtime.join(server_executable_name()), b"test server").expect("server");
    let (profile, variant) = lettuce_image_generation::diffusion_catalog()
        .find_variant("z-image-turbo", "q4-k")
        .expect("catalog variant");
    for component in profile.components(variant) {
        let path = paths.component_path(component);
        std::fs::create_dir_all(path.parent().expect("component parent"))
            .expect("component folder");
        std::fs::File::create(path)
            .and_then(|file| file.set_len(component.bytes))
            .expect("sparse component fixture");
    }
    let desktop = open_desktop_context(&app_data).expect("open desktop");
    let desktop_accounts = super::provider_accounts_list(&desktop)
        .await
        .expect("desktop providers");
    let diffusion = desktop_accounts
        .iter()
        .find(|account| account.provider_kind == LOCAL_DIFFUSION_PROVIDER_KIND)
        .expect("installed stable-diffusion.cpp runtime has a provider");
    let image = crate::register_catalog_model(
        desktop.backend().database(),
        &paths,
        &profile.id,
        &variant.id,
        release,
        asset,
        TimestampMillis::new(2),
    )
    .expect("register installed image model");
    let location = desktop
        .database_files()
        .expect("database files")
        .location
        .clone();
    drop(desktop);
    crate::BackupRestoreCoordinator::new(
        &location,
        &root.join("restore-workspace"),
        &app_data.join("platform-v2/media-blobs"),
        &secrets,
    )
    .restore(
        OperationId::new(),
        std::io::Cursor::new(archive.output),
        "password",
        TimestampMillis::new(3),
    )
    .await
    .expect("restore backup");

    let restored = open_desktop_context(&app_data).expect("open restored database");
    let accounts = super::provider_accounts_list(&restored)
        .await
        .expect("restored providers");
    let llama = accounts
        .iter()
        .find(|account| account.provider_kind == LOCAL_LLAMA_PROVIDER_KIND)
        .expect("llama.cpp is available on the destination desktop");
    assert_eq!(llama.protocol, dto::ProviderProtocolContract::LlamaCpp);
    assert!(llama.enabled);
    assert!(
        accounts
            .iter()
            .any(|account| account.provider_kind == "ollama")
    );
    assert!(accounts.contains(diffusion));
    let installed = restored
        .backend()
        .installed_local_image_models()
        .expect("installed models");
    let installed = installed
        .iter()
        .find(|model| model.variant_id == variant.id && model.profile_id == profile.id)
        .expect("image model is still installed");
    assert_eq!(installed.model_id, Some(image.id));
    assert_eq!(installed.runtime_release.as_deref(), Some(release));
    assert_eq!(installed.runtime_asset.as_deref(), Some(asset));
    drop(restored);

    let reopened = open_desktop_context(&app_data).expect("reopen restored database");
    let accounts = super::provider_accounts_list(&reopened)
        .await
        .expect("reopened providers");
    assert_eq!(
        accounts
            .iter()
            .filter(|account| account.provider_kind == LOCAL_LLAMA_PROVIDER_KIND)
            .collect::<Vec<_>>(),
        vec![llama]
    );
    drop(reopened);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[tokio::test]
async fn open_desktop_reopens_database_and_media_through_symlinked_app_data() {
    let root = temp_root("desktop-symlink");
    let target = root.join("mounted-data");
    std::fs::create_dir(&target).expect("mounted data directory");
    let app_data = root.join("com.lettuceai.app");
    std::os::unix::fs::symlink(&target, &app_data).expect("app data symlink");
    let context = open_desktop_context(&app_data).expect("open symlinked app data directory");
    assert_eq!(
        context.app_folder(),
        Some(target.canonicalize().expect("target").as_path())
    );
    let mut patch = serde_json::Map::new();
    patch.insert("last_route".into(), json!("/chats"));
    let state = app_ui_state_update(&context, dto::AppUiStateUpdateRequest { patch })
        .await
        .expect("persist UI state");
    let png = png_bytes();
    let object = context
        .media()
        .expect("media store")
        .ingest(
            png.as_slice(),
            lettuce_media::IngestRequest::new(
                lettuce_media::AssetKind::OtherImage,
                lettuce_media::AssetOrigin::Upload,
                lettuce_media::RetentionClass::Persistent,
                lettuce_media::AssetProvenanceV1::default(),
            ),
        )
        .expect("persist image");
    drop(context);
    for path in [&app_data, &target] {
        let context = open_desktop_context(path).expect("reopen existing data");
        assert_eq!(
            app_status(&context).await.expect("status").ui_state,
            state.state
        );
        let mut image = context
            .media()
            .expect("media store")
            .open_ready(object.asset.id)
            .expect("stored image")
            .reader;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut image, &mut bytes).expect("read stored image");
        assert_eq!(bytes, png);
    }
    assert!(
        std::fs::symlink_metadata(&app_data)
            .expect("app data")
            .is_symlink()
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[tokio::test]
async fn open_desktop_rejects_symlinks_inside_app_data() {
    let root = temp_root("desktop-confined");
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("outside directory");
    for child in ["platform-v2", "private-persistent-v2"] {
        let app_data = root.join(child);
        std::fs::create_dir(&app_data).expect("app data directory");
        std::os::unix::fs::symlink(&outside, app_data.join(child)).expect("internal symlink");
        let error = open_desktop_context(&app_data).expect_err("internal symlink is refused");
        assert_eq!(error.code, ApiErrorCode::Unavailable);
        assert!(
            std::fs::read_dir(&outside)
                .expect("outside directory")
                .next()
                .is_none()
        );
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

fn wav_bytes() -> Vec<u8> {
    let samples = [0_u8; 8];
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&8_000_u32.to_le_bytes());
    bytes.extend_from_slice(&16_000_u32.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&samples);
    bytes
}

fn source(path: &std::path::Path) -> dto::FileSource {
    dto::FileSource {
        uri: path.display().to_string(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_inspect_detects_what_a_file_holds() {
    let harness = harness(Reply::Text("Hello."));
    let root = temp_root("inspect");
    let card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "data": {"name": "Ada", "description": "An engineer"}
    });
    let persona = json!({
        "version": 1,
        "persona": {"title": "Me", "description": "The user"},
        "avatarData": null
    });
    let lorebook = json!({"name": "World", "entries": {"0": {"key": ["a"], "content": "A"}}});
    let preset = json!({
        "prompts": [{"identifier": "main", "name": "Main", "content": "Main prompt"}],
        "prompt_order": [{"character_id": 100001, "order": [{"identifier": "main", "enabled": true}]}]
    });
    let chat = "{\"user_name\":\"User\",\"character_name\":\"Ada\"}\n{\"name\":\"Ada\",\"is_user\":false,\"mes\":\"Hi\"}\n";
    let mut backup = b"LETTUCE-BACKUP2\0".to_vec();
    backup.extend_from_slice(&[0; 32]);
    let cases: Vec<(&str, Vec<u8>, dto::FileKind)> = vec![
        (
            "card.json",
            card.to_string().into_bytes(),
            dto::FileKind::CharacterCard,
        ),
        (
            "persona.json",
            persona.to_string().into_bytes(),
            dto::FileKind::PersonaFile,
        ),
        (
            "world.json",
            lorebook.to_string().into_bytes(),
            dto::FileKind::Lorebook,
        ),
        (
            "preset.json",
            preset.to_string().into_bytes(),
            dto::FileKind::PromptPreset,
        ),
        (
            "chat.jsonl",
            chat.as_bytes().to_vec(),
            dto::FileKind::ChatJsonl,
        ),
        ("backup.lettuce", backup, dto::FileKind::BackupV2),
        (
            "old.zip",
            include_bytes!("fixtures/legacy-unknown.lettuce").to_vec(),
            dto::FileKind::BackupV1,
        ),
        (
            "app.db",
            b"SQLite format 3\0rest".to_vec(),
            dto::FileKind::LegacyDatabase,
        ),
        (
            "model.gguf",
            b"GGUF\x03\0\0\0".to_vec(),
            dto::FileKind::GgufModel,
        ),
        ("picture.png", png_bytes(), dto::FileKind::Image),
        ("voice.wav", wav_bytes(), dto::FileKind::Audio),
        (
            "notes.txt",
            b"just some notes".to_vec(),
            dto::FileKind::Other,
        ),
    ];
    for (name, bytes, kind) in cases {
        let path = root.join(name);
        std::fs::write(&path, &bytes).expect("write");
        let inspection = files_inspect(
            &harness.context,
            dto::FilesInspectRequest {
                source: source(&path),
            },
        )
        .await
        .expect("inspect");
        assert_eq!(
            inspection,
            dto::FileInspection {
                name: name.into(),
                size: bytes.len() as u64,
                kind,
            },
            "{name}"
        );
    }
    let missing = files_inspect(
        &harness.context,
        dto::FilesInspectRequest {
            source: source(&root.join("missing.json")),
        },
    )
    .await
    .expect_err("missing");
    assert_eq!(missing.code, ApiErrorCode::NotFound);
    let empty = files_inspect(
        &harness.context,
        dto::FilesInspectRequest {
            source: dto::FileSource { uri: " ".into() },
        },
    )
    .await
    .expect_err("empty");
    assert_eq!(
        empty.details,
        Some(ApiErrorDetails::InvalidField {
            field: "source".into()
        })
    );
    std::fs::remove_dir_all(root).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn assets_ingest_stores_media_the_role_accepts() {
    let root = temp_root("ingest");
    let store = media_store(&root.join("media"));
    let harness = harness_in(
        Reply::Text("Hello."),
        Arc::new(SystemClock),
        Some(store),
        None,
        Arc::new(super::NoModels),
    );
    let image = root.join("avatar.png");
    std::fs::write(&image, png_bytes()).expect("image");
    let asset = assets_ingest(
        &harness.context,
        dto::AssetsIngestRequest {
            source: source(&image),
            role: dto::AssetIngestRole::Avatar,
        },
    )
    .await
    .expect("ingest");
    assert_eq!(asset.url, format!("test-asset://host/{}", asset.asset_id));

    let audio = root.join("voice.wav");
    std::fs::write(&audio, wav_bytes()).expect("audio");
    assets_ingest(
        &harness.context,
        dto::AssetsIngestRequest {
            source: source(&audio),
            role: dto::AssetIngestRole::Attachment,
        },
    )
    .await
    .expect("audio attachment");
    let wrong = assets_ingest(
        &harness.context,
        dto::AssetsIngestRequest {
            source: source(&audio),
            role: dto::AssetIngestRole::Background,
        },
    )
    .await
    .expect_err("audio is not a background");
    assert_eq!(
        wrong.details,
        Some(ApiErrorDetails::InvalidField {
            field: "source".into()
        })
    );
    let text = root.join("notes.txt");
    std::fs::write(&text, b"not media").expect("text");
    let error = assets_ingest(
        &harness.context,
        dto::AssetsIngestRequest {
            source: source(&text),
            role: dto::AssetIngestRole::ReferenceImage,
        },
    )
    .await
    .expect_err("not media");
    assert_eq!(error.code, ApiErrorCode::InvalidInput);

    let without_store = harness_in(
        Reply::Text("Hello."),
        Arc::new(SystemClock),
        None,
        None,
        Arc::new(super::NoModels),
    );
    let unavailable = assets_ingest(
        &without_store.context,
        dto::AssetsIngestRequest {
            source: source(&image),
            role: dto::AssetIngestRole::Avatar,
        },
    )
    .await
    .expect_err("no store");
    assert_eq!(unavailable.code, ApiErrorCode::Unavailable);
    std::fs::remove_dir_all(root).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn app_status_reports_the_build_and_what_needs_attention() {
    let harness = harness(Reply::Text("Hello."));
    let context = &harness.context;
    let status = app_status(context).await.expect("status");
    assert_eq!(
        status.version,
        crate::app_version(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        status.build_variant == dto::BuildVariant::Cuda,
        status.version.ends_with("-cuda")
    );
    if cfg!(target_os = "linux") {
        assert_eq!(status.platform, dto::AppPlatform::Linux);
    }
    assert!(status.ui_state.is_empty());
    assert!(!status.legacy_database_detected);
    assert_eq!(
        (status.unresolved_sync_conflicts, status.purge_notices),
        (0, 0)
    );

    let mut patch = serde_json::Map::new();
    patch.insert("onboarding".into(), json!({"step": 2}));
    patch.insert("last_route".into(), json!("/chats"));
    let view = app_ui_state_update(context, dto::AppUiStateUpdateRequest { patch })
        .await
        .expect("update");
    assert_eq!(view.state.len(), 2);
    let mut patch = serde_json::Map::new();
    patch.insert("last_route".into(), serde_json::Value::Null);
    let view = app_ui_state_update(context, dto::AppUiStateUpdateRequest { patch })
        .await
        .expect("remove");
    assert_eq!(view.state.get("onboarding"), Some(&json!({"step": 2})));
    assert!(!view.state.contains_key("last_route"));
    let status = app_status(context).await.expect("status");
    assert_eq!(status.ui_state, view.state);
    let mut patch = serde_json::Map::new();
    patch.insert(" ".into(), json!(true));
    let error = app_ui_state_update(context, dto::AppUiStateUpdateRequest { patch })
        .await
        .expect_err("blank key");
    assert_eq!(error.code, ApiErrorCode::InvalidInput);
}

#[tokio::test(flavor = "multi_thread")]
async fn purge_notices_are_listed_counted_and_dismissed() {
    let harness = harness(Reply::Text("Hello."));
    let context = &harness.context;
    context
        .backend()
        .database()
        .record_media_collection_skipped("old.sqlite3", TimestampMillis::new(5))
        .expect("notice");
    let list = purge_notices_list(context).await.expect("list");
    assert_eq!(list.items.len(), 1);
    let notice = &list.items[0];
    assert_eq!(notice.entity, dto::PurgeNoticeEntityDto::DatabaseFile);
    assert_eq!(notice.entity_id, "old.sqlite3");
    assert_eq!(
        notice.reason,
        dto::PurgeNoticeReasonDto::MediaCollectionSkipped
    );
    assert_eq!(notice.recorded_at, 5);
    assert_eq!(app_status(context).await.expect("status").purge_notices, 1);

    purge_notice_dismiss(
        context,
        dto::PurgeNoticeDismissRequest {
            id: notice.id.clone(),
        },
    )
    .await
    .expect("dismiss");
    assert!(
        purge_notices_list(context)
            .await
            .expect("list")
            .items
            .is_empty()
    );
    let again = purge_notice_dismiss(
        context,
        dto::PurgeNoticeDismissRequest {
            id: notice.id.clone(),
        },
    )
    .await
    .expect_err("already dismissed");
    assert_eq!(again.code, ApiErrorCode::NotFound);
    let invalid = purge_notice_dismiss(context, dto::PurgeNoticeDismissRequest { id: "x".into() })
        .await
        .expect_err("invalid");
    assert_eq!(invalid.code, ApiErrorCode::InvalidInput);
}

fn png_chunk(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut chunk = u32::try_from(body.len())
        .expect("chunk length")
        .to_be_bytes()
        .to_vec();
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(body);
    chunk.extend_from_slice(&[0, 0, 0, 0]);
    chunk
}

async fn kind_of(harness: &super::tests::Harness, path: &std::path::Path) -> dto::FileKind {
    files_inspect(
        &harness.context,
        dto::FilesInspectRequest {
            source: source(path),
        },
    )
    .await
    .expect("inspect")
    .kind
}

#[tokio::test(flavor = "multi_thread")]
async fn large_files_are_detected_by_streaming_them() {
    use base64::Engine;
    use std::io::Write;

    let harness = harness(Reply::Text("Hello."));
    let root = temp_root("large-inspect");
    let big = 70 * 1024 * 1024;

    let chat = root.join("long.jsonl");
    let mut file = std::io::BufWriter::new(std::fs::File::create(&chat).expect("chat"));
    writeln!(
        file,
        "{}",
        json!({"user_name": "User", "character_name": "Ada"})
    )
    .expect("header");
    let line = json!({"name": "Ada", "is_user": false, "mes": "x".repeat(1_000)}).to_string();
    let mut written = 0;
    while written < big {
        writeln!(file, "{line}").expect("line");
        written += line.len() + 1;
    }
    file.flush().expect("flush");
    drop(file);
    assert_eq!(kind_of(&harness, &chat).await, dto::FileKind::ChatJsonl);

    let card = root.join("heavy.json");
    let text = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "data": {"name": "Ada", "description": "d".repeat(big)}
    })
    .to_string();
    std::fs::write(&card, text).expect("card");
    assert_eq!(kind_of(&harness, &card).await, dto::FileKind::CharacterCard);

    let png = root.join("card.png");
    let mut header = 2_u32.to_be_bytes().to_vec();
    header.extend_from_slice(&3_u32.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(png_chunk(b"IHDR", &header));
    let card_json = json!({"spec": "chara_card_v2", "data": {"name": "Ada"}}).to_string();
    let mut text = b"chara\0".to_vec();
    text.extend_from_slice(
        base64::engine::general_purpose::STANDARD
            .encode(card_json.as_bytes())
            .as_bytes(),
    );
    bytes.extend(png_chunk(b"IDAT", &vec![0; 1024 * 1024]));
    bytes.extend(png_chunk(b"tEXt", &text));
    bytes.extend(png_chunk(b"IEND", &[]));
    std::fs::write(&png, bytes).expect("png card");
    assert_eq!(kind_of(&harness, &png).await, dto::FileKind::CharacterCard);
    std::fs::remove_dir_all(root).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_ui_state_updates_all_land() {
    let harness = harness(Reply::Text("Hello."));
    let updates = (0..8)
        .map(|index| {
            let context = harness.context.clone();
            tokio::spawn(async move {
                let mut patch = serde_json::Map::new();
                patch.insert(format!("key-{index}"), json!(index));
                app_ui_state_update(&context, dto::AppUiStateUpdateRequest { patch })
                    .await
                    .expect("update")
            })
        })
        .collect::<Vec<_>>();
    for update in updates {
        update.await.expect("task");
    }
    let status = app_status(&harness.context).await.expect("status");
    assert_eq!(status.ui_state.len(), 8);
}

/// Fails its first step, then finds nothing to do; nothing ever wakes it.
#[derive(Default)]
struct FlakyWorker {
    steps: std::sync::atomic::AtomicUsize,
    retried: tokio::sync::Notify,
}

impl super::worker::WorkerStep for FlakyWorker {
    const LABEL: &'static str = "flaky";

    async fn step(&self) -> Result<bool, lettuce_contracts::ApiError> {
        if self.steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Err(super::error::api_error(
                ApiErrorCode::Internal,
                "the database is busy",
            ));
        }
        self.retried.notify_one();
        Ok(false)
    }

    async fn woken(&self) {
        std::future::pending::<()>().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_worker_step_is_retried_without_a_wake() {
    let worker = FlakyWorker::default();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let driven = super::worker::drive(&worker, async move {
        let _ = stopped.await;
    });
    let retried = async {
        worker.retried.notified().await;
        stop.send(()).expect("stop");
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(driven, retried);
    })
    .await
    .expect("the failed step was retried");
    assert_eq!(worker.steps.load(std::sync::atomic::Ordering::SeqCst), 2);
}
