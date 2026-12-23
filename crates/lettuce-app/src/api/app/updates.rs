//! Update checks against the GitHub releases of this app. A dev build
//! (`0.1.<run>-dev.<sha>`) follows only `dev-<run>-<sha>` prereleases; a
//! stable build follows only `v<version>` releases. Releases of the previous
//! app (`desktop-release-*`, `android-dev-*` and the like) match neither.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_model_hub::PinnedArtifact;
use lettuce_network::{JsonAuth, JsonClient, JsonQueryParameter, JsonStaticHeader, RequestPolicy};
use serde::Deserialize;

use crate::api::ApiContext;
use crate::api::error::{api_error, invalid_field};
use crate::api::jobs::local::LocalModelJobDetail;
use crate::{ArtifactInstallPlan, ArtifactSource, PlannedArtifact};

const REPOSITORY: &str = "LettuceAI/app";
/// The `owner/name` repository to check: read when the app runs, then as
/// set when it was built, so a build from a fork follows the fork's releases.
const REPOSITORY_OVERRIDE: &str = "LETTUCE_UPDATE_REPOSITORY";
const UPDATES_FOLDER: &str = "updates";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct GithubRelease {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct GithubAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
    /// `sha256:<hex>` on assets GitHub has hashed.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Ord for Identifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(left), Self::Number(right)) => left.cmp(right),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
            (Self::Text(left), Self::Text(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for Identifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `major.minor.patch` with an optional prerelease, ordered by semver
/// precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StableVersion {
    core: [u64; 3],
    prerelease: Vec<Identifier>,
}

impl StableVersion {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (core, prerelease) = match text.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut numbers = [0; 3];
        for number in &mut numbers {
            *number = number_part(parts.next()?)?;
        }
        if parts.next().is_some() {
            return None;
        }
        let prerelease = match prerelease {
            None => Vec::new(),
            Some(prerelease) => prerelease
                .split('.')
                .map(|identifier| {
                    if identifier.is_empty()
                        || !identifier
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-')
                    {
                        None
                    } else if identifier.chars().all(|c| c.is_ascii_digit()) {
                        number_part(identifier).map(Identifier::Number)
                    } else {
                        Some(Identifier::Text(identifier.to_owned()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Self {
            core: numbers,
            prerelease,
        })
    }

    fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl Ord for StableVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.prerelease.cmp(&other.prerelease),
            }
        })
    }
}

impl PartialOrd for StableVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn number_part(text: &str) -> Option<u64> {
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

fn commit_part(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// The version this build was released as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Installed {
    Stable(StableVersion),
    Dev { run: u64 },
}

impl Installed {
    /// `0.1.<run>-dev.<sha>` is a dev build; any other semver a stable one.
    pub(crate) fn parse(version: &str) -> Option<Self> {
        if let Some(run) = dev_run(version) {
            return Some(Self::Dev { run });
        }
        let stable = StableVersion::parse(version)?;
        if is_dev_prerelease(&stable) {
            return None;
        }
        Some(Self::Stable(stable))
    }

    pub(crate) fn channel(&self) -> dto::UpdateChannel {
        match self {
            Self::Stable(_) => dto::UpdateChannel::Stable,
            Self::Dev { .. } => dto::UpdateChannel::Dev,
        }
    }
}

fn dev_run(version: &str) -> Option<u64> {
    let rest = version.strip_prefix("0.1.")?;
    let (run, commit) = rest.split_once("-dev.")?;
    commit_part(commit).then_some(())?;
    number_part(run)
}

fn is_dev_prerelease(version: &StableVersion) -> bool {
    matches!(version.prerelease.first(), Some(Identifier::Text(text)) if text == "dev")
}

/// The run number of a `dev-<run>-<sha>` tag.
fn dev_tag_run(tag: &str) -> Option<u64> {
    let (run, commit) = tag.strip_prefix("dev-")?.split_once('-')?;
    commit_part(commit).then_some(())?;
    number_part(run)
}

/// The version of a `v<version>` tag, when it names a stable release.
fn stable_tag_version(tag: &str) -> Option<StableVersion> {
    let version = StableVersion::parse(tag.strip_prefix('v')?)?;
    (!is_dev_prerelease(&version)).then_some(version)
}

/// The version a release shows: the semver of a stable tag, `0.1.<run>-dev`
/// style text of a dev one.
fn release_version(release: &GithubRelease) -> String {
    match release.tag_name.strip_prefix("dev-") {
        Some(rest) => match rest.split_once('-') {
            Some((run, commit)) => format!("0.1.{run}-dev.{commit}"),
            None => rest.to_owned(),
        },
        None => release.tag_name.trim_start_matches('v').to_owned(),
    }
}

/// The newest published release on `installed`'s channel that is newer
/// than it. A stable build sees prereleases only while it is one itself.
pub(crate) fn newest_release<'a>(
    installed: &Installed,
    releases: &'a [GithubRelease],
) -> Option<&'a GithubRelease> {
    let published = releases.iter().filter(|release| !release.draft);
    match installed {
        Installed::Dev { run } => published
            .filter(|release| release.prerelease)
            .filter_map(|release| Some((dev_tag_run(&release.tag_name)?, release)))
            .filter(|(candidate, _)| candidate > run)
            .max_by_key(|(candidate, _)| *candidate)
            .map(|(_, release)| release),
        Installed::Stable(current) => published
            .filter_map(|release| Some((stable_tag_version(&release.tag_name)?, release)))
            .filter(|(version, release)| release.prerelease == version.is_prerelease())
            .filter(|(version, _)| !version.is_prerelease() || current.is_prerelease())
            .filter(|(version, _)| version > current)
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, release)| release),
    }
}

/// The desktop build this app downloads its installer for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallerTarget {
    Windows { cuda: bool },
    MacosArm64,
    MacosX64,
}

impl InstallerTarget {
    /// The end of the installer's file name, after `LettuceAI_<version>`.
    fn suffix(self) -> &'static str {
        match self {
            Self::Windows { cuda: false } => "_windows-x64-setup.exe",
            Self::Windows { cuda: true } => "_windows-x64-cuda-setup.exe",
            Self::MacosArm64 => "_macos-arm64.dmg",
            Self::MacosX64 => "_macos-x64.dmg",
        }
    }

    fn matches(self, filename: &str) -> bool {
        filename.starts_with("LettuceAI_")
            && filename.ends_with(self.suffix())
            && filename
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
    }
}

/// Windows and macOS builds download their installer; Linux packages and
/// Android leave the update to the release page.
fn installer_target() -> Option<InstallerTarget> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some(InstallerTarget::Windows {
            cuda: crate::app_version(env!("CARGO_PKG_VERSION")).ends_with("-cuda"),
        })
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(InstallerTarget::MacosArm64)
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some(InstallerTarget::MacosX64)
    } else {
        None
    }
}

pub(crate) fn installer(release: &GithubRelease, target: InstallerTarget) -> Option<&GithubAsset> {
    release.assets.iter().find(|asset| {
        target.matches(&asset.name)
            && asset
                .browser_download_url
                .starts_with("https://github.com/")
    })
}

/// The version releases are compared with. Debug builds take
/// `LETTUCE_UPDATE_VERSION` when set, to try a channel locally.
fn running_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(version) = std::env::var("LETTUCE_UPDATE_VERSION")
        && !version.trim().is_empty()
    {
        return version.trim().to_owned();
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

fn installed_version() -> Result<Installed, ApiError> {
    Installed::parse(&running_version()).ok_or_else(|| {
        api_error(
            ApiErrorCode::Unsupported,
            "this build's version does not follow a release channel",
        )
    })
}

fn valid_repository(value: &str) -> bool {
    let mut parts = value.split('/');
    let valid = |part: Option<&str>| {
        part.is_some_and(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    };
    valid(parts.next()) && valid(parts.next()) && parts.next().is_none()
}

fn repository() -> String {
    std::env::var(REPOSITORY_OVERRIDE)
        .ok()
        .filter(|value| valid_repository(value))
        .or_else(|| {
            option_env!("LETTUCE_UPDATE_REPOSITORY")
                .filter(|value| valid_repository(value))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| REPOSITORY.to_owned())
}

async fn fetch_releases(context: &ApiContext) -> Result<Vec<GithubRelease>, ApiError> {
    let tls = context
        .backend()
        .tls_policy()
        .map_err(|error| api_error(ApiErrorCode::Internal, error.to_string()))?;
    let client = JsonClient::with_tls(&tls)
        .map_err(|error| api_error(ApiErrorCode::Unavailable, error.to_string()))?;
    let response = client
        .get_json_with_query(
            "https://api.github.com",
            &format!("/repos/{}/releases", repository()),
            &[JsonQueryParameter {
                name: "per_page",
                value: "100",
            }],
            &[
                JsonStaticHeader {
                    name: "user-agent",
                    value: "LettuceAI/1.0",
                },
                JsonStaticHeader {
                    name: "accept",
                    value: "application/vnd.github+json",
                },
                JsonStaticHeader {
                    name: "x-github-api-version",
                    value: "2022-11-28",
                },
            ],
            JsonAuth::None,
            Vec::new(),
            RequestPolicy::PROBE,
        )
        .await
        .map_err(|error| {
            api_error(
                ApiErrorCode::Unavailable,
                format!("the release list could not be fetched: {error}"),
            )
        })?;
    if !(200..300).contains(&response.status) {
        return Err(api_error(
            ApiErrorCode::Unavailable,
            format!(
                "the release list request failed with status {}",
                response.status
            ),
        ));
    }
    serde_json::from_slice(&response.body).map_err(|error| {
        api_error(
            ApiErrorCode::Unavailable,
            format!("the release list could not be read: {error}"),
        )
    })
}

fn updates_root(context: &ApiContext) -> Result<PathBuf, ApiError> {
    context
        .app_folder()
        .map(|folder| folder.join(UPDATES_FOLDER))
        .ok_or_else(|| api_error(ApiErrorCode::Unsupported, "this app has no data folder"))
}

fn downloaded(root: &Path, tag: &str, asset: &GithubAsset) -> bool {
    std::fs::metadata(root.join(tag).join(&asset.name))
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == asset.size)
}

/// Looks for a newer release on this build's channel.
pub async fn app_update_check(context: &ApiContext) -> Result<dto::AppUpdateCheck, ApiError> {
    let installed = installed_version()?;
    let releases = fetch_releases(context).await?;
    let root = updates_root(context).ok();
    let update = newest_release(&installed, &releases).map(|release| dto::AppUpdate {
        version: release_version(release),
        tag: release.tag_name.clone(),
        release_url: release.html_url.clone(),
        installer: installer_target()
            .and_then(|target| installer(release, target))
            .map(|asset| dto::AppUpdateInstaller {
                filename: asset.name.clone(),
                size_bytes: asset.size,
                downloaded: root
                    .as_deref()
                    .is_some_and(|root| downloaded(root, &release.tag_name, asset)),
            }),
    });
    Ok(dto::AppUpdateCheck {
        current_version: running_version(),
        channel: installed.channel(),
        update,
    })
}

/// Downloads the installer of `request.tag` as a job in the download
/// center. The tag must still be the newest release on this build's
/// channel; installers of other releases are removed first.
pub async fn app_update_download(
    context: &ApiContext,
    request: dto::AppUpdateRequest,
) -> Result<dto::JobAccepted, ApiError> {
    let target = installer_target().ok_or_else(|| {
        api_error(
            ApiErrorCode::Unsupported,
            "this platform updates from the release page",
        )
    })?;
    let installed = installed_version()?;
    let releases = fetch_releases(context).await?;
    let release = newest_release(&installed, &releases)
        .filter(|release| release.tag_name == request.tag)
        .ok_or_else(|| invalid_field("tag", "the tag is not the newest release on this channel"))?;
    let asset = installer(release, target).ok_or_else(|| {
        api_error(
            ApiErrorCode::NotFound,
            "the release has no installer for this platform",
        )
    })?;
    let root = updates_root(context)?;
    std::fs::create_dir_all(&root)
        .map_err(|error| api_error(ApiErrorCode::Unavailable, error.to_string()))?;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.file_name() != release.tag_name.as_str() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let source = ArtifactSource::Https {
        url: asset.browser_download_url.clone(),
    };
    let plan = ArtifactInstallPlan {
        install_id: format!("app-update:{}:{}", release.tag_name, asset.name),
        root,
        artifacts: vec![PlannedArtifact {
            artifact: PinnedArtifact {
                source_identity: source.identity(),
                local_segments: vec![release.tag_name.clone(), asset.name.clone()],
                byte_size: asset.size,
                sha256: asset
                    .digest
                    .as_deref()
                    .and_then(|digest| digest.strip_prefix("sha256:"))
                    .map(str::to_ascii_lowercase),
            },
            source,
        }],
    };
    let detail = serde_json::to_value(LocalModelJobDetail::AppUpdate {
        tag: release.tag_name.clone(),
        version: release_version(release),
        filename: asset.name.clone(),
    })
    .map_err(|error| api_error(ApiErrorCode::Internal, error.to_string()))?;
    crate::api::jobs::install::admit_install_with_detail(
        context,
        crate::api::InstallWork::Artifact {
            plan,
            finish: Box::new(crate::api::InstallFinish::Files),
        },
        Some(detail),
    )
    .await
}

/// The downloaded installer of `request.tag`, for the shell to open.
pub async fn app_update_installer(
    context: &ApiContext,
    request: dto::AppUpdateRequest,
) -> Result<PathBuf, ApiError> {
    let target = installer_target().ok_or_else(|| {
        api_error(
            ApiErrorCode::Unsupported,
            "this platform updates from the release page",
        )
    })?;
    if dev_tag_run(&request.tag).is_none() && stable_tag_version(&request.tag).is_none() {
        return Err(invalid_field("tag", "the tag is not a release tag"));
    }
    let folder = updates_root(context)?.join(&request.tag);
    std::fs::read_dir(&folder)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| target.matches(name))
        })
        .ok_or_else(|| api_error(ApiErrorCode::NotFound, "the installer is not downloaded"))
}

#[cfg(test)]
#[path = "updates_tests.rs"]
mod tests;
