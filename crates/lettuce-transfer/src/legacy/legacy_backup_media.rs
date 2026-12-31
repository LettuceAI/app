use std::collections::BTreeMap;

use crate::{
    LEGACY_MEDIA_OBJECT_BYTES_LIMIT, LEGACY_MEDIA_TOTAL_BYTES_LIMIT, LegacyBackupAuthoredPlan,
    LegacyBackupDocumentKind, LegacyBackupMedia, LegacyBackupMediaRoot, LegacyImportSkip,
    LegacyImportSkipKind, LegacyImportSkipReason, LegacyMediaCandidate, LegacyMediaPlan,
    LegacyMediaReference, LegacyMediaUse, legacy_value_skip,
};

#[derive(Debug)]
pub struct LegacyBackupAuthoredMediaPlan {
    pub media: LegacyMediaPlan,
    pub authored: LegacyBackupAuthoredPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LegacyBackupMediaPlanError {
    #[error("legacy backup media reference is unsafe")]
    Unsafe { locator: String },
    #[error("legacy backup media reference is missing")]
    Missing { locator: String },
    #[error("legacy backup media reference limit exceeded")]
    ReferenceLimit,
    #[error("legacy backup media object limit exceeded")]
    ObjectLimit { locator: String },
    #[error("legacy backup media total limit exceeded")]
    TotalLimit,
}

struct PlannedMedia<'a> {
    media: &'a LegacyBackupMedia,
    uses: Vec<LegacyMediaUse>,
}

pub fn plan_legacy_backup_authored_media(
    mut authored: LegacyBackupAuthoredPlan,
) -> Result<LegacyBackupAuthoredMediaPlan, LegacyBackupMediaPlanError> {
    let mut skipped = Vec::new();
    for character in &mut authored.characters {
        let directory = format!("character-{}", character.id);
        if let Some(banner) = exact_media(
            &authored.configuration.source.media,
            LegacyBackupMediaRoot::Avatars,
            &[&directory, "avatar_banner.webp"],
        ) {
            if let Some(reason) = unusable_image(Some(banner)) {
                skipped.push(media_skip(
                    LegacyImportSkipKind::CharacterMedia,
                    format!("{}:banner", character.id),
                    reason,
                ));
                continue;
            }
            character.media.banner = Some(LegacyMediaReference {
                locator: "avatar_banner.webp".into(),
            });
        }
    }
    inline_data_urls(&mut authored);
    skipped.extend(prune_unusable_media(&mut authored));
    let mut planned = BTreeMap::<String, PlannedMedia<'_>>::new();
    let mut references = 0_u32;
    for persona in &authored.personas.personas {
        if let Some(avatar) = &persona.avatar {
            add_avatar(
                &authored,
                &mut planned,
                avatar,
                &format!("persona-{}", persona.id),
                LegacyMediaUse::PersonaAvatar {
                    persona_id: persona.id,
                },
                &mut references,
            )?;
        }
        for (ordinal, reference) in persona.design_references.iter().enumerate() {
            add_image(
                &authored,
                &mut planned,
                reference,
                LegacyMediaUse::PersonaDesignReference {
                    persona_id: persona.id,
                    ordinal: bounded_ordinal(ordinal)?,
                },
                &mut references,
            )?;
        }
    }
    for lorebook in &authored.lorebooks.lorebooks {
        if let Some(avatar) = &lorebook.avatar {
            add_image(
                &authored,
                &mut planned,
                avatar,
                LegacyMediaUse::LorebookAvatar {
                    lorebook_id: lorebook.id,
                },
                &mut references,
            )?;
        }
    }
    for character in &authored.characters {
        if let Some(banner) = &character.media.banner {
            add_avatar(
                &authored,
                &mut planned,
                banner,
                &format!("character-{}", character.id),
                LegacyMediaUse::CharacterBanner {
                    character_id: character.id,
                },
                &mut references,
            )?;
        }
        if let Some(avatar) = &character.media.avatar {
            add_avatar(
                &authored,
                &mut planned,
                avatar,
                &format!("character-{}", character.id),
                LegacyMediaUse::CharacterAvatar {
                    character_id: character.id,
                },
                &mut references,
            )?;
        }
        if let Some(background) = &character.media.background {
            add_image(
                &authored,
                &mut planned,
                background,
                LegacyMediaUse::CharacterBackground {
                    character_id: character.id,
                },
                &mut references,
            )?;
        }
        for (ordinal, reference) in character.media.design_references.iter().enumerate() {
            add_image(
                &authored,
                &mut planned,
                reference,
                LegacyMediaUse::CharacterDesignReference {
                    character_id: character.id,
                    ordinal: bounded_ordinal(ordinal)?,
                },
                &mut references,
            )?;
        }
        for scene in &character.scenes {
            if let Some(background) = &scene.background {
                add_image(
                    &authored,
                    &mut planned,
                    background,
                    LegacyMediaUse::CharacterSceneBackground {
                        character_id: character.id,
                        scene_id: scene.id,
                    },
                    &mut references,
                )?;
            }
        }
    }
    for group in &authored.groups {
        if let Some(background) = &group.background {
            add_image(
                &authored,
                &mut planned,
                background,
                LegacyMediaUse::GroupBackground { group_id: group.id },
                &mut references,
            )?;
        }
        if let Some(scene) = &group.starting_scene
            && let Some(background) = &scene.background
        {
            add_image(
                &authored,
                &mut planned,
                background,
                LegacyMediaUse::GroupSceneBackground {
                    group_id: group.id,
                    scene_id: scene.id,
                },
                &mut references,
            )?;
        }
    }

    plan_attachments(&authored, &mut planned, &mut references, &mut skipped)?;
    plan_playground_images(&authored, &mut planned, &mut references, &mut skipped)?;
    plan_session_backgrounds(&authored, &mut planned, &mut references, &mut skipped)?;
    skipped.sort();
    skipped.dedup();

    let mut total_bytes = 0_u64;
    let mut media = Vec::with_capacity(planned.len());
    for (relative_path, item) in planned {
        let byte_len = item.media.byte_len;
        if byte_len > LEGACY_MEDIA_OBJECT_BYTES_LIMIT {
            return Err(LegacyBackupMediaPlanError::ObjectLimit {
                locator: relative_path,
            });
        }
        total_bytes = total_bytes
            .checked_add(byte_len)
            .ok_or(LegacyBackupMediaPlanError::TotalLimit)?;
        if total_bytes > LEGACY_MEDIA_TOTAL_BYTES_LIMIT {
            return Err(LegacyBackupMediaPlanError::TotalLimit);
        }
        let content_hash = item.media.content_hash.clone();
        media.push(LegacyMediaCandidate {
            source_locator: relative_path.clone(),
            relative_path,
            byte_len,
            content_hash,
            uses: item.uses,
        });
    }
    Ok(LegacyBackupAuthoredMediaPlan {
        media: LegacyMediaPlan {
            media,
            total_bytes,
            skipped,
        },
        authored,
    })
}

fn add_avatar<'a>(
    authored: &'a LegacyBackupAuthoredPlan,
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    reference: &LegacyMediaReference,
    owner_directory: &str,
    media_use: LegacyMediaUse,
    references: &mut u32,
) -> Result<(), LegacyBackupMediaPlanError> {
    let media = avatar_media(
        &authored.configuration.source.media,
        reference,
        owner_directory,
    )?
    .ok_or_else(|| missing(reference))?;
    add_planned(planned, media, media_use, references)
}

fn add_image<'a>(
    authored: &'a LegacyBackupAuthoredPlan,
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    reference: &LegacyMediaReference,
    media_use: LegacyMediaUse,
    references: &mut u32,
) -> Result<(), LegacyBackupMediaPlanError> {
    let media = image_media(&authored.configuration.source.media, reference)?
        .ok_or_else(|| missing(reference))?;
    add_planned(planned, media, media_use, references)
}

fn missing(reference: &LegacyMediaReference) -> LegacyBackupMediaPlanError {
    LegacyBackupMediaPlanError::Missing {
        locator: reference.locator.clone(),
    }
}

fn avatar_media<'a>(
    source: &'a [LegacyBackupMedia],
    reference: &LegacyMediaReference,
    owner_directory: &str,
) -> Result<Option<&'a LegacyBackupMedia>, LegacyBackupMediaPlanError> {
    if !safe_component(&reference.locator, true) || !image_extension(&reference.locator) {
        return Err(LegacyBackupMediaPlanError::Unsafe {
            locator: reference.locator.clone(),
        });
    }
    Ok(exact_media(
        source,
        LegacyBackupMediaRoot::Avatars,
        &[owner_directory, reference.locator.as_str()],
    ))
}

fn image_media<'a>(
    source: &'a [LegacyBackupMedia],
    reference: &LegacyMediaReference,
) -> Result<Option<&'a LegacyBackupMedia>, LegacyBackupMediaPlanError> {
    if renderable_url(&reference.locator) {
        return Ok(inline_media(source, &reference.locator));
    }
    if !safe_component(&reference.locator, false) {
        return Err(LegacyBackupMediaPlanError::Unsafe {
            locator: reference.locator.clone(),
        });
    }
    let matches = source
        .iter()
        .filter(|media| media.root == LegacyBackupMediaRoot::Images)
        .filter(|media| {
            matches!(media.relative_segments.as_slice(), [filename] if image_stem(filename) == Some(reference.locator.as_str()))
        })
        .min_by_key(|media| legacy_extension_rank(media));
    Ok(matches)
}

/// Legacy tried the image extensions in this order and showed the first file
/// it found.
fn legacy_extension_rank(media: &LegacyBackupMedia) -> usize {
    let extension = media
        .relative_segments
        .last()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase());
    ["jpg", "jpeg", "png", "gif", "webp"]
        .iter()
        .position(|known| Some(*known) == extension.as_deref())
        .unwrap_or(usize::MAX)
}

fn prune_unusable_media(authored: &mut LegacyBackupAuthoredPlan) -> Vec<LegacyImportSkip> {
    let source = &authored.configuration.source.media;
    let mut skipped = Vec::new();
    for persona in &mut authored.personas.personas {
        let persona_id = persona.id;
        if let Some(avatar) = &persona.avatar
            && let Some(reason) = unusable_reference(avatar_media(
                source,
                avatar,
                &format!("persona-{persona_id}"),
            ))
        {
            skipped.push(media_skip(
                LegacyImportSkipKind::PersonaAvatar,
                persona_id.to_string(),
                reason,
            ));
            persona.avatar = None;
            persona.avatar_crop = None;
        }
        retain_present(
            source,
            &mut persona.design_references,
            &mut skipped,
            |locator, reason| {
                media_skip(
                    LegacyImportSkipKind::PersonaDesignReference,
                    format!("{persona_id}:{locator}"),
                    reason,
                )
            },
        );
    }
    for lorebook in &mut authored.lorebooks.lorebooks {
        if let Some(avatar) = &lorebook.avatar
            && let Some(reason) = unusable_reference(image_media(source, avatar))
        {
            skipped.push(media_skip(
                LegacyImportSkipKind::LorebookAvatar,
                lorebook.id.to_string(),
                reason,
            ));
            lorebook.avatar = None;
        }
    }
    for character in &mut authored.characters {
        let character_id = character.id;
        let skip = |slot: String, reason| {
            media_skip(
                LegacyImportSkipKind::CharacterMedia,
                format!("{character_id}:{slot}"),
                reason,
            )
        };
        if let Some(avatar) = &character.media.avatar
            && let Some(reason) = unusable_reference(avatar_media(
                source,
                avatar,
                &format!("character-{character_id}"),
            ))
        {
            skipped.push(skip("avatar".into(), reason));
            character.media.avatar = None;
            character.presentation.avatar_crop = None;
        }
        if let Some(background) = &character.media.background
            && let Some(reason) = unusable_reference(image_media(source, background))
        {
            skipped.push(skip("background".into(), reason));
            character.media.background = None;
        }
        retain_present(
            source,
            &mut character.media.design_references,
            &mut skipped,
            |locator, reason| skip(format!("design:{locator}"), reason),
        );
        for scene in &mut character.scenes {
            if let Some(background) = &scene.background
                && let Some(reason) = unusable_reference(image_media(source, background))
            {
                skipped.push(skip(format!("scene:{}", scene.id), reason));
                scene.background = None;
            }
        }
    }
    for group in &mut authored.groups {
        let group_id = group.id;
        if let Some(background) = &group.background
            && let Some(reason) = unusable_reference(image_media(source, background))
        {
            skipped.push(media_skip(
                LegacyImportSkipKind::GroupMedia,
                format!("{group_id}:background"),
                reason,
            ));
            group.background = None;
        }
        if let Some(scene) = &mut group.starting_scene
            && let Some(background) = &scene.background
            && let Some(reason) = unusable_reference(image_media(source, background))
        {
            skipped.push(media_skip(
                LegacyImportSkipKind::GroupMedia,
                format!("{group_id}:scene:{}", scene.id),
                reason,
            ));
            scene.background = None;
        }
    }
    skipped.sort();
    skipped.dedup();
    skipped
}

fn retain_present(
    source: &[LegacyBackupMedia],
    references: &mut Vec<LegacyMediaReference>,
    skipped: &mut Vec<LegacyImportSkip>,
    skip: impl Fn(&str, LegacyImportSkipReason) -> LegacyImportSkip,
) {
    let mut kept = Vec::with_capacity(references.len());
    for reference in std::mem::take(references) {
        match unusable_reference(image_media(source, &reference)) {
            Some(reason) => skipped.push(skip(&reference.locator, reason)),
            None => kept.push(reference),
        }
    }
    *references = kept;
}

fn media_skip(
    kind: LegacyImportSkipKind,
    source_key: String,
    reason: LegacyImportSkipReason,
) -> LegacyImportSkip {
    LegacyImportSkip {
        kind,
        source_key,
        reason,
    }
}

fn unusable_reference(
    media: Result<Option<&LegacyBackupMedia>, LegacyBackupMediaPlanError>,
) -> Option<LegacyImportSkipReason> {
    media.map_or(
        Some(LegacyImportSkipReason::MalformedLegacyValue),
        unusable_image,
    )
}

fn unusable_image(media: Option<&LegacyBackupMedia>) -> Option<LegacyImportSkipReason> {
    let Some(media) = media else {
        return Some(LegacyImportSkipReason::MissingMediaFile);
    };
    if media.byte_len > LEGACY_MEDIA_OBJECT_BYTES_LIMIT {
        return Some(LegacyImportSkipReason::MalformedLegacyValue);
    }
    match media.kind() {
        Ok(Some(lettuce_media::MediaKind::Image)) => None,
        Ok(_) => Some(LegacyImportSkipReason::MalformedLegacyValue),
        Err(error) => {
            tracing::warn!(root = ?media.root, %error, "a legacy image could not be read");
            Some(LegacyImportSkipReason::MissingMediaFile)
        }
    }
}

/// Legacy `isRenderableImageUrl`: values legacy displayed as they were
/// instead of resolving them as a stored image id.
fn renderable_url(locator: &str) -> bool {
    let lower = locator.trim().to_ascii_lowercase();
    [
        "http://",
        "https://",
        "data:image",
        "blob:",
        "asset:",
        "tauri:",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn inline_name(locator: &str) -> String {
    blake3::hash(locator.trim().as_bytes()).to_hex().to_string()
}

/// The planned image of a `data:` URL value; other URLs have no bytes the
/// import can read.
fn inline_media<'a>(
    source: &'a [LegacyBackupMedia],
    locator: &str,
) -> Option<&'a LegacyBackupMedia> {
    let name = inline_name(locator);
    source.iter().find(|media| {
        media.root == LegacyBackupMediaRoot::Inline
            && matches!(media.relative_segments.as_slice(), [segment] if *segment == name)
    })
}

fn decode_data_url(locator: &str) -> Option<zeroize::Zeroizing<Vec<u8>>> {
    use base64::Engine as _;
    let (header, payload) = locator.trim().split_once(',')?;
    let header = header.to_ascii_lowercase();
    if !header.starts_with("data:image") || !header.ends_with(";base64") {
        return None;
    }
    if u64::try_from(payload.len() / 4 * 3).ok()? > LEGACY_MEDIA_OBJECT_BYTES_LIMIT {
        return None;
    }
    let bytes = zeroize::Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .ok()?,
    );
    (!bytes.is_empty()
        && u64::try_from(bytes.len()).ok()? <= LEGACY_MEDIA_OBJECT_BYTES_LIMIT
        && lettuce_media::sniff_media_kind(&bytes) == Some(lettuce_media::MediaKind::Image))
    .then_some(bytes)
}

/// Adds every decodable `data:` image an image reference or session
/// background holds as inline media, named by the value's hash.
fn inline_data_urls(authored: &mut LegacyBackupAuthoredPlan) {
    let mut locators = Vec::new();
    for persona in &authored.personas.personas {
        locators.extend(
            persona
                .design_references
                .iter()
                .map(|reference| reference.locator.clone()),
        );
    }
    for lorebook in &authored.lorebooks.lorebooks {
        locators.extend(
            lorebook
                .avatar
                .iter()
                .map(|reference| reference.locator.clone()),
        );
    }
    for character in &authored.characters {
        locators.extend(
            character
                .media
                .background
                .iter()
                .map(|reference| reference.locator.clone()),
        );
        locators.extend(
            character
                .media
                .design_references
                .iter()
                .map(|reference| reference.locator.clone()),
        );
        for scene in &character.scenes {
            locators.extend(
                scene
                    .background
                    .iter()
                    .map(|reference| reference.locator.clone()),
            );
        }
    }
    for group in &authored.groups {
        locators.extend(
            group
                .background
                .iter()
                .map(|reference| reference.locator.clone()),
        );
        if let Some(scene) = &group.starting_scene {
            locators.extend(
                scene
                    .background
                    .iter()
                    .map(|reference| reference.locator.clone()),
            );
        }
    }
    locators.extend(
        session_backgrounds(authored)
            .into_iter()
            .map(|background| background.value),
    );
    let media = &mut authored.configuration.source.media;
    for locator in locators {
        if !locator
            .trim()
            .to_ascii_lowercase()
            .starts_with("data:image")
            || inline_media(media, &locator).is_some()
        {
            continue;
        }
        if let Some(bytes) = decode_data_url(&locator) {
            media.push(LegacyBackupMedia::from_bytes(
                LegacyBackupMediaRoot::Inline,
                vec![inline_name(&locator)],
                bytes,
            ));
        }
    }
}

/// The background a legacy direct session set for itself: `None` follows the
/// scene or character, an empty value shows none.
#[must_use]
pub fn legacy_direct_session_background(column: Option<&str>) -> Option<String> {
    column.map(str::to_owned)
}

/// The background a legacy group session set for itself (its
/// `backgroundImagePath` override): `None` follows the group, an empty value
/// shows none.
#[must_use]
pub fn legacy_group_session_background(config_overrides_json: &str) -> Option<String> {
    let overrides = serde_json::from_str::<serde_json::Value>(config_overrides_json).ok()?;
    let value = overrides.as_object()?.get("backgroundImagePath")?;
    Some(value.as_str().unwrap_or_default().to_owned())
}

#[derive(serde::Deserialize)]
struct BackgroundSession {
    id: String,
    #[serde(default)]
    background_image_path: Option<String>,
}

#[derive(serde::Deserialize)]
struct BackgroundGroupSession {
    id: String,
    #[serde(default)]
    config_overrides: String,
}

struct SessionBackground {
    session_id: String,
    group: bool,
    value: String,
}

fn session_backgrounds(authored: &LegacyBackupAuthoredPlan) -> Vec<SessionBackground> {
    let document = |kind| {
        authored
            .configuration
            .source
            .documents
            .iter()
            .find(|document| document.kind == kind)
    };
    let mut backgrounds = Vec::new();
    if let Some(sessions) = document(LegacyBackupDocumentKind::Sessions)
        .and_then(|document| serde_json::from_slice::<Vec<BackgroundSession>>(&document.bytes).ok())
    {
        backgrounds.extend(sessions.into_iter().filter_map(|session| {
            Some(SessionBackground {
                value: legacy_direct_session_background(session.background_image_path.as_deref())?,
                session_id: session.id,
                group: false,
            })
        }));
    }
    if let Some(sessions) = document(LegacyBackupDocumentKind::GroupSessions).and_then(|document| {
        serde_json::from_slice::<Vec<BackgroundGroupSession>>(&document.bytes).ok()
    }) {
        backgrounds.extend(sessions.into_iter().filter_map(|session| {
            Some(SessionBackground {
                value: legacy_group_session_background(&session.config_overrides)?,
                session_id: session.id,
                group: true,
            })
        }));
    }
    backgrounds
}

/// Every session background image becomes a media candidate; one whose image
/// is gone or unreadable is recorded (legacy showed no background).
fn plan_session_backgrounds<'a>(
    authored: &'a LegacyBackupAuthoredPlan,
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    references: &mut u32,
    skipped: &mut Vec<LegacyImportSkip>,
) -> Result<(), LegacyBackupMediaPlanError> {
    let source = &authored.configuration.source.media;
    for background in session_backgrounds(authored) {
        let locator = background.value.trim();
        if locator.is_empty() {
            continue;
        }
        let field = if background.group {
            "group_sessions.background_image_path"
        } else {
            "sessions.background_image_path"
        };
        let reference = LegacyMediaReference {
            locator: locator.to_owned(),
        };
        let media = match image_media(source, &reference) {
            Ok(Some(media)) => media,
            Ok(None) => {
                skipped.push(legacy_value_skip(
                    field,
                    &background.session_id,
                    LegacyImportSkipReason::MissingMediaFile,
                ));
                continue;
            }
            Err(_) => {
                skipped.push(legacy_value_skip(
                    field,
                    &background.session_id,
                    LegacyImportSkipReason::MalformedLegacyValue,
                ));
                continue;
            }
        };
        if let Some(reason) = unusable_image(Some(media)) {
            skipped.push(legacy_value_skip(field, &background.session_id, reason));
            continue;
        }
        let media_use = LegacyMediaUse::ConversationBackground {
            session_id: background.session_id.clone(),
            group: background.group,
        };
        if planned
            .get(&archive_path(media))
            .is_some_and(|item| item.uses.contains(&media_use))
        {
            continue;
        }
        add_planned(planned, media, media_use, references)?;
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct AttachmentSession {
    #[serde(default)]
    messages: Vec<AttachmentMessage>,
}

#[derive(serde::Deserialize)]
struct AttachmentMessage {
    #[serde(default)]
    attachments: Option<String>,
    #[serde(default)]
    variants: Vec<AttachmentVariant>,
}

#[derive(serde::Deserialize)]
struct AttachmentVariant {
    #[serde(default)]
    attachments: Option<String>,
}

/// Every persisted attachment of direct messages, group messages and group
/// variants becomes a media candidate. Files that are gone, outside
/// `sessions/`, or not an image or audio format ingestion accepts are
/// recorded instead (legacy rendered them broken or not at all).
fn plan_attachments<'a>(
    authored: &'a LegacyBackupAuthoredPlan,
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    references: &mut u32,
    skipped: &mut Vec<LegacyImportSkip>,
) -> Result<(), LegacyBackupMediaPlanError> {
    let source = &authored.configuration.source;
    for kind in [
        LegacyBackupDocumentKind::Sessions,
        LegacyBackupDocumentKind::GroupSessions,
    ] {
        let Some(document) = source
            .documents
            .iter()
            .find(|document| document.kind == kind)
        else {
            continue;
        };
        let Ok(sessions) = serde_json::from_slice::<Vec<AttachmentSession>>(&document.bytes) else {
            continue;
        };
        let columns = sessions.iter().flat_map(|session| {
            session.messages.iter().flat_map(|message| {
                std::iter::once(message.attachments.as_deref()).chain(
                    message
                        .variants
                        .iter()
                        .map(|variant| variant.attachments.as_deref()),
                )
            })
        });
        for raw in columns.flatten() {
            for attachment in crate::legacy_message_attachments(raw) {
                plan_attachment(&source.media, planned, references, skipped, &attachment)?;
            }
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct PlaygroundEntry {
    id: String,
    #[serde(default)]
    images_json: String,
}

/// Every image of a legacy playground history entry (legacy wrote it to
/// `images/<assetId>.<ext>`) becomes a generated-image candidate; images whose
/// file is gone, not unique or not an image are recorded.
fn plan_playground_images<'a>(
    authored: &'a LegacyBackupAuthoredPlan,
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    references: &mut u32,
    skipped: &mut Vec<LegacyImportSkip>,
) -> Result<(), LegacyBackupMediaPlanError> {
    let source = &authored.configuration.source;
    let Some(document) = source
        .documents
        .iter()
        .find(|document| document.kind == LegacyBackupDocumentKind::PlaygroundGenerations)
    else {
        return Ok(());
    };
    let Ok(entries) = serde_json::from_slice::<Vec<PlaygroundEntry>>(&document.bytes) else {
        return Ok(());
    };
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        if entry.id.trim().is_empty() || !seen.insert(entry.id.clone()) {
            continue;
        }
        let Some(images) = crate::legacy_playground_images(&entry.images_json) else {
            continue;
        };
        for (ordinal, image) in images.iter().enumerate() {
            let key = format!("{}:{ordinal}", entry.id);
            let skip = |reason| legacy_value_skip("playground_generations.images", &key, reason);
            let reference = LegacyMediaReference {
                locator: image.legacy_asset_id.clone(),
            };
            let media = match image_media(&source.media, &reference) {
                Ok(Some(media)) => media,
                Ok(None) => {
                    skipped.push(skip(LegacyImportSkipReason::MissingMediaFile));
                    continue;
                }
                Err(_) => {
                    skipped.push(skip(LegacyImportSkipReason::MalformedLegacyValue));
                    continue;
                }
            };
            if let Some(reason) = unusable_image(Some(media)) {
                skipped.push(skip(reason));
                continue;
            }
            let media_use = LegacyMediaUse::PlaygroundImage {
                generation_id: entry.id.clone(),
                ordinal: bounded_ordinal(ordinal)?,
            };
            add_planned(planned, media, media_use, references)?;
        }
    }
    Ok(())
}

fn plan_attachment<'a>(
    source: &'a [LegacyBackupMedia],
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    references: &mut u32,
    skipped: &mut Vec<LegacyImportSkip>,
    attachment: &crate::LegacyMessageAttachment,
) -> Result<(), LegacyBackupMediaPlanError> {
    let skip = |reason| legacy_value_skip("messages.attachments", &attachment.id, reason);
    if attachment.is_placeholder() {
        return Ok(());
    }
    let Some(path) = attachment.stored_path() else {
        skipped.push(skip(LegacyImportSkipReason::MissingMediaFile));
        return Ok(());
    };
    let segments = path.split('/').collect::<Vec<_>>();
    let media = match segments.split_first() {
        Some((&"sessions", rest))
            if !rest.is_empty() && rest.iter().all(|segment| safe_component(segment, true)) =>
        {
            exact_media(source, LegacyBackupMediaRoot::Sessions, rest)
        }
        _ => None,
    };
    let Some(media) = media else {
        skipped.push(skip(LegacyImportSkipReason::MissingMediaFile));
        return Ok(());
    };
    if media.byte_len > LEGACY_MEDIA_OBJECT_BYTES_LIMIT {
        skipped.push(skip(LegacyImportSkipReason::MalformedLegacyValue));
        return Ok(());
    }
    let kind = media.kind().ok().flatten();
    let audio = match kind {
        Some(lettuce_media::MediaKind::Image) => false,
        Some(lettuce_media::MediaKind::Audio) => true,
        _ => {
            skipped.push(skip(LegacyImportSkipReason::MalformedLegacyValue));
            return Ok(());
        }
    };
    let label = attachment.label().map(|(label, changed)| {
        if changed {
            skipped.push(legacy_value_skip(
                "messages.attachments.filename",
                &attachment.id,
                LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        label
    });
    let media_use = LegacyMediaUse::MessageAttachment {
        attachment_id: attachment.id.clone(),
        audio,
        label,
    };
    if planned
        .get(&archive_path(media))
        .is_some_and(|item| item.uses.contains(&media_use))
    {
        return Ok(());
    }
    add_planned(planned, media, media_use, references)
}

fn add_planned<'a>(
    planned: &mut BTreeMap<String, PlannedMedia<'a>>,
    media: &'a LegacyBackupMedia,
    media_use: LegacyMediaUse,
    references: &mut u32,
) -> Result<(), LegacyBackupMediaPlanError> {
    *references = references
        .checked_add(1)
        .ok_or(LegacyBackupMediaPlanError::ReferenceLimit)?;
    let path = archive_path(media);
    planned
        .entry(path)
        .or_insert_with(|| PlannedMedia {
            media,
            uses: Vec::new(),
        })
        .uses
        .push(media_use);
    Ok(())
}

fn exact_media<'a>(
    media: &'a [LegacyBackupMedia],
    root: LegacyBackupMediaRoot,
    expected: &[&str],
) -> Option<&'a LegacyBackupMedia> {
    media.iter().find(|media| {
        media.root == root
            && media
                .relative_segments
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied())
    })
}

pub(crate) fn archive_path(media: &LegacyBackupMedia) -> String {
    let root = match media.root {
        LegacyBackupMediaRoot::Images => "images",
        LegacyBackupMediaRoot::Avatars => "avatars",
        LegacyBackupMediaRoot::Attachments => "attachments",
        LegacyBackupMediaRoot::Sessions => "sessions",
        LegacyBackupMediaRoot::GeneratedImages => "generated_images",
        LegacyBackupMediaRoot::Inline => "inline",
    };
    format!("{root}/{}", media.relative_segments.join("/"))
}

fn safe_component(value: &str, allow_dot: bool) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_')
                || allow_dot && character == '.'
        })
}

fn image_extension(filename: &str) -> bool {
    filename.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "webp"
        )
    })
}

fn image_stem(filename: &str) -> Option<&str> {
    let (stem, _) = filename.rsplit_once('.')?;
    image_extension(filename).then_some(stem)
}

fn bounded_ordinal(value: usize) -> Result<u32, LegacyBackupMediaPlanError> {
    u32::try_from(value).map_err(|_| LegacyBackupMediaPlanError::ReferenceLimit)
}

#[cfg(test)]
mod tests {
    use lettuce_types::ContentHash;
    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    use super::*;
    use crate::{
        LegacyBackupDocument, LegacyBackupDocumentKind, LegacyBackupInventory,
        plan_legacy_backup_authored, plan_legacy_backup_configuration,
    };

    fn id(value: u128) -> String {
        uuid::Uuid::from_u128(value).to_string()
    }

    fn document(kind: LegacyBackupDocumentKind, value: Value) -> LegacyBackupDocument {
        LegacyBackupDocument {
            kind,
            bytes: Zeroizing::new(serde_json::to_vec(&value).expect("fixture document")),
        }
    }

    fn media(root: LegacyBackupMediaRoot, segments: &[&str], bytes: &[u8]) -> LegacyBackupMedia {
        LegacyBackupMedia::from_bytes(
            root,
            segments.iter().map(|value| (*value).to_owned()).collect(),
            Zeroizing::new(bytes.to_vec()),
        )
    }

    fn authored(
        documents: Vec<LegacyBackupDocument>,
        media: Vec<LegacyBackupMedia>,
    ) -> LegacyBackupAuthoredPlan {
        let inventory = LegacyBackupInventory {
            warnings: Vec::new(),
            version: 1,
            created_at: 1,
            app_version: "legacy".into(),
            source_hash: ContentHash::parse("33".repeat(32)).expect("source hash"),
            documents,
            media,
        };
        let configuration =
            plan_legacy_backup_configuration(inventory).expect("configuration plan");
        plan_legacy_backup_authored(configuration).expect("authored plan")
    }

    fn png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        bytes
    }

    fn image(name: &str) -> Vec<u8> {
        let mut bytes = png();
        bytes.extend_from_slice(name.as_bytes());
        bytes
    }

    fn wav() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&28_u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 0, 1, 0, 0x44, 0xac, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0]);
        bytes
    }

    #[test]
    fn persisted_message_attachments_become_media_and_the_rest_is_recorded() {
        let attachment = |id: &str, path: Option<&str>, data: &str, filename: Option<&str>| json!({"id": id, "data": data, "mimeType": "image/png", "filename": filename, "storagePath": path});
        let direct = json!([
            attachment(
                "user-image",
                Some("sessions/char/session/user_m1_user-image.webp"),
                "",
                Some("photo.png")
            ),
            attachment(
                "voice",
                Some("sessions/char/session/user_m1_voice.wav"),
                "",
                None
            ),
            attachment("placeholder", None, "", None),
            attachment("inline-only", None, "data:image/png;base64,AAAA", None),
            attachment(
                "gone",
                Some("sessions/char/session/ai_m2_gone.webp"),
                "",
                None
            ),
            attachment(
                "broken",
                Some("sessions/char/session/ai_m2_broken.webp"),
                "",
                None
            ),
            attachment("escape", Some("../app.db"), "", None),
        ])
        .to_string();
        let group_variant = json!([attachment(
            "generated",
            Some("sessions/group/session/ai_m3_generated.webp"),
            "",
            Some("a lighthouse\nat dusk")
        )])
        .to_string();
        let documents = vec![document(
            LegacyBackupDocumentKind::Sessions,
            json!([{"id": "session", "messages": [
                {"id": "m1", "attachments": direct, "variants": []},
                {"id": "m3", "attachments": group_variant, "variants": [
                    {"id": "v1", "attachments": group_variant}
                ]}
            ]}]),
        )];
        let plan = plan_legacy_backup_authored_media(authored(
            documents,
            vec![
                media(
                    LegacyBackupMediaRoot::Sessions,
                    &["char", "session", "user_m1_user-image.webp"],
                    &png(),
                ),
                media(
                    LegacyBackupMediaRoot::Sessions,
                    &["char", "session", "user_m1_voice.wav"],
                    &wav(),
                ),
                media(
                    LegacyBackupMediaRoot::Sessions,
                    &["char", "session", "ai_m2_broken.webp"],
                    b"not an image",
                ),
                media(
                    LegacyBackupMediaRoot::Sessions,
                    &["group", "session", "ai_m3_generated.webp"],
                    &png(),
                ),
            ],
        ))
        .expect("attachment media plan");
        let uses = plan
            .media
            .media
            .iter()
            .map(|candidate| (candidate.relative_path.as_str(), candidate.uses.clone()))
            .collect::<Vec<_>>();
        let attachment_use =
            |id: &str, audio: bool, label: Option<&str>| LegacyMediaUse::MessageAttachment {
                attachment_id: id.to_owned(),
                audio,
                label: label.map(str::to_owned),
            };
        assert_eq!(
            uses,
            vec![
                (
                    "sessions/char/session/user_m1_user-image.webp",
                    vec![attachment_use("user-image", false, Some("photo.png"))]
                ),
                (
                    "sessions/char/session/user_m1_voice.wav",
                    vec![attachment_use("voice", true, None)]
                ),
                (
                    "sessions/group/session/ai_m3_generated.webp",
                    vec![attachment_use(
                        "generated",
                        false,
                        Some("a lighthouse at dusk")
                    )]
                ),
            ]
        );
        let skip = |field: &str, id: &str, reason| legacy_value_skip(field, id, reason);
        let mut expected = vec![
            skip(
                "messages.attachments",
                "inline-only",
                LegacyImportSkipReason::MissingMediaFile,
            ),
            skip(
                "messages.attachments",
                "gone",
                LegacyImportSkipReason::MissingMediaFile,
            ),
            skip(
                "messages.attachments",
                "broken",
                LegacyImportSkipReason::MalformedLegacyValue,
            ),
            skip(
                "messages.attachments",
                "escape",
                LegacyImportSkipReason::MissingMediaFile,
            ),
            skip(
                "messages.attachments.filename",
                "generated",
                LegacyImportSkipReason::MalformedLegacyValue,
            ),
        ];
        expected.sort();
        expected.dedup();
        assert_eq!(plan.media.skipped, expected);
    }

    #[test]
    fn authored_media_resolves_every_slot_and_deduplicates_shared_images() {
        let persona = id(1);
        let first_character = id(2);
        let second_character = id(3);
        let lorebook = id(4);
        let character_scene = id(5);
        let group = id(6);
        let group_scene = id(7);
        let starting_scene = serde_json::to_string(&json!({
            "id": group_scene,
            "content": "Group scene",
            "backgroundImagePath": "shared",
            "createdAt": 1
        }))
        .expect("group scene");
        let documents = vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona,
                    "title": "User",
                    "description": "User profile",
                    "avatar_path": "persona.webp",
                    "design_reference_image_ids": "[\"shared\"]",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook,
                    "name": "World",
                    "avatar_path": "lorebook",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([
                    {
                        "id": first_character,
                        "name": "Mira",
                        "avatar_path": "mira.png",
                        "background_image_path": "shared",
                        "design_reference_image_ids": "[\"design\"]",
                        "scenes": [{
                            "id": character_scene,
                            "content": "Scene",
                            "background_image_path": "scene",
                            "created_at": 1
                        }],
                        "created_at": 1,
                        "updated_at": 1
                    },
                    {
                        "id": second_character,
                        "name": "Sol",
                        "created_at": 1,
                        "updated_at": 1
                    }
                ]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group,
                    "name": "Crew",
                    "character_ids": format!("[\"{first_character}\",\"{second_character}\"]"),
                    "starting_scene": starting_scene,
                    "background_image_path": "group",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ];
        let source_media = vec![
            media(
                LegacyBackupMediaRoot::Avatars,
                &[&format!("persona-{persona}"), "persona.webp"],
                &image("persona avatar"),
            ),
            media(
                LegacyBackupMediaRoot::Avatars,
                &[&format!("character-{first_character}"), "mira.png"],
                &image("character avatar"),
            ),
            media(
                LegacyBackupMediaRoot::Avatars,
                &[
                    &format!("character-{first_character}"),
                    "avatar_banner.webp",
                ],
                &image("character banner"),
            ),
            media(
                LegacyBackupMediaRoot::Images,
                &["shared.webp"],
                &image("shared"),
            ),
            media(
                LegacyBackupMediaRoot::Images,
                &["lorebook.png"],
                &image("book"),
            ),
            media(
                LegacyBackupMediaRoot::Images,
                &["design.jpg"],
                &image("design"),
            ),
            media(
                LegacyBackupMediaRoot::Images,
                &["scene.webp"],
                &image("scene"),
            ),
            media(
                LegacyBackupMediaRoot::Images,
                &["group.png"],
                &image("group"),
            ),
        ];

        let plan = plan_legacy_backup_authored_media(authored(documents, source_media))
            .expect("media plan");
        assert_eq!(plan.media.media.len(), 8);
        assert!(
            plan.media
                .media
                .iter()
                .any(|candidate| candidate.relative_path.ends_with("/avatar_banner.webp"))
        );
        let shared = plan
            .media
            .media
            .iter()
            .find(|candidate| candidate.relative_path == "images/shared.webp")
            .expect("shared image");
        assert_eq!(shared.uses.len(), 3);
        assert!(
            shared
                .uses
                .iter()
                .any(|usage| matches!(usage, LegacyMediaUse::GroupSceneBackground { .. }))
        );
        assert_eq!(
            shared.content_hash,
            ContentHash::parse(blake3::hash(&image("shared")).to_hex().to_string()).expect("hash")
        );
    }

    #[test]
    fn data_url_images_and_session_backgrounds_become_media() {
        use base64::Engine as _;
        let first = id(40);
        let second = id(41);
        let group = id(42);
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png())
        );
        let overrides =
            |value: Value| json!({"version": 1, "backgroundImagePath": value}).to_string();
        let documents = vec![
            document(
                LegacyBackupDocumentKind::Characters,
                json!([
                    {
                        "id": first,
                        "name": "Mira",
                        "background_image_path": "https://example.com/bg.png",
                        "created_at": 1,
                        "updated_at": 1
                    },
                    {"id": second, "name": "Sol", "created_at": 1, "updated_at": 1}
                ]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group,
                    "name": "Crew",
                    "character_ids": format!("[\"{first}\",\"{second}\"]"),
                    "background_image_path": data_url,
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Sessions,
                json!([
                    {"id": "direct-image", "background_image_path": "room"},
                    {"id": "direct-hidden", "background_image_path": ""},
                    {"id": "direct-inherit", "background_image_path": null}
                ]),
            ),
            document(
                LegacyBackupDocumentKind::GroupSessions,
                Value::Array(
                    [
                        ("group-override", overrides(json!(data_url))),
                        ("group-hidden", overrides(Value::Null)),
                        ("group-inherit", "{\"version\":1}".to_owned()),
                        ("group-gone", overrides(json!("gone"))),
                        ("group-broken", overrides(json!("data:image/png;base64,!!"))),
                    ]
                    .into_iter()
                    .map(|(session, config_overrides)| {
                        json!({
                            "id": session,
                            "group_character_id": group,
                            "name": "Crew",
                            "created_at": 1,
                            "updated_at": 1,
                            "config_overrides": config_overrides
                        })
                    })
                    .collect(),
                ),
            ),
        ];
        let plan = plan_legacy_backup_authored_media(authored(
            documents,
            vec![media(LegacyBackupMediaRoot::Images, &["room.png"], &png())],
        ))
        .expect("media plan");
        let inline = format!("inline/{}", blake3::hash(data_url.as_bytes()).to_hex());
        let uses = plan
            .media
            .media
            .iter()
            .map(|candidate| (candidate.relative_path.clone(), candidate.uses.clone()))
            .collect::<Vec<_>>();
        let background = |session: &str, group| LegacyMediaUse::ConversationBackground {
            session_id: session.to_owned(),
            group,
        };
        assert_eq!(
            uses,
            vec![
                (
                    "images/room.png".to_owned(),
                    vec![background("direct-image", false)]
                ),
                (
                    inline.clone(),
                    vec![
                        LegacyMediaUse::GroupBackground {
                            group_id: group.parse().expect("group id")
                        },
                        background("group-override", true),
                    ]
                ),
            ]
        );
        let candidate = &plan.media.media[1];
        assert_eq!(candidate.byte_len, png().len() as u64);
        assert_eq!(
            candidate.content_hash,
            ContentHash::parse(blake3::hash(&png()).to_hex().to_string()).expect("hash")
        );
        assert!(plan.authored.characters[0].media.background.is_none());
        let mut expected = vec![
            media_skip(
                LegacyImportSkipKind::CharacterMedia,
                format!("{first}:background"),
                LegacyImportSkipReason::MissingMediaFile,
            ),
            legacy_value_skip(
                "group_sessions.background_image_path",
                "group-gone",
                LegacyImportSkipReason::MissingMediaFile,
            ),
            legacy_value_skip(
                "group_sessions.background_image_path",
                "group-broken",
                LegacyImportSkipReason::MissingMediaFile,
            ),
        ];
        expected.sort();
        assert_eq!(plan.media.skipped, expected);
        assert_eq!(
            legacy_direct_session_background(Some("")),
            Some(String::new())
        );
        assert_eq!(legacy_direct_session_background(None), None);
        assert_eq!(
            legacy_group_session_background(&overrides(Value::Null)),
            Some(String::new())
        );
        assert_eq!(legacy_group_session_background("{\"version\":1}"), None);
    }

    #[test]
    fn files_that_are_not_images_are_left_out_instead_of_stopping_the_import() {
        let persona = id(60);
        let character = id(61);
        let documents = vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona,
                    "title": "User",
                    "description": "User profile",
                    "avatar_path": "persona.webp",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character,
                    "name": "Mira",
                    "avatar_path": "mira.png",
                    "background_image_path": "room",
                    "design_reference_image_ids": "[\"drawing\",\"kept\"]",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Sessions,
                json!([{"id": "session", "background_image_path": "room"}]),
            ),
        ];
        let plan = plan_legacy_backup_authored_media(authored(
            documents,
            vec![
                media(
                    LegacyBackupMediaRoot::Avatars,
                    &[&format!("persona-{persona}"), "persona.webp"],
                    b"",
                ),
                media(
                    LegacyBackupMediaRoot::Avatars,
                    &[&format!("character-{character}"), "mira.png"],
                    b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                ),
                media(
                    LegacyBackupMediaRoot::Avatars,
                    &[&format!("character-{character}"), "avatar_banner.webp"],
                    b"not an image",
                ),
                media(LegacyBackupMediaRoot::Images, &["room.png"], b"BM"),
                media(LegacyBackupMediaRoot::Images, &["drawing.png"], &wav()),
                media(LegacyBackupMediaRoot::Images, &["kept.png"], &png()),
            ],
        ))
        .expect("unusable files are left out");
        assert!(plan.authored.personas.personas[0].avatar.is_none());
        let imported = &plan.authored.characters[0].media;
        assert!(imported.avatar.is_none());
        assert!(imported.banner.is_none());
        assert!(imported.background.is_none());
        assert_eq!(imported.design_references.len(), 1);
        assert_eq!(plan.media.media.len(), 1);
        assert_eq!(plan.media.media[0].relative_path, "images/kept.png");
        assert_eq!(plan.media.skipped.len(), 6);
        assert!(
            plan.media
                .skipped
                .iter()
                .all(|skip| skip.reason == LegacyImportSkipReason::MalformedLegacyValue)
        );
    }

    #[test]
    fn missing_authored_media_is_cleared_and_recorded_and_the_first_legacy_extension_wins() {
        let persona = id(20);
        let character = id(21);
        let scene = id(22);
        let documents = vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona,
                    "title": "User",
                    "description": "User profile",
                    "avatar_path": "gone.png",
                    "avatar_crop_x": 0.1,
                    "avatar_crop_y": 0.1,
                    "avatar_crop_scale": 1.0,
                    "design_reference_image_ids": "[\"shared\"]",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character,
                    "name": "Mira",
                    "avatar_path": "mira.png",
                    "background_image_path": "absent",
                    "design_reference_image_ids": "[\"kept\",\"gone\"]",
                    "scenes": [{
                        "id": scene,
                        "content": "Scene",
                        "background_image_path": "gone",
                        "created_at": 1
                    }],
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ];
        let plan = plan_legacy_backup_authored_media(authored(
            documents.clone(),
            vec![media(
                LegacyBackupMediaRoot::Images,
                &["kept.png"],
                &image("kept"),
            )],
        ))
        .expect("missing media is pruned");
        let persona_plan = &plan.authored.personas.personas[0];
        assert!(persona_plan.avatar.is_none() && persona_plan.avatar_crop.is_none());
        assert!(persona_plan.design_references.is_empty());
        let character_plan = &plan.authored.characters[0];
        assert!(character_plan.media.avatar.is_none());
        assert!(character_plan.media.background.is_none());
        assert_eq!(character_plan.media.design_references.len(), 1);
        assert!(character_plan.scenes[0].background.is_none());
        assert_eq!(plan.media.media.len(), 1);
        let keys = plan
            .media
            .skipped
            .iter()
            .map(|skip| (skip.kind, skip.source_key.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                (LegacyImportSkipKind::PersonaAvatar, persona.clone()),
                (
                    LegacyImportSkipKind::PersonaDesignReference,
                    format!("{persona}:shared")
                ),
                (
                    LegacyImportSkipKind::CharacterMedia,
                    format!("{character}:avatar")
                ),
                (
                    LegacyImportSkipKind::CharacterMedia,
                    format!("{character}:background")
                ),
                (
                    LegacyImportSkipKind::CharacterMedia,
                    format!("{character}:design:gone")
                ),
                (
                    LegacyImportSkipKind::CharacterMedia,
                    format!("{character}:scene:{scene}")
                ),
            ]
        );
        let ambiguous = plan_legacy_backup_authored_media(authored(
            documents,
            vec![
                media(
                    LegacyBackupMediaRoot::Images,
                    &["shared.webp"],
                    &image("two"),
                ),
                media(
                    LegacyBackupMediaRoot::Images,
                    &["shared.png"],
                    &image("one"),
                ),
            ],
        ))
        .expect("the image legacy showed is used");
        assert_eq!(ambiguous.media.media[0].relative_path, "images/shared.png");
    }

    #[test]
    fn an_unsafe_image_reference_is_cleared_instead_of_stopping_the_import() {
        let plan = plan_legacy_backup_authored_media(authored(
            vec![document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": id(20),
                    "title": "User",
                    "description": "User profile",
                    "avatar_path": "../../avatar.png",
                    "design_reference_image_ids": "[\"C:/Users/me/picture.png\"]",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            )],
            Vec::new(),
        ))
        .expect("the references are cleared");
        let persona = &plan.authored.personas.personas[0];
        assert!(persona.avatar.is_none() && persona.design_references.is_empty());
        assert_eq!(plan.media.skipped.len(), 2);
    }
}
