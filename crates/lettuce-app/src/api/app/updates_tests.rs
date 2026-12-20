use super::{
    GithubAsset, GithubRelease, Installed, InstallerTarget, StableVersion, installer,
    newest_release, release_version,
};
use lettuce_contracts::UpdateChannel;

fn release(tag: &str, prerelease: bool) -> GithubRelease {
    GithubRelease {
        tag_name: tag.to_owned(),
        html_url: format!("https://github.com/LettuceAI/app/releases/tag/{tag}"),
        draft: false,
        prerelease,
        assets: Vec::new(),
    }
}

fn asset(name: &str) -> GithubAsset {
    GithubAsset {
        name: name.to_owned(),
        size: 10,
        browser_download_url: format!(
            "https://github.com/LettuceAI/app/releases/download/v3.0.1/{name}"
        ),
        digest: Some("sha256:ABC".to_owned()),
    }
}

/// Everything the repository publishes: the previous app's release and dev
/// tags, the ONNX Runtime packages, and this app's dev and stable releases.
fn published() -> Vec<GithubRelease> {
    vec![
        release("desktop-release-2.2.7", false),
        release("android-release-2.2.7", false),
        release("desktop-dev-203-1-3780530", true),
        release("android-dev-254-1-a5597ca", true),
        release("onnxruntime-1.28.0", true),
        release("dev-40-1234abc", true),
        release("dev-41-89abcde", true),
        release("v3.0.0", false),
        release("v3.0.1", false),
        release("v3.1.0-beta.1", true),
    ]
}

fn newest(version: &str, releases: &[GithubRelease]) -> Option<String> {
    let installed = Installed::parse(version).expect("a release version");
    newest_release(&installed, releases).map(|release| release.tag_name.clone())
}

#[test]
fn versions_name_their_channel() {
    assert_eq!(
        Installed::parse("0.1.40-dev.1234abc").map(|v| v.channel()),
        Some(UpdateChannel::Dev)
    );
    assert_eq!(
        Installed::parse("3.0.0").map(|v| v.channel()),
        Some(UpdateChannel::Stable)
    );
    assert_eq!(
        Installed::parse("3.1.0-beta.1").map(|v| v.channel()),
        Some(UpdateChannel::Stable)
    );
    assert_eq!(Installed::parse("0.1.40-dev"), None);
    assert_eq!(Installed::parse("3.0"), None);
    assert_eq!(Installed::parse("03.0.0"), None);
}

#[test]
fn a_dev_build_sees_only_newer_dev_builds() {
    assert_eq!(
        newest("0.1.40-dev.1234abc", &published()).as_deref(),
        Some("dev-41-89abcde")
    );
    assert_eq!(newest("0.1.41-dev.89abcde", &published()), None);
    assert_eq!(newest("0.1.500-dev.89abcde", &published()), None);
}

#[test]
fn a_stable_build_sees_only_newer_stable_releases() {
    assert_eq!(newest("3.0.0", &published()).as_deref(), Some("v3.0.1"));
    assert_eq!(newest("3.0.1", &published()), None);
    assert_eq!(newest("2.2.7", &published()).as_deref(), Some("v3.0.1"));
}

#[test]
fn a_prerelease_build_also_sees_newer_prereleases() {
    assert_eq!(
        newest("3.1.0-alpha.2", &published()).as_deref(),
        Some("v3.1.0-beta.1")
    );
    assert_eq!(newest("3.1.0-beta.1", &published()), None);
}

#[test]
fn releases_of_the_previous_app_and_other_packages_never_match() {
    let foreign = vec![
        release("desktop-release-9.0.0", false),
        release("android-release-9.0.0", false),
        release("desktop-dev-999-1-abcdef0", true),
        release("android-dev-999-1-abcdef0", true),
        release("onnxruntime-9.0.0", true),
    ];
    assert_eq!(newest("3.0.0", &foreign), None);
    assert_eq!(newest("0.1.1-dev.abcdef0", &foreign), None);
}

#[test]
fn a_release_flagged_against_its_tag_is_ignored() {
    let mislabelled = vec![
        release("dev-90-abcdef0", false),
        release("v9.0.0", true),
        release("v9.1.0-rc.1", false),
        release("v0.1.90-dev.abcdef0", false),
    ];
    assert_eq!(newest("0.1.1-dev.abcdef0", &mislabelled), None);
    assert_eq!(newest("3.0.0", &mislabelled), None);
    assert_eq!(newest("9.1.0-alpha.1", &mislabelled), None);
}

#[test]
fn drafts_are_ignored() {
    let mut draft = release("v9.0.0", false);
    draft.draft = true;
    assert_eq!(newest("3.0.0", &[draft]), None);
}

#[test]
fn stable_versions_follow_semver_precedence() {
    let order = [
        "3.0.0-alpha",
        "3.0.0-alpha.1",
        "3.0.0-alpha.beta",
        "3.0.0-beta.2",
        "3.0.0-beta.11",
        "3.0.0-rc.1",
        "3.0.0",
        "3.0.1",
        "3.10.0",
    ];
    for pair in order.windows(2) {
        let left = StableVersion::parse(pair[0]).expect("left");
        let right = StableVersion::parse(pair[1]).expect("right");
        assert!(left < right, "{} < {}", pair[0], pair[1]);
    }
}

#[test]
fn dev_releases_show_their_build_version() {
    assert_eq!(
        release_version(&release("dev-41-89abcde", true)),
        "0.1.41-dev.89abcde"
    );
    assert_eq!(release_version(&release("v3.0.1", false)), "3.0.1");
}

#[test]
fn the_installer_matches_the_build() {
    let mut stable = release("v3.0.1", false);
    stable.assets = vec![
        asset("LettuceAI_3.0.1_windows-x64-setup.exe"),
        asset("LettuceAI_3.0.1_windows-x64.msi"),
        asset("LettuceAI_3.0.1_windows-x64-cuda-setup.exe"),
        asset("LettuceAI_3.0.1_macos-arm64.dmg"),
        asset("LettuceAI_3.0.1_macos-x64.dmg"),
        asset("LettuceAI_3.0.1_linux-x64.deb"),
    ];
    let name = |target| installer(&stable, target).map(|asset| asset.name.as_str());
    assert_eq!(
        name(InstallerTarget::Windows { cuda: false }),
        Some("LettuceAI_3.0.1_windows-x64-setup.exe")
    );
    assert_eq!(
        name(InstallerTarget::Windows { cuda: true }),
        Some("LettuceAI_3.0.1_windows-x64-cuda-setup.exe")
    );
    assert_eq!(
        name(InstallerTarget::MacosArm64),
        Some("LettuceAI_3.0.1_macos-arm64.dmg")
    );
    assert_eq!(
        name(InstallerTarget::MacosX64),
        Some("LettuceAI_3.0.1_macos-x64.dmg")
    );
}

#[test]
fn an_installer_outside_github_or_with_an_unsafe_name_is_refused() {
    let mut hostile = release("v3.0.1", false);
    let mut elsewhere = asset("LettuceAI_3.0.1_macos-arm64.dmg");
    elsewhere.browser_download_url =
        "https://example.com/LettuceAI_3.0.1_macos-arm64.dmg".to_owned();
    hostile.assets = vec![elsewhere, asset("LettuceAI_../../x_macos-arm64.dmg")];
    assert_eq!(installer(&hostile, InstallerTarget::MacosArm64), None);
}
