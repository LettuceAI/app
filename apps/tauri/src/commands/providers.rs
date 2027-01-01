use lettuce_app::api::{self, ApiContextSlot};
use lettuce_contracts::{
    ApiError, ProviderAccountView, ProviderCatalogContract, ProviderOpenRouterEndpoint,
    ProviderOpenRouterEndpointsRequest, ProviderVerified, ProviderVerifyRequest,
};
use tauri::{AppHandle, Runtime, State};

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_catalog(
    context: State<'_, ApiContextSlot>,
) -> Result<ProviderCatalogContract, ApiError> {
    let context = context.snapshot()?;
    api::provider_catalog(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_accounts_list(
    context: State<'_, ApiContextSlot>,
) -> Result<Vec<ProviderAccountView>, ApiError> {
    let context = context.snapshot()?;
    api::provider_accounts_list(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_verify<R: Runtime>(
    app: AppHandle<R>,
    context: State<'_, ApiContextSlot>,
    request: ProviderVerifyRequest,
) -> Result<ProviderVerified, ApiError> {
    let context = context.snapshot()?;
    let endpoint = match &request {
        ProviderVerifyRequest::Saved { account_id } => {
            api::provider_endpoint(&context, account_id).await?
        }
        ProviderVerifyRequest::Draft { draft } => draft.base_url.clone(),
    };
    crate::host::request_local_network_for(&app, endpoint.as_deref()).await;
    api::provider_verify(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_openrouter_endpoints(
    context: State<'_, ApiContextSlot>,
    request: ProviderOpenRouterEndpointsRequest,
) -> Result<Vec<ProviderOpenRouterEndpoint>, ApiError> {
    let context = context.snapshot()?;
    api::provider_openrouter_endpoints(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn certificates_list(
    context: State<'_, ApiContextSlot>,
) -> Result<lettuce_contracts::CertificatesView, ApiError> {
    let context = context.snapshot()?;
    api::certificates_list(&context).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_account_save<R: Runtime>(
    app: AppHandle<R>,
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::ProviderAccountSaveRequest,
) -> Result<lettuce_contracts::ProviderAccountView, ApiError> {
    let context = context.snapshot()?;
    let saved = api::provider_account_save(&context, request).await?;
    crate::host::request_local_network_for(&app, saved.base_url.as_deref()).await;
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_account_delete(
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::ProviderAccountDeleteRequest,
) -> Result<(), ApiError> {
    let context = context.snapshot()?;
    api::provider_account_delete(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_models<R: Runtime>(
    app: AppHandle<R>,
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::ProviderModelsRequest,
) -> Result<Vec<lettuce_contracts::RemoteModelContract>, ApiError> {
    let context = context.snapshot()?;
    let endpoint = api::provider_endpoint(&context, &request.account_id).await?;
    crate::host::request_local_network_for(&app, endpoint.as_deref()).await;
    api::provider_models(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn provider_model_verify<R: Runtime>(
    app: AppHandle<R>,
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::ProviderModelVerifyRequest,
) -> Result<lettuce_contracts::ProviderModelVerified, ApiError> {
    let context = context.snapshot()?;
    let endpoint = api::provider_endpoint(&context, &request.account_id).await?;
    crate::host::request_local_network_for(&app, endpoint.as_deref()).await;
    api::provider_model_verify(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn certificates_import(
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::CertificatesImportRequest,
) -> Result<lettuce_contracts::CertificatesView, ApiError> {
    let context = context.snapshot()?;
    api::certificates_import(&context, request).await
}

#[tauri::command]
#[specta::specta]
#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub async fn certificates_remove(
    context: State<'_, ApiContextSlot>,
    request: lettuce_contracts::CertificatesRemoveRequest,
) -> Result<lettuce_contracts::CertificatesView, ApiError> {
    let context = context.snapshot()?;
    api::certificates_remove(&context, request).await
}
