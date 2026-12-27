pub(super) mod assets;
pub(super) mod file_kind;
#[cfg(test)]
mod ingest_tests;
#[cfg(test)]
mod pick_tests;
pub(super) mod previews;

use std::io::{Read, Seek, SeekFrom, Write};

use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_media::{
    AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, MediaKind, RetentionClass,
};

use super::ApiContext;
use super::error::{IntoApiError, api_error, invalid_field};

/// A readable file the host opened.
pub trait FileReader: Read + Seek + Send {}

impl<T: Read + Seek + Send> FileReader for T {}

/// The name and size the host reports for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDescription {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FileAccessError {
    #[error("the file does not exist")]
    NotFound,
    #[error("the file cannot be accessed")]
    PermissionDenied,
    #[error("the file location is not supported")]
    Unsupported,
    #[error("export target is a protected file")]
    SourceIsTarget,
    #[error("the export target is busy")]
    Busy,
    #[error("the file could not be read or written")]
    Io,
}

/// How the backend reaches files the user picked or a save dialog chose;
/// the host implements it for its platform, so the backend sees no platform
/// types.
pub trait FileAccess: Send + Sync {
    fn describe(&self, uri: &str) -> Result<FileDescription, FileAccessError>;

    fn open(&self, uri: &str) -> Result<Box<dyn FileReader>, FileAccessError>;

    fn create(&self, uri: &str) -> Result<Box<dyn Write + Send>, FileAccessError>;

    fn remove(&self, _uri: &str) -> Result<(), FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn create_export(
        &self,
        _uri: &str,
        _source: Option<&std::fs::File>,
        _protected: ExportProtection<'_>,
    ) -> Result<Box<dyn Write + Send>, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn backup_temporary_location(
        &self,
        _target: Option<&str>,
        _name: &str,
    ) -> Result<String, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn create_backup_temporary(
        &self,
        _intent: &str,
        _protected: ExportProtection<'_>,
    ) -> Result<(String, Box<dyn Write + Send>), FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn sync_backup(&self, _uri: &str) -> Result<(), FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn backup_publication_candidates(
        &self,
        temporary: &str,
        _name: &str,
    ) -> Result<Vec<String>, FileAccessError> {
        Ok(vec![temporary.to_owned()])
    }

    fn publish_backup(
        &self,
        _temporary: &str,
        _target: Option<&str>,
        _name: &str,
        _protected: ExportProtection<'_>,
    ) -> Result<String, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    /// Shows the platform open dialog and returns the picked URIs, empty
    /// when the user cancelled.
    fn pick_open(
        &self,
        _filter: &PickFilter,
        _multiple: bool,
    ) -> Result<Vec<String>, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    /// Shows the platform save dialog and returns the chosen URI, none when
    /// the user cancelled.
    fn pick_save(
        &self,
        _suggested_name: &str,
        _filter: &PickFilter,
    ) -> Result<Option<String>, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }

    fn pick_directory(&self) -> Result<Option<String>, FileAccessError> {
        Err(FileAccessError::Unsupported)
    }
}

/// The extensions a desktop dialog filters on and the MIME types an Android
/// picker filters on; empty means every file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickFilter {
    pub extensions: Vec<&'static str>,
    pub mime_types: Vec<&'static str>,
}

fn pick_kind_filter(kind: dto::FilePickKind) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        dto::FilePickKind::Any => (&[], &[]),
        dto::FilePickKind::Image => (&["png", "jpg", "jpeg", "webp"], &["image/*"]),
        dto::FilePickKind::Audio => (&["wav", "mp3", "flac", "m4a", "ogg"], &["audio/*"]),
        dto::FilePickKind::Json => (
            &["json", "uec"],
            &["application/json", "application/octet-stream"],
        ),
        dto::FilePickKind::CharacterCard => (
            &["png", "json", "uec"],
            &["image/png", "application/json", "application/octet-stream"],
        ),
        dto::FilePickKind::ChatLog => (&["jsonl", "json"], &[]),
        dto::FilePickKind::Backup => (&["lettuce", "zip"], &[]),
        dto::FilePickKind::GgufModel => (&["gguf"], &[]),
        dto::FilePickKind::DiffusionModel => (&["gguf", "safetensors", "sft", "ckpt", "pt"], &[]),
        dto::FilePickKind::Certificate => (&["pem", "crt", "cer"], &[]),
        dto::FilePickKind::Document => (
            &["txt", "md", "markdown", "pdf", "text"],
            &["text/*", "application/pdf"],
        ),
    }
}

/// The union of the kinds' filters. A kind that offers every file, or one
/// with no reliable MIME type, leaves that side of the filter empty so the
/// picker shows every file and the content is checked after picking.
pub(crate) fn pick_filter(kinds: &[dto::FilePickKind]) -> PickFilter {
    let mut filter = PickFilter::default();
    let mut any_extension = kinds.is_empty();
    let mut any_mime = kinds.is_empty();
    for kind in kinds {
        let (extensions, mime_types) = pick_kind_filter(*kind);
        any_extension |= extensions.is_empty();
        any_mime |= mime_types.is_empty();
        for extension in extensions {
            if !filter.extensions.contains(extension) {
                filter.extensions.push(extension);
            }
        }
        for mime_type in mime_types {
            if !filter.mime_types.contains(mime_type) {
                filter.mime_types.push(mime_type);
            }
        }
    }
    if any_extension {
        filter.extensions.clear();
    }
    if any_mime {
        filter.mime_types.clear();
    }
    filter
}

impl IntoApiError for FileAccessError {
    fn into_api_error(self) -> ApiError {
        let code = match self {
            Self::NotFound => ApiErrorCode::NotFound,
            Self::SourceIsTarget => ApiErrorCode::Conflict,
            Self::Busy => ApiErrorCode::Busy,
            Self::PermissionDenied | Self::Io => ApiErrorCode::Unavailable,
            Self::Unsupported => ApiErrorCode::Unsupported,
        };
        api_error(code, self.to_string())
    }
}

fn source_uri(source: &dto::FileSource) -> Result<&str, ApiError> {
    let uri = source.uri.trim();
    if uri.is_empty() {
        return Err(invalid_field("source", "source is empty"));
    }
    Ok(uri)
}

/// Shows the platform open dialog; an empty result means the user
/// cancelled.
pub async fn files_pick_open(
    context: &ApiContext,
    request: dto::FilesPickOpenRequest,
) -> Result<dto::FilesPicked, ApiError> {
    let filter = pick_filter(&request.kinds);
    context
        .blocking(move |context| {
            let uris = context
                .files()
                .pick_open(&filter, request.multiple)
                .map_err(IntoApiError::into_api_error)?;
            Ok(dto::FilesPicked {
                sources: uris
                    .into_iter()
                    .map(|uri| dto::FileSource { uri })
                    .collect(),
            })
        })
        .await
}

pub async fn files_pick_directory(context: &ApiContext) -> Result<dto::DirectoryPicked, ApiError> {
    context
        .blocking(move |context| {
            let path = context
                .files()
                .pick_directory()
                .map_err(IntoApiError::into_api_error)?;
            if path.as_ref().is_some_and(|path| {
                !std::path::Path::new(path).is_absolute() || path.contains("://")
            }) {
                return Err(invalid_field(
                    "path",
                    "the selected directory is not an absolute filesystem path",
                ));
            }
            Ok(dto::DirectoryPicked { path })
        })
        .await
}

/// Shows the platform save dialog; no target means the user cancelled.
pub async fn files_pick_save(
    context: &ApiContext,
    request: dto::FilesPickSaveRequest,
) -> Result<dto::FileSavePicked, ApiError> {
    let suggested_name = request.suggested_name.trim().to_owned();
    if suggested_name.is_empty() {
        return Err(invalid_field("suggested_name", "suggested name is empty"));
    }
    let filter = pick_filter(&[request.kind]);
    context
        .blocking(move |context| {
            let uri = context
                .files()
                .pick_save(&suggested_name, &filter)
                .map_err(IntoApiError::into_api_error)?;
            Ok(dto::FileSavePicked {
                target: uri.map(|uri| dto::FileTarget { uri }),
            })
        })
        .await
}

/// Names a picked file and detects what it holds, for drag and drop and
/// "import anything".
pub async fn files_inspect(
    context: &ApiContext,
    request: dto::FilesInspectRequest,
) -> Result<dto::FileInspection, ApiError> {
    let uri = source_uri(&request.source)?.to_owned();
    context
        .blocking(move |context| {
            let files = context.files();
            let description = files.describe(&uri).map_err(IntoApiError::into_api_error)?;
            let mut reader = files.open(&uri).map_err(IntoApiError::into_api_error)?;
            let kind = self::file_kind::detect_kind(reader.as_mut())
                .map_err(IntoApiError::into_api_error)?;
            Ok(dto::FileInspection {
                name: description.name,
                size: description.size,
                kind,
            })
        })
        .await
}

/// Stores a picked image or audio file as a media asset; the media store
/// checks the content against what the role accepts.
pub async fn assets_ingest(
    context: &ApiContext,
    request: dto::AssetsIngestRequest,
) -> Result<dto::AssetRef, ApiError> {
    let uri = source_uri(&request.source)?.to_owned();
    let role = request.role;
    context
        .blocking(move |context| {
            let media = context
                .media()
                .ok_or_else(|| api_error(ApiErrorCode::Unavailable, "no media store is open"))?;
            let provenance = if role == dto::AssetIngestRole::SourceDocument {
                AssetProvenanceV1 {
                    source_label: Some(
                        context
                            .files()
                            .describe(&uri)
                            .map_err(IntoApiError::into_api_error)?
                            .name,
                    ),
                    ..AssetProvenanceV1::default()
                }
            } else {
                AssetProvenanceV1::default()
            };
            let mut reader: Box<dyn FileReader> = if let Some(encoded) =
                uri.strip_prefix("data:image/png;base64,")
            {
                use base64::Engine as _;
                if role != dto::AssetIngestRole::ReferenceImage || encoded.len() > 16 * 1024 * 1024
                {
                    return Err(invalid_field("source", "invalid inline reference image"));
                }
                let png = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| invalid_field("source", "invalid PNG encoding"))?;
                if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err(invalid_field("source", "expected a PNG mask"));
                }
                Box::new(std::io::Cursor::new(png))
            } else {
                context
                    .files()
                    .open(&uri)
                    .map_err(IntoApiError::into_api_error)?
            };
            let kind = match role {
                dto::AssetIngestRole::Avatar => AssetKind::AvatarOriginal,
                dto::AssetIngestRole::Background => AssetKind::BackgroundImage,
                dto::AssetIngestRole::VoiceExample => AssetKind::OtherAudio,
                dto::AssetIngestRole::ReferenceImage => AssetKind::OtherImage,
                dto::AssetIngestRole::SourceDocument => AssetKind::SourceDocument,
                dto::AssetIngestRole::Attachment => {
                    let header = self::file_kind::read_header(reader.as_mut())
                        .map_err(IntoApiError::into_api_error)?;
                    reader
                        .seek(SeekFrom::Start(0))
                        .map_err(|_| FileAccessError::Io.into_api_error())?;
                    match lettuce_media::sniff_media_kind(&header) {
                        Some(MediaKind::Audio) => AssetKind::MessageAudio,
                        _ => AssetKind::MessageImage,
                    }
                }
            };
            let ingested = media
                .ingest(
                    reader,
                    IngestRequest::new(
                        kind,
                        AssetOrigin::Upload,
                        RetentionClass::Persistent,
                        provenance,
                    ),
                )
                .map_err(|error| match error {
                    lettuce_media::MediaStoreError::UnsupportedFormat
                    | lettuce_media::MediaStoreError::KindMismatch
                    | lettuce_media::MediaStoreError::InvalidHeader { .. }
                    | lettuce_media::MediaStoreError::EmptyInput
                    | lettuce_media::MediaStoreError::InputTooLarge
                    | lettuce_media::MediaStoreError::PixelLimitExceeded
                    | lettuce_media::MediaStoreError::InvalidDimensions => {
                        invalid_field("source", error.to_string())
                    }
                    error => error.into_api_error(),
                })?;
            Ok(context.asset_ref(ingested.asset.id))
        })
        .await
}

pub type ExportProtection<'a> =
    &'a dyn Fn(&str, Option<&std::fs::File>) -> Result<bool, FileAccessError>;

pub(super) struct FileExportProtection<'a> {
    context: &'a ApiContext,
    lifecycle: Option<crate::DatabaseFileLifecycle>,
}

impl<'a> FileExportProtection<'a> {
    pub(super) fn new(context: &'a ApiContext) -> Result<Self, ApiError> {
        let lifecycle = context
            .database_files()
            .map(|files| files.location.try_file_lifecycle())
            .transpose()
            .map_err(|error| super::app::storage::file_error(error, None))?;
        Ok(Self { context, lifecycle })
    }

    pub(super) fn protects(
        &self,
        uri: &str,
        target: Option<&std::fs::File>,
    ) -> Result<bool, FileAccessError> {
        if let Some(lifecycle) = &self.lifecycle {
            let protected = if let Some(target) = target {
                lifecycle.protects_export_target(target)
            } else {
                lifecycle.protects_export_location(uri)
            }
            .map_err(|_| FileAccessError::Io)?;
            if protected {
                return Ok(true);
            }
        }
        if let Some(target) = target {
            self.context
                .media()
                .map(|media| media.contains_file(target))
                .transpose()
                .map(|protected| protected.unwrap_or(false))
                .map_err(|_| FileAccessError::Io)
        } else {
            let Some(root) = self.context.app_folder() else {
                return Ok(false);
            };
            let path = if uri.contains("://") {
                let uri = url::Url::parse(uri).map_err(|_| FileAccessError::Io)?;
                if uri.scheme() != "file" {
                    return Ok(false);
                }
                uri.to_file_path().map_err(|_| FileAccessError::Io)?
            } else {
                std::path::PathBuf::from(uri)
            };
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
                .canonicalize()
                .map_err(|_| FileAccessError::Io)?;
            let root = root.canonicalize().map_err(|_| FileAccessError::Io)?;
            Ok(parent.starts_with(root.join("platform-v2/media-blobs")))
        }
    }
}
