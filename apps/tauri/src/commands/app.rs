use lettuce_app::api::{self, ApiContextSlot};
use lettuce_contracts::{
    ApiError, ApiErrorCode, AppStatus, AppUiStateUpdateRequest, AppUiStateView, AppUpdateCheck,
    AppUpdateRequest, JobAccepted, PurgeNoticeDismissRequest, PurgeNoticeList,
};
use tauri::{AppHandle, Manager, Runtime, State};

#[tauri::command]
#[specta::specta]
pub(crate) async fn app_status<R: Runtime>(
    app: AppHandle<R>,
    startup: State<'_, crate::startup::BackendStartup>,
) -> Result<AppStatus, ApiError> {
    startup.ready().await?;
    let slot = app
        .try_state::<ApiContextSlot>()
        .ok_or_else(crate::reload_failure)?;
    let context = slot.snapshot()?;
    api::app_status(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn app_ui_state_update(
    context: State<'_, ApiContextSlot>,
    request: AppUiStateUpdateRequest,
) -> Result<AppUiStateView, ApiError> {
    let context = context.snapshot()?;
    api::app_ui_state_update(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn purge_notices_list(
    context: State<'_, ApiContextSlot>,
) -> Result<PurgeNoticeList, ApiError> {
    let context = context.snapshot()?;
    api::purge_notices_list(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn purge_notice_dismiss(
    context: State<'_, ApiContextSlot>,
    request: PurgeNoticeDismissRequest,
) -> Result<(), ApiError> {
    let context = context.snapshot()?;
    api::purge_notice_dismiss(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn app_usage_days(
    context: State<'_, ApiContextSlot>,
) -> Result<lettuce_contracts::AppUsageDaysView, ApiError> {
    let context = context.snapshot()?;
    api::app_usage_days(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn legacy_state(
    context: State<'_, ApiContextSlot>,
) -> Result<lettuce_contracts::LegacyState, ApiError> {
    let context = context.snapshot()?;
    api::legacy_state(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn app_update_check(
    context: State<'_, ApiContextSlot>,
) -> Result<AppUpdateCheck, ApiError> {
    let context = context.snapshot()?;
    api::app_update_check(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn app_update_download(
    context: State<'_, ApiContextSlot>,
    request: AppUpdateRequest,
) -> Result<JobAccepted, ApiError> {
    let context = context.snapshot()?;
    api::app_update_download(&context, request).await
}

/// Opens the downloaded installer with the system: the Windows setup runs,
/// the macOS disk image mounts.
#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn app_update_open(
    context: State<'_, ApiContextSlot>,
    request: AppUpdateRequest,
) -> Result<(), ApiError> {
    let context = context.snapshot()?;
    let installer = api::app_update_installer(&context, request).await?;
    tauri_plugin_opener::open_path(&installer, None::<&str>).map_err(|error| ApiError {
        code: ApiErrorCode::Unavailable,
        message: format!("the installer could not be opened: {error}"),
        details: None,
    })
}
