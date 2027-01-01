//! SQLite persistence for the authored character graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lettuce_characters::{
    Character, CharacterDefaults, CharacterDependencyReader, CharacterDetails, CharacterMedia,
    CharacterMediaLink, CharacterMediaSlot, CharacterPresentationV1, CharacterProfile,
    CharacterProvenance, CharacterRepository, CharacterSearch, ConversationStarter,
    ConversationStarterDraftUpdate, CreateCharacterPlan, DependencyReference, DependencyReport,
    IdRemap, ImageRecommendation, LifecycleStatus, ProfileDuplicateRepository,
    ProfileDuplicateRequest, ProfileDuplicateResult, RepositoryError, RetainedExternalReferences,
    Scene, SceneAssetLink, SceneAssetSlot, SceneDocumentV1, SceneDraftUpdate, SceneOwner,
    ScenePart, SceneRepository, SceneVariant, SceneVariantDraftUpdate, Selection, StarterMessage,
    StarterRepository, StarterRole, UnresolvedLegacyReference, WidgetImageSource, WidgetNode,
};
use lettuce_companions::initial_soul_state;
use lettuce_types::{
    AssetId, CharacterId, ConversationStarterId, LorebookId, Page, PageRequest, PromptDocumentId,
    Revision, SceneAssetLinkId, SceneId, SceneVariantId, StarterMessageId, TimestampMillis,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::Database;

const PROFILE_VERSION: u32 = 1;
const PROVENANCE_VERSION: u32 = 1;
const DEFAULTS_VERSION: u32 = 1;
const PRESENTATION_VERSION: u32 = 1;
const RECOMMENDATION_VERSION: u32 = 1;
const DOCUMENT_VERSION: u32 = 1;
const LOREBOOK_VERSION: u32 = 1;

use super::{Envelope, cursor_decode, cursor_encode};

fn encode<T: Serialize>(value: &T, version: u32) -> Result<String, RepositoryError> {
    serde_json::to_string(&Envelope {
        format_version: version,
        value,
    })
    .map_err(|_| {
        RepositoryError::Invalid(lettuce_characters::ValidationError::Invariant {
            field: "character.encoded",
        })
    })
}

fn decode<T: DeserializeOwned, S: AsRef<str>>(
    payload: S,
    version: u32,
) -> Result<T, rusqlite::Error> {
    let envelope: Envelope<T> =
        serde_json::from_str(payload.as_ref()).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if envelope.format_version != version {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(envelope.value)
}

fn invalid() -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

/// Carries a companion's newly authored Soul facts into the Souls of its chats; a synced character brings none along.
fn follow_authored_soul_facts(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    defaults: &CharacterDefaults,
    synced: bool,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    if defaults.interaction_mode == lettuce_characters::InteractionMode::Companion
        && !synced
        && let Some(config) = defaults.companion_soul.as_ref()
    {
        crate::companion::soul_adapter::add_authored_facts_to_chat_souls_in(
            tx,
            character_id,
            config,
            now,
        )
        .map_err(|error| RepositoryError::Storage {
            reason: format!("{error:?}"),
        })?;
    }
    Ok(())
}

/// Rejects companion settings no chat could form its Soul from.
fn validate_authored_soul(
    defaults: &CharacterDefaults,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    if defaults.interaction_mode == lettuce_characters::InteractionMode::Companion {
        initial_soul_state(defaults.companion_soul.as_ref(), now).map_err(|error| {
            RepositoryError::Storage {
                reason: format!("{error:?}"),
            }
        })?;
    }
    Ok(())
}

/// Gives a new companion chat its own Soul from the character's authored settings.
pub(crate) fn ensure_companion_soul_in(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    conversation_id: lettuce_types::ConversationId,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    let defaults: String = tx
        .query_row(
            "SELECT defaults_json FROM characters WHERE id = ?1",
            [character_id.to_string()],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let defaults: CharacterDefaults = decode(defaults, DEFAULTS_VERSION).map_err(db_error)?;
    let storage = |error| RepositoryError::Storage {
        reason: format!("{error:?}"),
    };
    crate::companion::soul_adapter::ensure_chat_soul_in(
        tx,
        character_id,
        conversation_id,
        defaults.companion_soul.as_ref(),
        now,
    )
    .map_err(storage)
}

fn db_error(error: rusqlite::Error) -> RepositoryError {
    match error {
        rusqlite::Error::InvalidQuery => {
            RepositoryError::Invalid(lettuce_characters::ValidationError::Invariant {
                field: "character.storage",
            })
        }
        rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code == 1555 || code.extended_code == 2067 =>
        {
            RepositoryError::AlreadyExists
        }
        rusqlite::Error::SqliteFailure(code, _) if code.extended_code == 787 => {
            RepositoryError::Invalid(lettuce_characters::ValidationError::InvalidReference {
                field: "character.reference",
            })
        }
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            RepositoryError::Invalid(lettuce_characters::ValidationError::Invariant {
                field: "character.storage",
            })
        }
        _ => RepositoryError::Storage {
            reason: "db error: a stored value is not recognised".to_owned(),
        },
    }
}

fn validate(value: Result<(), lettuce_characters::ValidationError>) -> Result<(), RepositoryError> {
    value.map_err(RepositoryError::Invalid)
}

fn status_name(value: LifecycleStatus) -> &'static str {
    match value {
        LifecycleStatus::Active => "active",
        LifecycleStatus::Archived => "archived",
    }
}

fn status_from_name(value: &str) -> Result<LifecycleStatus, rusqlite::Error> {
    match value {
        "active" => Ok(LifecycleStatus::Active),
        "archived" => Ok(LifecycleStatus::Archived),
        _ => Err(invalid()),
    }
}

fn canonical_name(value: &str) -> String {
    value.to_lowercase()
}

fn interaction_name(value: lettuce_characters::InteractionMode) -> &'static str {
    match value {
        lettuce_characters::InteractionMode::Roleplay => "roleplay",
        lettuce_characters::InteractionMode::Companion => "companion",
    }
}

fn interaction_from_name(
    value: &str,
) -> Result<lettuce_characters::InteractionMode, rusqlite::Error> {
    match value {
        "roleplay" => Ok(lettuce_characters::InteractionMode::Roleplay),
        "companion" => Ok(lettuce_characters::InteractionMode::Companion),
        _ => Err(invalid()),
    }
}

fn memory_name(value: lettuce_characters::MemoryPolicy) -> &'static str {
    match value {
        lettuce_characters::MemoryPolicy::Manual => "manual",
        lettuce_characters::MemoryPolicy::Dynamic => "dynamic",
    }
}

fn memory_from_name(value: &str) -> Result<lettuce_characters::MemoryPolicy, rusqlite::Error> {
    match value {
        "manual" => Ok(lettuce_characters::MemoryPolicy::Manual),
        "dynamic" => Ok(lettuce_characters::MemoryPolicy::Dynamic),
        _ => Err(invalid()),
    }
}

fn media_slot_name(value: CharacterMediaSlot) -> &'static str {
    match value {
        CharacterMediaSlot::AvatarOriginal => "avatar_original",
        CharacterMediaSlot::Banner => "banner",
        CharacterMediaSlot::Background => "background",
        CharacterMediaSlot::DesignReference => "design_reference",
    }
}

fn media_slot_from_name(value: &str) -> Result<CharacterMediaSlot, rusqlite::Error> {
    match value {
        "avatar_original" => Ok(CharacterMediaSlot::AvatarOriginal),
        "banner" => Ok(CharacterMediaSlot::Banner),
        "background" => Ok(CharacterMediaSlot::Background),
        "design_reference" => Ok(CharacterMediaSlot::DesignReference),
        _ => Err(invalid()),
    }
}

fn scene_slot_name(value: SceneAssetSlot) -> &'static str {
    match value {
        SceneAssetSlot::Background => "background",
        SceneAssetSlot::Inline => "inline",
    }
}

fn scene_slot_from_name(value: &str) -> Result<SceneAssetSlot, rusqlite::Error> {
    match value {
        "background" => Ok(SceneAssetSlot::Background),
        "inline" => Ok(SceneAssetSlot::Inline),
        _ => Err(invalid()),
    }
}

fn role_name(value: StarterRole) -> &'static str {
    match value {
        StarterRole::User => "user",
        StarterRole::Assistant => "assistant",
    }
}

fn role_from_name(value: &str) -> Result<StarterRole, rusqlite::Error> {
    match value {
        "user" => Ok(StarterRole::User),
        "assistant" => Ok(StarterRole::Assistant),
        _ => Err(invalid()),
    }
}

fn id<T: std::str::FromStr>(value: String) -> Result<T, rusqlite::Error> {
    value.parse().map_err(|_| invalid())
}

fn parse_id<T: std::str::FromStr>(value: String) -> Result<T, rusqlite::Error> {
    value.parse().map_err(|_| invalid())
}

fn sql_u64(value: u64) -> Result<i64, RepositoryError> {
    i64::try_from(value).map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })
}

fn rev(value: i64) -> Result<Revision, rusqlite::Error> {
    u64::try_from(value)
        .map(Revision::new)
        .map_err(|_| invalid())
}

fn next_revision(value: Revision) -> Result<Revision, RepositoryError> {
    value.next().map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })
}

fn id_text<T: ToString>(value: Option<T>) -> Option<String> {
    value.map(|value| value.to_string())
}

fn image_assets(
    connection: &Connection,
    ids: impl IntoIterator<Item = AssetId>,
) -> Result<(), RepositoryError> {
    let ids: Vec<_> = ids.into_iter().collect();
    for asset_id in ids {
        let kind = connection
            .query_row(
                "SELECT blob_kind FROM media_assets WHERE id=?1",
                [asset_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.asset",
                },
            ))?;
        if kind != "image" {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.image_asset",
                },
            ));
        }
    }
    Ok(())
}

fn character_row(
    connection: &Connection,
    id: CharacterId,
) -> Result<Option<Character>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT status,name,nickname,normalized_name,normalized_nickname,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,model_profile_id,default_scene_id,default_starter_id,direct_prompt_id,group_roleplay_prompt_id,voice_profile_id,voice_legacy_locator,voice_autoplay,presentation_json,image_recommendation_json,revision,created_at,updated_at,voice_audio_provider_id,voice_provider_voice_id FROM characters WHERE id=?1",
            [id.to_string()],
            |row| parse_character_row(row, id),
        )
        .optional()
}

fn parse_character_row(row: &Row<'_>, id: CharacterId) -> rusqlite::Result<Character> {
    let stored_name = row.get::<_, String>(1)?;
    let stored_nickname = row.get::<_, Option<String>>(2)?;
    let normalized_name = row.get::<_, String>(3)?;
    let normalized_nickname = row.get::<_, Option<String>>(4)?;
    let expected_normalized_nickname = stored_nickname.as_deref().map(canonical_name);
    let profile: CharacterProfile = decode(row.get::<_, String>(5)?, PROFILE_VERSION)?;
    if profile.name != stored_name
        || profile.nickname != stored_nickname
        || canonical_name(&stored_name) != normalized_name
        || expected_normalized_nickname.as_deref() != normalized_nickname.as_deref()
    {
        return Err(invalid());
    }
    let provenance: CharacterProvenance = decode(row.get::<_, String>(6)?, PROVENANCE_VERSION)?;
    let defaults: CharacterDefaults = decode(row.get::<_, String>(7)?, DEFAULTS_VERSION)?;
    if defaults.interaction_mode != interaction_from_name(&row.get::<_, String>(8)?)?
        || defaults.memory_policy
            != defaults
                .interaction_mode
                .memory_policy(memory_from_name(&row.get::<_, String>(9)?)?)
        || defaults.model_profile_id
            != row
                .get::<_, Option<String>>(10)?
                .map(parse_id)
                .transpose()?
        || defaults.default_scene_id
            != row
                .get::<_, Option<String>>(11)?
                .map(parse_id)
                .transpose()?
        || defaults.default_starter_id
            != row
                .get::<_, Option<String>>(12)?
                .map(parse_id)
                .transpose()?
        || defaults.direct_prompt_id
            != row
                .get::<_, Option<String>>(13)?
                .map(parse_id)
                .transpose()?
        || defaults.group_roleplay_prompt_id
            != row
                .get::<_, Option<String>>(14)?
                .map(parse_id)
                .transpose()?
        || defaults.voice_autoplay != (row.get::<_, i64>(17)? != 0)
    {
        return Err(invalid());
    }
    let stored_voice_profile = row
        .get::<_, Option<String>>(15)?
        .map(parse_id)
        .transpose()?;
    let stored_voice_legacy = row.get::<_, Option<String>>(16)?;
    let provider_id = row
        .get::<_, Option<String>>(23)?
        .map(parse_id)
        .transpose()?;
    let provider_voice_id = row.get::<_, Option<String>>(24)?;
    let expected_voice = if let (Some(provider_id), Some(voice_id)) =
        (provider_id, provider_voice_id)
    {
        match &defaults.voice {
            Some(lettuce_characters::VoicePreference::Provider {
                model_id,
                voice_name,
                ..
            }) if stored_voice_profile.is_none() && stored_voice_legacy.is_none() => {
                Some(lettuce_characters::VoicePreference::Provider {
                    provider_id,
                    voice_id,
                    model_id: model_id.clone(),
                    voice_name: voice_name.clone(),
                })
            }
            _ => return Err(invalid()),
        }
    } else {
        match (&stored_voice_profile, stored_voice_legacy) {
            (Some(profile_id), None) => Some(lettuce_characters::VoicePreference::VoiceProfile(
                *profile_id,
            )),
            (None, Some(locator)) => Some(lettuce_characters::VoicePreference::UnresolvedLegacy(
                lettuce_characters::LegacyVoiceLocatorV1 {
                    locator: locator.clone(),
                },
            )),
            (None, None) => None,
            _ => return Err(invalid()),
        }
    };
    if defaults.voice != expected_voice {
        return Err(invalid());
    }
    let presentation: CharacterPresentationV1 =
        decode(row.get::<_, String>(18)?, PRESENTATION_VERSION)?;
    let recommendation: Option<ImageRecommendation> = match row.get::<_, Option<String>>(19)? {
        Some(payload) => decode(&payload, RECOMMENDATION_VERSION)?,
        None => None,
    };
    let character = Character {
        id,
        status: status_from_name(&row.get::<_, String>(0)?)?,
        profile,
        provenance,
        defaults,
        presentation,
        image_recommendation: recommendation,
        media: CharacterMedia::default(),
        revision: rev(row.get(20)?)?,
        created_at: TimestampMillis::new(row.get(21)?),
        updated_at: TimestampMillis::new(row.get(22)?),
    };
    character.validate().map_err(|_| invalid())?;
    Ok(character)
}

pub(crate) fn load_details(
    connection: &Connection,
    character_id: CharacterId,
) -> Result<Option<lettuce_characters::CharacterDetails>, rusqlite::Error> {
    let Some(mut character) = character_row(connection, character_id)? else {
        return Ok(None);
    };
    let mut media = Vec::new();
    let mut statement = connection.prepare(
        "SELECT asset_id,slot,ordinal FROM character_media WHERE character_id=?1 ORDER BY slot,ordinal,asset_id",
    )?;
    for row in statement.query_map([character_id.to_string()], |row| {
        Ok(CharacterMediaLink {
            asset_id: id(row.get(0)?)?,
            slot: media_slot_from_name(&row.get::<_, String>(1)?)?,
            ordinal: row.get::<_, i64>(2)?.try_into().map_err(|_| invalid())?,
        })
    })? {
        media.push(row?);
    }
    character.media = CharacterMedia { links: media };
    let presentation_ids: BTreeSet<AssetId> = connection
        .prepare("SELECT asset_id FROM character_presentation_asset_refs WHERE character_id=?1 ORDER BY asset_id")?
        .query_map([character_id.to_string()], |row| id(row.get(0)?))?
        .collect::<rusqlite::Result<Vec<AssetId>>>()?
        .into_iter()
        .collect();
    if presentation_ids != character.presentation.referenced_asset_ids() {
        return Err(invalid());
    }
    let mut scenes = Vec::new();
    let mut variants = Vec::new();
    let mut scene_stmt = connection.prepare(
        "SELECT id,status,ordinal,content_json,direction,selected_variant_id,revision,created_at,updated_at FROM scenes WHERE character_id=?1 ORDER BY ordinal,id",
    )?;
    for row in scene_stmt.query_map([character_id.to_string()], |row| {
        let scene_id: SceneId = id(row.get(0)?)?;
        let content: SceneDocumentV1 = decode(row.get::<_, String>(3)?, DOCUMENT_VERSION)?;
        let mut assets = Vec::new();
        let mut asset_stmt = connection.prepare(
            "SELECT id,asset_id,slot,ordinal FROM scene_assets WHERE character_id=?1 AND scene_id=?2 ORDER BY slot,ordinal,id",
        )?;
        for asset in asset_stmt.query_map(params![character_id.to_string(), scene_id.to_string()], |asset| {
            Ok(SceneAssetLink {
                id: id(asset.get(0)?)?,
                asset_id: id(asset.get(1)?)?,
                slot: scene_slot_from_name(&asset.get::<_, String>(2)?)?,
                ordinal: asset.get::<_, i64>(3)?.try_into().map_err(|_| invalid())?,
            })
        })? {
            assets.push(asset?);
        }
        Ok(Scene {
            id: scene_id,
            owner: SceneOwner::Character(character_id),
            status: status_from_name(&row.get::<_, String>(1)?)?,
            ordinal: row.get::<_, i64>(2)?.try_into().map_err(|_| invalid())?,
            content,
            direction: row.get(4)?,
            selected_variant_id: row.get::<_, Option<String>>(5)?.map(id).transpose()?,
            assets,
            revision: rev(row.get(6)?)?,
            created_at: TimestampMillis::new(row.get(7)?),
            updated_at: TimestampMillis::new(row.get(8)?),
        })
    })? {
        let scene = row?;
        let mut variant_stmt = connection.prepare(
            "SELECT id,ordinal,content_json,direction,revision,created_at,updated_at FROM scene_variants WHERE character_id=?1 AND scene_id=?2 ORDER BY ordinal,id",
        )?;
        for variant in variant_stmt.query_map(params![character_id.to_string(), scene.id.to_string()], |variant| {
            Ok(SceneVariant {
                id: id(variant.get(0)?)?,
                scene_id: scene.id,
                ordinal: variant.get::<_, i64>(1)?.try_into().map_err(|_| invalid())?,
                content: decode(variant.get::<_, String>(2)?, DOCUMENT_VERSION)?,
                direction: variant.get(3)?,
                revision: rev(variant.get(4)?)?,
                created_at: TimestampMillis::new(variant.get(5)?),
                updated_at: TimestampMillis::new(variant.get(6)?),
            })
        })? {
            variants.push(variant?);
        }
        scenes.push(scene);
    }
    let mut starters = Vec::new();
    let mut starter_stmt = connection.prepare(
        "SELECT id,name,ordinal,scene_id,prompt_id,lorebooks_json,revision,created_at,updated_at FROM conversation_starters WHERE character_id=?1 ORDER BY ordinal,id",
    )?;
    for row in starter_stmt.query_map([character_id.to_string()], |row| {
        let starter_id: ConversationStarterId = id(row.get(0)?)?;
        let mut messages = Vec::new();
        let mut message_stmt = connection.prepare(
            "SELECT id,role,content FROM starter_messages WHERE character_id=?1 AND starter_id=?2 ORDER BY ordinal,id",
        )?;
        for message in message_stmt.query_map(params![character_id.to_string(), starter_id.to_string()], |message| {
            Ok(StarterMessage {
                id: id(message.get(0)?)?,
                role: role_from_name(&message.get::<_, String>(1)?)?,
                content: message.get(2)?,
            })
        })? {
            messages.push(message?);
        }
        Ok(ConversationStarter {
            id: starter_id,
            character_id,
            name: row.get(1)?,
            ordinal: row.get::<_, i64>(2)?.try_into().map_err(|_| invalid())?,
            messages,
            scene_id: row.get::<_, Option<String>>(3)?.map(id).transpose()?,
            prompt_id: row.get::<_, Option<String>>(4)?.map(id).transpose()?,
            lorebooks: decode(row.get::<_, String>(5)?, LOREBOOK_VERSION)?,
            revision: rev(row.get(6)?)?,
            created_at: TimestampMillis::new(row.get(7)?),
            updated_at: TimestampMillis::new(row.get(8)?),
        })
    })? {
        starters.push(row?);
    }
    let details = lettuce_characters::CharacterDetails {
        character,
        scenes,
        variants,
        starters,
    };
    let scene_ids: BTreeSet<_> = details.scenes.iter().map(|scene| scene.id).collect();
    let mut variant_scene_ids =
        connection.prepare("SELECT scene_id FROM scene_variants WHERE character_id=?1")?;
    for row in variant_scene_ids.query_map([character_id.to_string()], |row| id(row.get(0)?))? {
        if !scene_ids.contains(&row?) {
            return Err(invalid());
        }
    }
    let mut scene_asset_scene_ids =
        connection.prepare("SELECT scene_id FROM scene_assets WHERE character_id=?1")?;
    for row in scene_asset_scene_ids.query_map([character_id.to_string()], |row| id(row.get(0)?))? {
        if !scene_ids.contains(&row?) {
            return Err(invalid());
        }
    }
    let starter_ids: BTreeSet<_> = details.starters.iter().map(|starter| starter.id).collect();
    let mut message_starter_ids =
        connection.prepare("SELECT starter_id FROM starter_messages WHERE character_id=?1")?;
    for row in message_starter_ids.query_map([character_id.to_string()], |row| id(row.get(0)?))? {
        if !starter_ids.contains(&row?) {
            return Err(invalid());
        }
    }
    for asset_id in collect_asset_ids(&details) {
        let kind = connection
            .query_row(
                "SELECT blob_kind FROM media_assets WHERE id=?1",
                [asset_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(invalid)?;
        if kind != "image" {
            return Err(invalid());
        }
    }
    CreateCharacterPlan {
        character: details.character.clone(),
        scenes: details.scenes.clone(),
        variants: details.variants.clone(),
        starters: details.starters.clone(),
    }
    .validate()
    .map_err(|_| invalid())?;
    Ok(Some(details))
}

fn load_character(connection: &Connection, id: CharacterId) -> Result<Character, RepositoryError> {
    load_details(connection, id)
        .map_err(db_error)?
        .map(|details| details.character)
        .ok_or(RepositoryError::NotFound)
}

fn ensure_root(
    tx: &Transaction<'_>,
    id: CharacterId,
    expected: Revision,
    allow_archived: bool,
) -> Result<lettuce_characters::CharacterDetails, RepositoryError> {
    let current = load_details(tx, id)
        .map_err(db_error)?
        .ok_or(RepositoryError::NotFound)?;
    if !allow_archived && current.character.status == LifecycleStatus::Archived {
        return Err(RepositoryError::Archived);
    }
    if current.character.revision != expected {
        return Err(RepositoryError::StaleRevision {
            expected,
            actual: current.character.revision,
        });
    }
    Ok(current)
}

fn bump_root(
    tx: &Transaction<'_>,
    id: CharacterId,
    expected: Revision,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    let next = next_revision(expected)?;
    let changed = tx
        .execute(
            "UPDATE characters SET revision=?2,updated_at=?3 WHERE id=?1 AND revision=?4",
            params![
                id.to_string(),
                sql_u64(next.get())?,
                now.get(),
                sql_u64(expected.get())?
            ],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(RepositoryError::StaleRevision {
            expected,
            actual: expected,
        });
    }
    Ok(())
}

pub(crate) fn character_asset_ids(
    details: &lettuce_characters::CharacterDetails,
) -> BTreeSet<AssetId> {
    collect_asset_ids(details)
}

fn collect_asset_ids(details: &lettuce_characters::CharacterDetails) -> BTreeSet<AssetId> {
    let mut ids: BTreeSet<_> = details
        .character
        .media
        .links
        .iter()
        .map(|link| link.asset_id)
        .collect();
    ids.extend(details.character.presentation.referenced_asset_ids());
    for scene in &details.scenes {
        ids.extend(scene.assets.iter().map(|link| link.asset_id));
    }
    ids
}

fn validate_scene_graph(
    details: &lettuce_characters::CharacterDetails,
    scene: &Scene,
    variants: &[SceneVariant],
) -> Result<(), RepositoryError> {
    if scene.owner != SceneOwner::Character(details.character.id) {
        return Err(RepositoryError::Invalid(
            lettuce_characters::ValidationError::InvalidReference {
                field: "scene.owner",
            },
        ));
    }
    scene
        .validate_selected_variant(variants)
        .map_err(RepositoryError::Invalid)
}

fn validate_widget_legacy_tokens(node: &WidgetNode) -> bool {
    match node {
        WidgetNode::Image {
            source: WidgetImageSource::UnresolvedLegacy { .. },
            ..
        } => true,
        WidgetNode::Box { children, .. } => children.iter().any(validate_widget_legacy_tokens),
        _ => false,
    }
}

fn duplicate_external_references(
    details: &lettuce_characters::CharacterDetails,
) -> RetainedExternalReferences {
    let mut retained = RetainedExternalReferences {
        asset_ids: collect_asset_ids(details).into_iter().collect(),
        ..RetainedExternalReferences::default()
    };

    let mut prompts = BTreeSet::new();
    for prompt in [
        details.character.defaults.direct_prompt_id,
        details.character.defaults.group_roleplay_prompt_id,
    ]
    .into_iter()
    .flatten()
    {
        prompts.insert(prompt);
    }
    let mut lorebooks = BTreeSet::new();
    for starter in &details.starters {
        if let Some(prompt) = starter.prompt_id {
            prompts.insert(prompt);
        }
        if let Selection::Explicit(ids) = &starter.lorebooks {
            lorebooks.extend(ids.iter().copied());
        }
    }
    retained.prompt_document_ids = prompts.into_iter().collect();
    retained.lorebook_ids = lorebooks.into_iter().collect();
    if let Some(model_profile_id) = details.character.defaults.model_profile_id {
        retained.model_profile_ids.push(model_profile_id);
    }
    if let Some(voice) = &details.character.defaults.voice {
        match voice {
            lettuce_characters::VoicePreference::VoiceProfile(id) => {
                retained.voice_profile_ids.push(*id);
            }
            lettuce_characters::VoicePreference::Provider { provider_id, .. } => {
                retained.audio_provider_ids.push(*provider_id)
            }
            lettuce_characters::VoicePreference::UnresolvedLegacy(_) => {
                retained
                    .unresolved_legacy_references
                    .push(UnresolvedLegacyReference::VoiceLocator);
            }
        }
    }
    if let Some(recommendation) = &details.character.image_recommendation {
        if let Some(id) = recommendation.artifact_id {
            retained.model_artifact_ids.push(id);
        } else if recommendation.unresolved_legacy_name.is_some() {
            retained
                .unresolved_legacy_references
                .push(UnresolvedLegacyReference::ImageRecommendation);
        }
    }
    if details
        .character
        .presentation
        .chat_appearance
        .chat_widget_slots
        .left
        .iter()
        .chain(
            details
                .character
                .presentation
                .chat_appearance
                .chat_widget_slots
                .right
                .iter(),
        )
        .any(validate_widget_legacy_tokens)
    {
        retained
            .unresolved_legacy_references
            .push(UnresolvedLegacyReference::WidgetImageToken);
    }
    retained
}

fn validate_plan_assets(
    connection: &Connection,
    plan: &CreateCharacterPlan,
) -> Result<(), RepositoryError> {
    let details = lettuce_characters::CharacterDetails {
        character: plan.character.clone(),
        scenes: plan.scenes.clone(),
        variants: plan.variants.clone(),
        starters: plan.starters.clone(),
    };
    image_assets(connection, collect_asset_ids(&details))
}

fn provider_voice_columns(
    defaults: &lettuce_characters::CharacterDefaults,
) -> (Option<String>, Option<String>) {
    match &defaults.voice {
        Some(lettuce_characters::VoicePreference::Provider {
            provider_id,
            voice_id,
            ..
        }) => (Some(provider_id.to_string()), Some(voice_id.clone())),
        _ => (None, None),
    }
}

fn insert_character(tx: &Transaction<'_>, character: &Character) -> Result<(), RepositoryError> {
    let profile = encode(&character.profile, PROFILE_VERSION)?;
    let provenance = encode(&character.provenance, PROVENANCE_VERSION)?;
    let defaults = encode(&character.defaults, DEFAULTS_VERSION)?;
    let presentation = encode(&character.presentation, PRESENTATION_VERSION)?;
    let recommendation = character
        .image_recommendation
        .as_ref()
        .map(|value| encode(&Some(value), RECOMMENDATION_VERSION))
        .transpose()?;
    let (voice_profile_id, voice_legacy_locator) = match &character.defaults.voice {
        Some(lettuce_characters::VoicePreference::VoiceProfile(id)) => (Some(id.to_string()), None),
        Some(lettuce_characters::VoicePreference::Provider { .. }) => (None, None),
        Some(lettuce_characters::VoicePreference::UnresolvedLegacy(locator)) => {
            (None, Some(locator.locator.clone()))
        }
        None => (None, None),
    };
    let (voice_provider, voice_id) = provider_voice_columns(&character.defaults);
    tx.execute(
        "INSERT INTO characters (id,status,name,nickname,normalized_name,normalized_nickname,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,model_profile_id,default_scene_id,default_starter_id,direct_prompt_id,group_conversation_prompt_id,group_roleplay_prompt_id,voice_profile_id,voice_legacy_locator,voice_autoplay,presentation_json,image_recommendation_json,revision,created_at,updated_at,voice_audio_provider_id,voice_provider_voice_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)",
        params![
            character.id.to_string(), status_name(character.status), character.profile.name,
            character.profile.nickname, canonical_name(&character.profile.name),
            character.profile.nickname.as_deref().map(canonical_name), profile, provenance, defaults,
            interaction_name(character.defaults.interaction_mode), memory_name(character.defaults.interaction_mode.memory_policy(character.defaults.memory_policy)),
            id_text(character.defaults.model_profile_id), id_text(character.defaults.default_scene_id),
            id_text(character.defaults.default_starter_id), id_text(character.defaults.direct_prompt_id),
            None::<String>, id_text(character.defaults.group_roleplay_prompt_id),
            voice_profile_id, voice_legacy_locator, character.defaults.voice_autoplay,
            presentation, recommendation, sql_u64(character.revision.get())?, character.created_at.get(), character.updated_at.get(), voice_provider, voice_id
        ],
    ).map_err(db_error)?;
    Ok(())
}

fn update_character_root(
    tx: &Transaction<'_>,
    character: &Character,
    synced: bool,
) -> Result<(), RepositoryError> {
    let profile = encode(&character.profile, PROFILE_VERSION)?;
    let provenance = encode(&character.provenance, PROVENANCE_VERSION)?;
    let defaults = encode(&character.defaults, DEFAULTS_VERSION)?;
    let presentation = encode(&character.presentation, PRESENTATION_VERSION)?;
    let recommendation = character
        .image_recommendation
        .as_ref()
        .map(|value| encode(&Some(value), RECOMMENDATION_VERSION))
        .transpose()?;
    let (voice_profile_id, voice_legacy_locator) = match &character.defaults.voice {
        Some(lettuce_characters::VoicePreference::VoiceProfile(id)) => (Some(id.to_string()), None),
        Some(lettuce_characters::VoicePreference::Provider { .. }) => (None, None),
        Some(lettuce_characters::VoicePreference::UnresolvedLegacy(locator)) => {
            (None, Some(locator.locator.clone()))
        }
        None => (None, None),
    };
    let (voice_provider, voice_id) = provider_voice_columns(&character.defaults);
    tx.execute(
        "UPDATE characters SET status=?2,name=?3,nickname=?4,normalized_name=?5,normalized_nickname=?6,profile_json=?7,provenance_json=?8,defaults_json=?9,interaction_mode=?10,memory_policy=?11,model_profile_id=?12,default_scene_id=?13,default_starter_id=?14,direct_prompt_id=?15,group_conversation_prompt_id=?16,group_roleplay_prompt_id=?17,voice_profile_id=?18,voice_legacy_locator=?19,voice_autoplay=?20,presentation_json=?21,image_recommendation_json=?22,revision=?23,created_at=?24,updated_at=?25,voice_audio_provider_id=?26,voice_provider_voice_id=?27 WHERE id=?1",
        params![
            character.id.to_string(), status_name(character.status), character.profile.name,
            character.profile.nickname, canonical_name(&character.profile.name),
            character.profile.nickname.as_deref().map(canonical_name), profile, provenance, defaults,
            interaction_name(character.defaults.interaction_mode), memory_name(character.defaults.interaction_mode.memory_policy(character.defaults.memory_policy)),
            id_text(character.defaults.model_profile_id), id_text(character.defaults.default_scene_id),
            id_text(character.defaults.default_starter_id), id_text(character.defaults.direct_prompt_id),
            None::<String>, id_text(character.defaults.group_roleplay_prompt_id),
            voice_profile_id, voice_legacy_locator, character.defaults.voice_autoplay,
            presentation, recommendation, sql_u64(character.revision.get())?, character.created_at.get(), character.updated_at.get(), voice_provider, voice_id
        ],
    ).map_err(db_error)?;
    follow_authored_soul_facts(
        tx,
        character.id,
        &character.defaults,
        synced,
        character.updated_at,
    )
}

fn replace_character_media(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    media: &CharacterMedia,
) -> Result<(), RepositoryError> {
    let links = media
        .links
        .iter()
        .map(|link| {
            (
                link.asset_id.to_string(),
                media_slot_name(link.slot),
                link.ordinal,
            )
        })
        .collect::<Vec<_>>();
    super::replace_media_links(
        tx,
        &character_id.to_string(),
        &links,
        ("character_media", "character_id", false),
        db_error,
    )
}

fn insert_character_presentation_refs(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    presentation: &CharacterPresentationV1,
) -> Result<(), RepositoryError> {
    let ids = serde_json::to_string(
        &presentation
            .referenced_asset_ids()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
    )
    .map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })?;
    tx.execute("DELETE FROM character_presentation_asset_refs WHERE character_id=?1 AND asset_id NOT IN (SELECT value FROM json_each(?2))", params![character_id.to_string(), ids]).map_err(db_error)?;
    for asset_id in presentation.referenced_asset_ids() {
        tx.execute(
            "INSERT OR IGNORE INTO character_presentation_asset_refs(character_id,asset_id) VALUES (?1,?2)",
            params![character_id.to_string(), asset_id.to_string()],
        )
        .map_err(db_error)?;
    }
    Ok(())
}

fn insert_scene(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    scene: &Scene,
) -> Result<(), RepositoryError> {
    tx.execute(
        "INSERT INTO scenes (character_id,id,status,ordinal,content_json,direction,selected_variant_id,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(character_id,id) DO UPDATE SET status=excluded.status,ordinal=excluded.ordinal,content_json=excluded.content_json,direction=excluded.direction,selected_variant_id=excluded.selected_variant_id,revision=excluded.revision,created_at=excluded.created_at,updated_at=excluded.updated_at WHERE (status,ordinal,content_json,direction,selected_variant_id,revision,created_at,updated_at) IS NOT (excluded.status,excluded.ordinal,excluded.content_json,excluded.direction,excluded.selected_variant_id,excluded.revision,excluded.created_at,excluded.updated_at)",
        params![character_id.to_string(), scene.id.to_string(), status_name(scene.status), scene.ordinal,
            encode(&scene.content, DOCUMENT_VERSION)?, scene.direction, id_text(scene.selected_variant_id), sql_u64(scene.revision.get())?, scene.created_at.get(), scene.updated_at.get()],
    ).map_err(db_error)?;
    insert_scene_assets(tx, character_id, scene.id, &scene.assets)
}

fn insert_scene_assets(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    scene_id: SceneId,
    assets: &[SceneAssetLink],
) -> Result<(), RepositoryError> {
    let owner = character_id.to_string();
    let scene = scene_id.to_string();
    for asset in assets {
        tx.execute("INSERT INTO scene_assets(character_id,scene_id,id,asset_id,slot,ordinal) SELECT ?1,?2,?3,?4,?5,?6 WHERE NOT EXISTS (SELECT 1 FROM scene_assets WHERE character_id=?1 AND (scene_id,id,asset_id,slot,ordinal)=(?2,?3,?4,?5,?6))", params![owner, scene, asset.id.to_string(), asset.asset_id.to_string(), scene_slot_name(asset.slot), asset.ordinal]).map_err(db_error)?;
    }
    Ok(())
}

fn insert_variant(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    variant: &SceneVariant,
) -> Result<(), RepositoryError> {
    tx.execute(
        "INSERT INTO scene_variants (character_id,id,scene_id,ordinal,content_json,direction,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![character_id.to_string(), variant.id.to_string(), variant.scene_id.to_string(), variant.ordinal,
            encode(&variant.content, DOCUMENT_VERSION)?, variant.direction, sql_u64(variant.revision.get())?, variant.created_at.get(), variant.updated_at.get()],
    ).map_err(db_error)?;
    Ok(())
}

fn insert_starter(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    starter: &ConversationStarter,
) -> Result<(), RepositoryError> {
    tx.execute(
        "INSERT INTO conversation_starters (character_id,id,name,ordinal,scene_id,prompt_id,lorebooks_json,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![character_id.to_string(), starter.id.to_string(), starter.name, starter.ordinal, id_text(starter.scene_id), id_text(starter.prompt_id), encode(&starter.lorebooks, LOREBOOK_VERSION)?, sql_u64(starter.revision.get())?, starter.created_at.get(), starter.updated_at.get()],
    ).map_err(db_error)?;
    for (ordinal, message) in starter.messages.iter().enumerate() {
        tx.execute(
            "INSERT INTO starter_messages (character_id,starter_id,id,role,content,ordinal) VALUES (?1,?2,?3,?4,?5,?6)",
            params![character_id.to_string(), starter.id.to_string(), message.id.to_string(), role_name(message.role), message.content, i64::try_from(ordinal).map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?],
        ).map_err(db_error)?;
    }
    Ok(())
}

pub(crate) fn insert_character_plan(
    tx: &Transaction<'_>,
    plan: &CreateCharacterPlan,
) -> Result<lettuce_characters::CharacterDetails, RepositoryError> {
    plan.validate()?;
    validate_plan_assets(tx, plan)?;
    if character_row(tx, plan.character.id)
        .map_err(db_error)?
        .is_some()
    {
        return Err(RepositoryError::AlreadyExists);
    }
    insert_character(tx, &plan.character)?;
    validate_authored_soul(&plan.character.defaults, plan.character.created_at)?;
    replace_character_media(tx, plan.character.id, &plan.character.media)?;
    insert_character_presentation_refs(tx, plan.character.id, &plan.character.presentation)?;
    for scene in &plan.scenes {
        insert_scene(tx, plan.character.id, scene)?;
    }
    for variant in &plan.variants {
        insert_variant(tx, plan.character.id, variant)?;
    }
    for starter in &plan.starters {
        insert_starter(tx, plan.character.id, starter)?;
    }
    load_details(tx, plan.character.id)
        .map_err(db_error)?
        .ok_or_else(|| RepositoryError::Storage {
            reason: "insert character plan: a required value is missing".to_owned(),
        })
}

/// Writes a synced character aggregate exactly, in place: the root row is
/// updated (never deleted, its dependents cascade) and scenes, variants,
/// starters, media links and presentation references are replaced. A new
/// companion character gets its initial Soul like `insert_character_plan`.
/// A default model deleted on this device is cleared instead of blocking the
/// origin's later changes; the next state scan journals the cleared default.
/// Missing media assets report `NotFound` (the media phase delivers them).
pub(crate) fn sync_replace_character(
    tx: &Transaction<'_>,
    details: &lettuce_characters::CharacterDetails,
) -> Result<(), RepositoryError> {
    details.validate()?;
    for asset_id in collect_asset_ids(details) {
        let present: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id=?1)",
                [asset_id.to_string()],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !present {
            return Err(RepositoryError::NotFound);
        }
    }
    let mut details = details.clone();
    if let Some(model_id) = details.character.defaults.model_profile_id {
        let present: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM model_profiles WHERE id=?1)",
                [model_id.to_string()],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !present {
            if crate::sync::sync_adapter::entity_deferred(
                tx,
                "model_profile",
                &model_id.to_string(),
            )
            .map_err(db_error)?
            {
                return Err(RepositoryError::NotFound);
            }
            details.character.defaults.model_profile_id = None;
        }
    }
    if let Some(lettuce_characters::VoicePreference::Provider { provider_id, .. }) =
        &details.character.defaults.voice
    {
        let present: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM audio_providers WHERE id=?1)",
                [provider_id.to_string()],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if !present {
            if crate::sync::sync_adapter::entity_deferred(
                tx,
                "audio_provider",
                &provider_id.to_string(),
            )
            .map_err(db_error)?
            {
                return Err(RepositoryError::NotFound);
            }
            details.character.defaults.voice = None;
        }
    }
    replace_character_graph(tx, &details, true)
}

fn replace_character_graph(
    tx: &Transaction<'_>,
    details: &lettuce_characters::CharacterDetails,
    synced: bool,
) -> Result<(), RepositoryError> {
    let plan = CreateCharacterPlan {
        character: details.character.clone(),
        scenes: details.scenes.clone(),
        variants: details.variants.clone(),
        starters: details.starters.clone(),
    };
    let id = details.character.id;
    if character_row(tx, id).map_err(db_error)?.is_none() {
        insert_character_plan(tx, &plan)?;
        return Ok(());
    }
    validate_plan_assets(tx, &plan)?;
    let current = load_details(tx, id)
        .map_err(db_error)?
        .ok_or(RepositoryError::NotFound)?;
    for table in [
        "starter_messages",
        "conversation_starters",
        "scene_variants",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE character_id=?1"),
            [id.to_string()],
        )
        .map_err(db_error)?;
    }
    let assets = details
        .scenes
        .iter()
        .flat_map(|scene| {
            scene.assets.iter().map(move |link| {
                (
                    link.id.to_string(),
                    scene.id.to_string(),
                    link.asset_id.to_string(),
                    scene_slot_name(link.slot),
                    link.ordinal,
                )
            })
        })
        .collect::<Vec<_>>();
    let assets = serde_json::to_string(&assets).map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })?;
    tx.execute("DELETE FROM scene_assets WHERE character_id=?1 AND NOT EXISTS (SELECT 1 FROM json_each(?2) WHERE (scene_assets.id,scene_assets.scene_id,scene_assets.asset_id,scene_assets.slot,scene_assets.ordinal) = (json_extract(value,'$[0]'),json_extract(value,'$[1]'),json_extract(value,'$[2]'),json_extract(value,'$[3]'),json_extract(value,'$[4]')))", params![id.to_string(), assets]).map_err(db_error)?;
    let scene_ids = serde_json::to_string(
        &details
            .scenes
            .iter()
            .map(|scene| scene.id.to_string())
            .collect::<Vec<_>>(),
    )
    .map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })?;
    tx.execute(
        "DELETE FROM scenes WHERE character_id=?1 AND id NOT IN (SELECT value FROM json_each(?2))",
        params![id.to_string(), scene_ids],
    )
    .map_err(db_error)?;
    let offset = current
        .scenes
        .iter()
        .map(|scene| i64::from(scene.ordinal))
        .chain(details.scenes.iter().map(|scene| i64::from(scene.ordinal)))
        .max()
        .unwrap_or(0)
        + 1;
    for (index, old) in current.scenes.iter().enumerate() {
        if details
            .scenes
            .iter()
            .any(|scene| scene.id == old.id && scene.ordinal != old.ordinal)
        {
            tx.execute(
                "UPDATE scenes SET ordinal=?3 WHERE character_id=?1 AND id=?2",
                params![
                    id.to_string(),
                    old.id.to_string(),
                    offset
                        + i64::try_from(index).map_err(|error| RepositoryError::Storage {
                            reason: error.to_string(),
                        })?
                ],
            )
            .map_err(db_error)?;
        }
    }
    update_character_root(tx, &details.character, synced)?;
    replace_character_media(tx, id, &details.character.media)?;
    insert_character_presentation_refs(tx, id, &details.character.presentation)?;
    for scene in &details.scenes {
        insert_scene(tx, id, scene)?;
    }
    for variant in &details.variants {
        insert_variant(tx, id, variant)?;
    }
    for starter in &details.starters {
        insert_starter(tx, id, starter)?;
    }
    Ok(())
}

pub(crate) fn sync_character_ids(connection: &Connection) -> Result<Vec<String>, RepositoryError> {
    connection
        .prepare("SELECT id FROM characters ORDER BY id")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect()
        })
        .map_err(db_error)
}

pub(crate) fn load_character_details(
    connection: &Connection,
    id: CharacterId,
) -> Result<Option<lettuce_characters::CharacterDetails>, RepositoryError> {
    load_details(connection, id).map_err(db_error)
}

/// Replaces the profile and scenes; a removed scene is cleared from the
/// character's default and from every starter that used it.
pub(crate) fn replace_character_profile_scenes(
    tx: &Transaction<'_>,
    expected_revision: Revision,
    plan: &CreateCharacterPlan,
) -> Result<lettuce_characters::CharacterDetails, RepositoryError> {
    let current = ensure_root(tx, plan.character.id, expected_revision, false)?;
    let expected_character = Character {
        profile: plan.character.profile.clone(),
        revision: expected_revision
            .next()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?,
        updated_at: plan.character.updated_at,
        ..current.character.clone()
    };
    let retained_scene_ids: BTreeSet<_> = plan.scenes.iter().map(|scene| scene.id).collect();
    let removed = |id: Option<SceneId>| id.is_some_and(|id| !retained_scene_ids.contains(&id));
    let expected_variants: Vec<_> = current
        .variants
        .iter()
        .filter(|variant| retained_scene_ids.contains(&variant.scene_id))
        .cloned()
        .collect();
    if plan.character != expected_character
        || plan.variants != expected_variants
        || plan.starters != current.starters
    {
        return Err(RepositoryError::Invalid(
            lettuce_characters::ValidationError::Invariant {
                field: "character.profile_scene_plan",
            },
        ));
    }
    let mut plan = plan.clone();
    let clears_default = removed(plan.character.defaults.default_scene_id);
    if clears_default {
        plan.character.defaults.default_scene_id = None;
    }
    let mut unlinked_starters = Vec::new();
    for starter in &mut plan.starters {
        if removed(starter.scene_id) {
            starter.scene_id = None;
            starter.revision =
                starter
                    .revision
                    .next()
                    .map_err(|error| RepositoryError::Storage {
                        reason: error.to_string(),
                    })?;
            starter.updated_at = plan.character.updated_at;
            unlinked_starters.push(starter.clone());
        }
    }
    let plan = &plan;
    plan.validate()?;
    validate_plan_assets(tx, plan)?;
    if clears_default {
        tx.execute(
            "UPDATE characters SET defaults_json=?2,default_scene_id=NULL WHERE id=?1",
            params![
                plan.character.id.to_string(),
                encode(&plan.character.defaults, DEFAULTS_VERSION)?,
            ],
        )
        .map_err(db_error)?;
    }
    for starter in &unlinked_starters {
        tx.execute(
            "UPDATE conversation_starters SET scene_id=NULL,revision=?3,updated_at=?4 WHERE character_id=?1 AND id=?2",
            params![
                plan.character.id.to_string(),
                starter.id.to_string(),
                sql_u64(starter.revision.get())?,
                starter.updated_at.get(),
            ],
        )
        .map_err(db_error)?;
    }
    let current_by_id: HashMap<_, _> = current
        .scenes
        .iter()
        .map(|scene| (scene.id, scene))
        .collect();
    let profile = encode(&plan.character.profile, PROFILE_VERSION)?;
    tx.execute(
        "UPDATE characters SET name=?2,nickname=?3,normalized_name=?4,normalized_nickname=?5,profile_json=?6 WHERE id=?1",
        params![
            plan.character.id.to_string(),
            plan.character.profile.name,
            plan.character.profile.nickname,
            canonical_name(&plan.character.profile.name),
            plan.character.profile.nickname.as_deref().map(canonical_name),
            profile,
        ],
    )
    .map_err(db_error)?;
    for scene in &current.scenes {
        if !retained_scene_ids.contains(&scene.id) {
            tx.execute(
                "DELETE FROM scenes WHERE character_id=?1 AND id=?2",
                params![plan.character.id.to_string(), scene.id.to_string()],
            )
            .map_err(db_error)?;
        }
    }
    tx.execute(
        "UPDATE scenes SET ordinal=ordinal+1000000 WHERE character_id=?1",
        [plan.character.id.to_string()],
    )
    .map_err(db_error)?;
    for scene in &plan.scenes {
        if current_by_id.contains_key(&scene.id) {
            tx.execute(
                "UPDATE scenes SET status=?3,ordinal=?4,content_json=?5,direction=?6,selected_variant_id=?7,revision=?8,created_at=?9,updated_at=?10 WHERE character_id=?1 AND id=?2",
                params![
                    plan.character.id.to_string(),
                    scene.id.to_string(),
                    status_name(scene.status),
                    scene.ordinal,
                    encode(&scene.content, DOCUMENT_VERSION)?,
                    scene.direction,
                    id_text(scene.selected_variant_id),
                    sql_u64(scene.revision.get())?,
                    scene.created_at.get(),
                    scene.updated_at.get(),
                ],
            )
            .map_err(db_error)?;
        } else {
            insert_scene(tx, plan.character.id, scene)?;
        }
    }
    bump_root(
        tx,
        plan.character.id,
        expected_revision,
        plan.character.updated_at,
    )?;
    load_details(tx, plan.character.id)
        .map_err(db_error)?
        .ok_or_else(|| RepositoryError::Storage {
            reason: "replace character profile scenes: a required value is missing".to_owned(),
        })
}

impl CharacterRepository for Database {
    fn create(
        &self,
        plan: CreateCharacterPlan,
    ) -> Result<lettuce_characters::CharacterDetails, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = insert_character_plan(&tx, &plan)?;
        tx.commit().map_err(db_error)?;
        Ok(details)
    }

    fn get(
        &self,
        id: CharacterId,
    ) -> Result<Option<lettuce_characters::CharacterDetails>, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_error)?;
        let details = load_details(&tx, id).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(details)
    }

    fn search(
        &self,
        request: CharacterSearch,
        page: PageRequest,
    ) -> Result<Page<Character>, RepositoryError> {
        use lettuce_characters::LibrarySort;

        let query = canonical_name(request.text.trim());
        let scope_text = if request.search_description {
            format!("\0{query}")
        } else {
            query.clone()
        };
        let cursor = cursor_decode(
            page.cursor.as_deref(),
            (
                request.sort,
                scope_text.clone(),
                request.search_nickname,
                request.include_archived,
                "character",
            ),
        )?;
        let limit = usize::from(page.limit.get()).max(1);
        let pattern = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let (column, comparison, direction) = match request.sort {
            LibrarySort::CreatedAsc => ("created_at", ">", "ASC"),
            LibrarySort::UpdatedDesc => ("updated_at", "<", "DESC"),
            LibrarySort::Name => ("normalized_name", ">", "ASC"),
        };
        let sql = format!(
            "SELECT id FROM characters WHERE (?1 OR status='active') AND (normalized_name LIKE ?2 ESCAPE '\\' OR (?6 AND normalized_nickname LIKE ?2 ESCAPE '\\') OR (?7 AND character_search_description(profile_json) LIKE ?2 ESCAPE '\\')) AND (?3 IS NULL OR {column} {comparison} ?3 OR ({column} = ?3 AND id > ?4)) ORDER BY {column} {direction},id ASC LIMIT ?5"
        );
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        connection
            .create_scalar_function(
                "character_search_description",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                    | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                |context| {
                    let profile: CharacterProfile =
                        decode(context.get::<String>(0)?, PROFILE_VERSION)?;
                    Ok(canonical_name(&format!(
                        "{} {}",
                        profile.description.unwrap_or_default(),
                        profile.definition.unwrap_or_default()
                    )))
                },
            )
            .map_err(db_error)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_error)?;
        let mut statement = tx.prepare(&sql).map_err(db_error)?;
        let ids = statement
            .query_map(
                params![
                    request.include_archived,
                    pattern,
                    cursor.as_ref().map(|value| &value.0),
                    cursor.as_ref().map(|value| &value.1),
                    i64::try_from(limit + 1).unwrap_or(i64::MAX),
                    request.search_nickname,
                    request.search_description
                ],
                |row| parse_id(row.get(0)?),
            )
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<CharacterId>>>()
            .map_err(db_error)?;
        drop(statement);
        let has_more = ids.len() > limit;
        let mut items = Vec::with_capacity(limit.min(ids.len()));
        for id in ids.into_iter().take(limit) {
            items.push(load_character(&tx, id)?);
        }
        let next_cursor = if has_more {
            items
                .last()
                .map(|item| {
                    cursor_encode(
                        match request.sort {
                            LibrarySort::CreatedAsc => serde_json::json!(item.created_at.get()),
                            LibrarySort::UpdatedDesc => serde_json::json!(item.updated_at.get()),
                            LibrarySort::Name => {
                                serde_json::json!(canonical_name(&item.profile.name))
                            }
                        },
                        item.id.to_string(),
                        (
                            request.sort,
                            scope_text.clone(),
                            request.search_nickname,
                            request.include_archived,
                            "character",
                        ),
                    )
                })
                .transpose()?
        } else {
            None
        };
        tx.commit().map_err(db_error)?;
        Ok(Page { items, next_cursor })
    }

    fn revise_profile(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        profile: CharacterProfile,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        validate(profile.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        tx.execute(
            "UPDATE characters SET name=?2,nickname=?3,normalized_name=?4,normalized_nickname=?5,profile_json=?6 WHERE id=?1",
            params![
                id.to_string(),
                profile.name,
                profile.nickname,
                canonical_name(&profile.name),
                profile.nickname.as_deref().map(canonical_name),
                encode(&profile, PROFILE_VERSION)?
            ],
        )
        .map_err(db_error)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn update_image_recommendation(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        recommendation: Option<ImageRecommendation>,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        if let Some(value) = &recommendation {
            validate(value.validate())?;
        }
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        let payload = recommendation
            .as_ref()
            .map(|value| encode(&Some(value), RECOMMENDATION_VERSION))
            .transpose()?;
        tx.execute(
            "UPDATE characters SET image_recommendation_json=?2 WHERE id=?1",
            params![id.to_string(), payload],
        )
        .map_err(db_error)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn revise_provenance(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        provenance: CharacterProvenance,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        validate(provenance.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        tx.execute(
            "UPDATE characters SET provenance_json=?2 WHERE id=?1",
            params![id.to_string(), encode(&provenance, PROVENANCE_VERSION)?],
        )
        .map_err(db_error)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn update_defaults(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        defaults: CharacterDefaults,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        validate(defaults.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        let details = load_details(&tx, id)
            .map_err(db_error)?
            .ok_or(RepositoryError::NotFound)?;
        if defaults
            .default_scene_id
            .is_some_and(|value| !details.scenes.iter().any(|scene| scene.id == value))
            || defaults
                .default_starter_id
                .is_some_and(|value| !details.starters.iter().any(|starter| starter.id == value))
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.defaults",
                },
            ));
        }
        let (voice_profile_id, voice_legacy_locator) = match &defaults.voice {
            Some(lettuce_characters::VoicePreference::VoiceProfile(value)) => {
                (Some(value.to_string()), None)
            }
            Some(lettuce_characters::VoicePreference::Provider { .. }) => (None, None),
            Some(lettuce_characters::VoicePreference::UnresolvedLegacy(value)) => {
                (None, Some(value.locator.clone()))
            }
            None => (None, None),
        };
        let (voice_provider, voice_id) = provider_voice_columns(&defaults);
        tx.execute("UPDATE characters SET defaults_json=?2,interaction_mode=?3,memory_policy=?4,model_profile_id=?5,default_scene_id=?6,default_starter_id=?7,direct_prompt_id=?8,group_conversation_prompt_id=?9,group_roleplay_prompt_id=?10,voice_profile_id=?11,voice_legacy_locator=?12,voice_autoplay=?13,voice_audio_provider_id=?14,voice_provider_voice_id=?15 WHERE id=?1", params![id.to_string(), encode(&defaults, DEFAULTS_VERSION)?, interaction_name(defaults.interaction_mode), memory_name(defaults.interaction_mode.memory_policy(defaults.memory_policy)), id_text(defaults.model_profile_id), id_text(defaults.default_scene_id), id_text(defaults.default_starter_id), id_text(defaults.direct_prompt_id), None::<String>, id_text(defaults.group_roleplay_prompt_id), voice_profile_id, voice_legacy_locator, defaults.voice_autoplay, voice_provider, voice_id]).map_err(db_error)?;
        follow_authored_soul_facts(&tx, id, &defaults, false, now)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn update_presentation(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        presentation: CharacterPresentationV1,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        validate(presentation.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        image_assets(&connection, presentation.referenced_asset_ids())?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        tx.execute(
            "DELETE FROM character_presentation_asset_refs WHERE character_id=?1",
            [id.to_string()],
        )
        .map_err(db_error)?;
        for asset_id in presentation.referenced_asset_ids() {
            tx.execute("INSERT INTO character_presentation_asset_refs(character_id,asset_id) VALUES (?1,?2)", params![id.to_string(), asset_id.to_string()]).map_err(db_error)?;
        }
        tx.execute(
            "UPDATE characters SET presentation_json=?2 WHERE id=?1",
            params![id.to_string(), encode(&presentation, PRESENTATION_VERSION)?],
        )
        .map_err(db_error)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn update_media(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        media: CharacterMedia,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        validate(media.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        image_assets(&connection, media.links.iter().map(|link| link.asset_id))?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        ensure_root(&tx, id, expected_revision, false)?;
        replace_character_media(&tx, id, &media)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn attach_media(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        link: CharacterMediaLink,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        image_assets(&connection, [link.asset_id])?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let current = ensure_root(&tx, id, expected_revision, false)?;
        if current
            .character
            .media
            .links
            .iter()
            .any(|existing| existing.asset_id == link.asset_id)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::Duplicate {
                    field: "character.media.asset_ids",
                },
            ));
        }
        let mut media = current.character.media;
        media.links.push(link.clone());
        validate(media.validate())?;
        tx.execute(
            "INSERT INTO character_media(character_id,asset_id,slot,ordinal) VALUES (?1,?2,?3,?4)",
            params![
                id.to_string(),
                link.asset_id.to_string(),
                media_slot_name(link.slot),
                link.ordinal
            ],
        )
        .map_err(db_error)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn detach_media(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        asset_id: AssetId,
        slot: CharacterMediaSlot,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let current = ensure_root(&tx, id, expected_revision, false)?;
        if !current
            .character
            .media
            .links
            .iter()
            .any(|link| link.asset_id == asset_id && link.slot == slot)
        {
            return Err(RepositoryError::NotFound);
        }
        let mut media = current.character.media;
        media
            .links
            .retain(|link| !(link.asset_id == asset_id && link.slot == slot));
        for (ordinal, link) in media
            .links
            .iter_mut()
            .filter(|link| link.slot == CharacterMediaSlot::DesignReference)
            .enumerate()
        {
            link.ordinal = ordinal as u32;
        }
        replace_character_media(&tx, id, &media)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn reorder_media(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        slot: CharacterMediaSlot,
        asset_id: AssetId,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let current = ensure_root(&tx, id, expected_revision, false)?;
        let mut media = current.character.media;
        let Some(index) = media
            .links
            .iter()
            .position(|link| link.asset_id == asset_id && link.slot == slot)
        else {
            return Err(RepositoryError::NotFound);
        };
        let indexes: Vec<_> = media
            .links
            .iter()
            .enumerate()
            .filter_map(|(index, link)| (link.slot == slot).then_some(index))
            .collect();
        if target_ordinal as usize >= indexes.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "character.media.ordinal",
                },
            ));
        }
        let value = media.links.remove(index);
        let insert_at = media
            .links
            .iter()
            .enumerate()
            .filter(|(_, link)| link.slot == slot)
            .nth(target_ordinal as usize)
            .map(|(index, _)| index)
            .unwrap_or(media.links.len());
        media.links.insert(insert_at, value);
        for (ordinal, link) in media
            .links
            .iter_mut()
            .filter(|link| link.slot == slot)
            .enumerate()
        {
            link.ordinal = ordinal as u32;
        }
        replace_character_media(&tx, id, &media)?;
        bump_root(&tx, id, expected_revision, now)?;
        let character = load_character(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok(character)
    }

    fn archive(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        self.set_status(id, expected_revision, LifecycleStatus::Archived, now)
    }
    fn restore(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        self.set_status(id, expected_revision, LifecycleStatus::Active, now)
    }
}

impl Database {
    fn set_status(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        status: LifecycleStatus,
        now: TimestampMillis,
    ) -> Result<Character, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = set_character_status_in(&tx, id, expected_revision, status, now)?;
        tx.commit().map_err(db_error)?;
        Ok(details.character)
    }
}

fn set_character_status_in(
    tx: &Transaction<'_>,
    id: CharacterId,
    expected_revision: Revision,
    status: LifecycleStatus,
    now: TimestampMillis,
) -> Result<CharacterDetails, RepositoryError> {
    ensure_root(tx, id, expected_revision, true)?;
    tx.execute(
        "UPDATE characters SET status=?2 WHERE id=?1",
        params![id.to_string(), status_name(status)],
    )
    .map_err(db_error)?;
    bump_root(tx, id, expected_revision, now)?;
    load_details(tx, id)
        .map_err(db_error)?
        .ok_or(RepositoryError::NotFound)
}

impl CharacterDependencyReader for Database {
    fn dependencies(&self, id: CharacterId) -> Result<DependencyReport, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_error)?;
        let details = load_details(&tx, id)
            .map_err(db_error)?
            .ok_or(RepositoryError::NotFound)?;
        let mut references = Vec::new();
        if let Some(scene_id) = details.character.defaults.default_scene_id {
            references.push(DependencyReference::CharacterDefaultScene { scene_id });
        }
        if let Some(starter_id) = details.character.defaults.default_starter_id {
            references.push(DependencyReference::CharacterDefaultStarter { starter_id });
        }
        for starter in &details.starters {
            if let Some(scene_id) = starter.scene_id {
                references.push(DependencyReference::StarterScene {
                    starter_id: starter.id,
                    scene_id,
                });
            }
        }
        let mut group_stmt = tx
            .prepare("SELECT group_id FROM group_members WHERE character_id=?1 ORDER BY group_id")
            .map_err(db_error)?;
        for row in group_stmt
            .query_map([id.to_string()], |row| {
                Ok(DependencyReference::CharacterInGroup {
                    group_id: row.get::<_, String>(0)?.parse().map_err(|_| invalid())?,
                })
            })
            .map_err(db_error)?
        {
            references.push(row.map_err(db_error)?);
        }
        drop(group_stmt);
        references.extend(
            collect_asset_ids(&details)
                .into_iter()
                .map(|asset_id| DependencyReference::Asset { asset_id }),
        );
        let mut prompts = BTreeSet::new();
        prompts.extend(
            [
                details.character.defaults.direct_prompt_id,
                details.character.defaults.group_roleplay_prompt_id,
            ]
            .into_iter()
            .flatten(),
        );
        prompts.extend(
            details
                .starters
                .iter()
                .filter_map(|starter| starter.prompt_id),
        );
        references.extend(
            prompts
                .into_iter()
                .map(|prompt_id| DependencyReference::Prompt { prompt_id }),
        );
        let mut lorebooks = BTreeSet::new();
        for starter in &details.starters {
            if let Selection::Explicit(ids) = &starter.lorebooks {
                lorebooks.extend(ids.iter().copied());
            }
        }
        references.extend(
            lorebooks
                .into_iter()
                .map(|lorebook_id| DependencyReference::Lorebook { lorebook_id }),
        );
        let report = DependencyReport { references };
        tx.commit().map_err(db_error)?;
        Ok(report)
    }
}

impl ProfileDuplicateRepository for Database {
    fn duplicate_character(
        &self,
        request: ProfileDuplicateRequest,
    ) -> Result<ProfileDuplicateResult, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let result = duplicate_character_in(&tx, request)?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }
}

fn duplicate_character_in(
    tx: &Transaction<'_>,
    request: ProfileDuplicateRequest,
) -> Result<ProfileDuplicateResult, RepositoryError> {
    request.validate()?;
    let source = load_details(tx, request.source_character_id)
        .map_err(db_error)?
        .ok_or(RepositoryError::NotFound)?;
    if load_details(tx, request.destination_character_id)
        .map_err(db_error)?
        .is_some()
    {
        return Err(RepositoryError::AlreadyExists);
    }

    let scene_remaps: Vec<_> = source
        .scenes
        .iter()
        .map(|scene| IdRemap {
            source: scene.id,
            destination: SceneId::new(),
        })
        .collect();
    let scene_ids: HashMap<_, _> = scene_remaps
        .iter()
        .map(|remap| (remap.source, remap.destination))
        .collect();
    let link_remaps: Vec<_> = source
        .scenes
        .iter()
        .flat_map(|scene| scene.assets.iter())
        .map(|link| IdRemap {
            source: link.id,
            destination: SceneAssetLinkId::new(),
        })
        .collect();
    let link_ids: HashMap<_, _> = link_remaps
        .iter()
        .map(|remap| (remap.source, remap.destination))
        .collect();
    let variant_remaps: Vec<_> = source
        .variants
        .iter()
        .map(|variant| IdRemap {
            source: variant.id,
            destination: SceneVariantId::new(),
        })
        .collect();
    let variant_ids: HashMap<_, _> = variant_remaps
        .iter()
        .map(|remap| (remap.source, remap.destination))
        .collect();
    let starter_remaps: Vec<_> = source
        .starters
        .iter()
        .map(|starter| IdRemap {
            source: starter.id,
            destination: ConversationStarterId::new(),
        })
        .collect();
    let starter_ids: HashMap<_, _> = starter_remaps
        .iter()
        .map(|remap| (remap.source, remap.destination))
        .collect();
    let message_remaps: Vec<_> = source
        .starters
        .iter()
        .flat_map(|starter| starter.messages.iter())
        .map(|message| IdRemap {
            source: message.id,
            destination: StarterMessageId::new(),
        })
        .collect();
    let message_ids: HashMap<_, _> = message_remaps
        .iter()
        .map(|remap| (remap.source, remap.destination))
        .collect();

    let mut character = source.character.clone();
    character.id = request.destination_character_id;
    character.status = LifecycleStatus::Active;
    character.revision = Revision::INITIAL;
    character.created_at = request.now;
    character.updated_at = request.now;
    if let Some(name) = &request.destination_name {
        character.profile.name = name.clone();
    }
    character.defaults.default_scene_id = character
        .defaults
        .default_scene_id
        .and_then(|id| scene_ids.get(&id).copied());
    character.defaults.default_starter_id = character
        .defaults
        .default_starter_id
        .and_then(|id| starter_ids.get(&id).copied());
    remap_presentation_character_id(
        &mut character.presentation,
        request.source_character_id,
        request.destination_character_id,
    );

    let scenes: Vec<_> = source
        .scenes
        .iter()
        .map(|scene| {
            let mut copy = scene.clone();
            copy.id = scene_ids[&scene.id];
            copy.owner = SceneOwner::Character(request.destination_character_id);
            copy.selected_variant_id = scene
                .selected_variant_id
                .and_then(|id| variant_ids.get(&id).copied());
            copy.content = remap_document(&scene.content, &link_ids);
            copy.assets = scene
                .assets
                .iter()
                .map(|link| {
                    let mut link = link.clone();
                    link.id = link_ids[&link.id];
                    link
                })
                .collect();
            copy.revision = Revision::INITIAL;
            copy.created_at = request.now;
            copy.updated_at = request.now;
            copy
        })
        .collect();
    let variants: Vec<_> = source
        .variants
        .iter()
        .map(|variant| {
            let mut copy = variant.clone();
            copy.id = variant_ids[&variant.id];
            copy.scene_id = scene_ids[&variant.scene_id];
            copy.content = remap_document(&variant.content, &link_ids);
            copy.revision = Revision::INITIAL;
            copy.created_at = request.now;
            copy.updated_at = request.now;
            copy
        })
        .collect();
    let starters: Vec<_> = source
        .starters
        .iter()
        .map(|starter| {
            let mut copy = starter.clone();
            copy.id = starter_ids[&starter.id];
            copy.character_id = request.destination_character_id;
            copy.scene_id = starter.scene_id.and_then(|id| scene_ids.get(&id).copied());
            copy.messages = starter
                .messages
                .iter()
                .map(|message| StarterMessage {
                    id: message_ids[&message.id],
                    ..message.clone()
                })
                .collect();
            copy.revision = Revision::INITIAL;
            copy.created_at = request.now;
            copy.updated_at = request.now;
            copy
        })
        .collect();
    let plan = CreateCharacterPlan {
        character,
        scenes,
        variants,
        starters,
    };
    plan.validate()?;
    validate_plan_assets(tx, &plan)?;
    insert_character(tx, &plan.character)?;
    validate_authored_soul(&plan.character.defaults, request.now)?;
    replace_character_media(tx, plan.character.id, &plan.character.media)?;
    insert_character_presentation_refs(tx, plan.character.id, &plan.character.presentation)?;
    for scene in &plan.scenes {
        insert_scene(tx, plan.character.id, scene)?;
    }
    for variant in &plan.variants {
        insert_variant(tx, plan.character.id, variant)?;
    }
    for starter in &plan.starters {
        insert_starter(tx, plan.character.id, starter)?;
    }
    let mut bindings = crate::lorebook::lorebook_adapter::read_bindings(
        tx,
        crate::lorebook::lorebook_adapter::OwnerKind::Character,
        &request.source_character_id.to_string(),
    )
    .map_err(|error| RepositoryError::Storage {
        reason: error.to_string(),
    })?;
    for binding in &mut bindings {
        binding.revision = Revision::INITIAL;
        binding.created_at = request.now;
        binding.updated_at = request.now;
    }
    crate::lorebook::lorebook_adapter::insert_bindings_in(
        tx,
        crate::lorebook::lorebook_adapter::OwnerKind::Character,
        &request.destination_character_id.to_string(),
        &bindings,
    )
    .map_err(db_error)?;
    let note_ids = tx
        .prepare("SELECT id FROM companion_scheduled_notes WHERE character_id=?1 ORDER BY id")
        .map_err(db_error)?
        .query_map([request.source_character_id.to_string()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(db_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_error)?;
    for id in note_ids {
        let mut note = crate::memory::scheduled_note_adapter::load_in(
            tx,
            id.parse().map_err(|error| RepositoryError::Storage {
                reason: format!("{error}"),
            })?,
        )
        .map_err(|error| RepositoryError::Storage {
            reason: error.to_string(),
        })?
        .ok_or_else(|| RepositoryError::Storage {
            reason: "duplicate character in: a required value is missing".to_owned(),
        })?;
        note.id = uuid::Uuid::new_v4();
        note.character_id = request.destination_character_id;
        note.created_at = request.now;
        note.updated_at = request.now;
        crate::memory::scheduled_note_adapter::insert_restored_note_in(tx, &note).map_err(
            |error| RepositoryError::Storage {
                reason: error.to_string(),
            },
        )?;
    }
    let mut retained = duplicate_external_references(&source);
    retained
        .lorebook_ids
        .extend(bindings.iter().map(|binding| binding.lorebook_id));
    retained.lorebook_ids.sort_unstable();
    retained.lorebook_ids.dedup();
    let result = ProfileDuplicateResult {
        character_id: request.destination_character_id,
        remapped_scene_ids: scene_remaps,
        remapped_variant_ids: variant_remaps,
        remapped_scene_asset_link_ids: link_remaps,
        remapped_starter_ids: starter_remaps,
        remapped_starter_message_ids: message_remaps,
        retained_external_references: retained,
    };
    result.validate_for(&request)?;
    Ok(result)
}

impl crate::ApiOperationTransaction<'_, '_> {
    pub fn set_library_character_media(
        &self,
        id: CharacterId,
        expected: Revision,
        slot: CharacterMediaSlot,
        ordinal: u32,
        asset: Option<AssetId>,
        now: TimestampMillis,
    ) -> Result<CharacterDetails, RepositoryError> {
        let current = ensure_root(self.transaction, id, expected, false)?;
        let mut media = current.character.media;
        let count = media.links.iter().filter(|link| link.slot == slot).count();
        if (slot != CharacterMediaSlot::DesignReference && ordinal != 0)
            || usize::try_from(ordinal).map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })? > count
            || (slot == CharacterMediaSlot::DesignReference
                && asset.is_none()
                && usize::try_from(ordinal).map_err(|error| RepositoryError::Storage {
                    reason: error.to_string(),
                })? == count)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue { field: "ordinal" },
            ));
        }
        media
            .links
            .retain(|link| !(link.slot == slot && link.ordinal == ordinal));
        match asset {
            Some(asset_id) => {
                image_assets(self.transaction, [asset_id])?;
                media.links.push(CharacterMediaLink {
                    asset_id,
                    slot,
                    ordinal,
                });
            }
            None => {
                for link in &mut media.links {
                    if link.slot == slot && link.ordinal > ordinal {
                        link.ordinal -= 1;
                    }
                }
            }
        }
        media
            .links
            .sort_by_key(|link| (media_slot_name(link.slot), link.ordinal));
        media.validate()?;
        replace_character_media(self.transaction, id, &media)?;
        bump_root(self.transaction, id, expected, now)?;
        load_details(self.transaction, id)
            .map_err(db_error)?
            .ok_or(RepositoryError::NotFound)
    }

    pub fn set_library_character_status(
        &self,
        id: CharacterId,
        expected_revision: Revision,
        status: LifecycleStatus,
        now: TimestampMillis,
    ) -> Result<CharacterDetails, RepositoryError> {
        set_character_status_in(self.transaction, id, expected_revision, status, now)
    }

    pub fn library_character(&self, id: CharacterId) -> Result<Character, RepositoryError> {
        load_character(self.transaction, id)
    }

    pub fn save_character(
        &self,
        mut plan: CreateCharacterPlan,
        expected_revision: Option<Revision>,
        now: TimestampMillis,
    ) -> Result<lettuce_characters::CharacterDetails, RepositoryError> {
        let current = expected_revision
            .map(|expected| ensure_root(self.transaction, plan.character.id, expected, false))
            .transpose()?;
        match &current {
            Some(before) => {
                plan.character.status = before.character.status;
                plan.character.created_at = before.character.created_at;
                plan.character.revision = next_revision(before.character.revision)?;
            }
            None => {
                plan.character.status = LifecycleStatus::Active;
                plan.character.created_at = now;
                plan.character.revision = Revision::INITIAL;
            }
        }
        plan.character.updated_at = now;
        for scene in &mut plan.scenes {
            if let Some(before) = current
                .as_ref()
                .and_then(|details| details.scenes.iter().find(|value| value.id == scene.id))
            {
                scene.status = before.status;
                scene.created_at = before.created_at;
                scene.updated_at = before.updated_at;
                scene.revision = before.revision;
                if scene != before {
                    scene.updated_at = now;
                    scene.revision = next_revision(before.revision)?;
                }
            } else {
                scene.created_at = now;
                scene.updated_at = now;
                scene.revision = Revision::INITIAL;
            }
        }
        for variant in &mut plan.variants {
            if let Some(before) = current
                .as_ref()
                .and_then(|details| details.variants.iter().find(|value| value.id == variant.id))
            {
                variant.created_at = before.created_at;
                variant.updated_at = before.updated_at;
                variant.revision = before.revision;
                if variant != before {
                    variant.updated_at = now;
                    variant.revision = next_revision(before.revision)?;
                }
            } else {
                variant.created_at = now;
                variant.updated_at = now;
                variant.revision = Revision::INITIAL;
            }
        }
        for starter in &mut plan.starters {
            if let Some(before) = current
                .as_ref()
                .and_then(|details| details.starters.iter().find(|value| value.id == starter.id))
            {
                starter.created_at = before.created_at;
                starter.updated_at = before.updated_at;
                starter.revision = before.revision;
                if starter != before {
                    starter.updated_at = now;
                    starter.revision = next_revision(before.revision)?;
                }
            } else {
                starter.created_at = now;
                starter.updated_at = now;
                starter.revision = Revision::INITIAL;
            }
        }
        plan.validate()?;
        let details = lettuce_characters::CharacterDetails {
            character: plan.character,
            scenes: plan.scenes,
            variants: plan.variants,
            starters: plan.starters,
        };
        if current.is_none()
            && character_row(self.transaction, details.character.id)
                .map_err(db_error)?
                .is_some()
        {
            return Err(RepositoryError::AlreadyExists);
        }
        replace_character_graph(self.transaction, &details, false)?;
        load_details(self.transaction, details.character.id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "save character: a required value is missing".to_owned(),
            })
    }

    pub fn duplicate_character(
        &self,
        request: ProfileDuplicateRequest,
    ) -> Result<ProfileDuplicateResult, RepositoryError> {
        duplicate_character_in(self.transaction, request)
    }
}

fn find_scene(
    details: &lettuce_characters::CharacterDetails,
    id: SceneId,
) -> Result<Scene, RepositoryError> {
    details
        .scenes
        .iter()
        .find(|scene| scene.id == id)
        .cloned()
        .ok_or(RepositoryError::NotFound)
}

fn find_variant(
    details: &lettuce_characters::CharacterDetails,
    id: SceneVariantId,
) -> Result<SceneVariant, RepositoryError> {
    details
        .variants
        .iter()
        .find(|variant| variant.id == id)
        .cloned()
        .ok_or(RepositoryError::NotFound)
}

fn find_starter(
    details: &lettuce_characters::CharacterDetails,
    id: ConversationStarterId,
) -> Result<ConversationStarter, RepositoryError> {
    details
        .starters
        .iter()
        .find(|starter| starter.id == id)
        .cloned()
        .ok_or(RepositoryError::NotFound)
}

fn remap_document(
    document: &SceneDocumentV1,
    links: &HashMap<SceneAssetLinkId, SceneAssetLinkId>,
) -> SceneDocumentV1 {
    let mut document = document.clone();
    for part in &mut document.parts {
        if let ScenePart::InlineAsset { link_id } = part
            && let Some(mapped) = links.get(link_id)
        {
            *link_id = *mapped;
        }
    }
    document
}

fn remap_widget_character_ids(
    node: &mut WidgetNode,
    source: CharacterId,
    destination: CharacterId,
) {
    match node {
        WidgetNode::CharacterInfo { character_id, .. } => {
            if *character_id == Some(source) {
                *character_id = Some(destination);
            }
        }
        WidgetNode::Box { children, .. } => {
            for child in children {
                remap_widget_character_ids(child, source, destination);
            }
        }
        _ => {}
    }
}

fn remap_presentation_character_id(
    presentation: &mut CharacterPresentationV1,
    source: CharacterId,
    destination: CharacterId,
) {
    for node in presentation
        .chat_appearance
        .chat_widget_slots
        .left
        .iter_mut()
        .chain(
            presentation
                .chat_appearance
                .chat_widget_slots
                .right
                .iter_mut(),
        )
    {
        remap_widget_character_ids(node, source, destination);
    }
}

fn ensure_scene_active(scene: &Scene) -> Result<(), RepositoryError> {
    if scene.status == LifecycleStatus::Archived {
        Err(RepositoryError::Archived)
    } else {
        Ok(())
    }
}

fn rewrite_scene_order(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    ordered: &[SceneId],
    previous: &BTreeMap<SceneId, u32>,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE scenes SET ordinal=ordinal+1000000 WHERE character_id=?1",
        [character_id.to_string()],
    )
    .map_err(db_error)?;
    for (ordinal, scene_id) in ordered.iter().enumerate() {
        let changed = previous
            .get(scene_id)
            .is_some_and(|old| *old != ordinal as u32);
        tx.execute("UPDATE scenes SET ordinal=?3,revision=revision+?4,updated_at=CASE WHEN ?4=1 THEN ?5 ELSE updated_at END WHERE character_id=?1 AND id=?2", params![character_id.to_string(), scene_id.to_string(), i64::try_from(ordinal).map_err(|error| RepositoryError::Storage {
            reason: error.to_string(),
        })?, changed as i64, now.get()]).map_err(db_error)?;
    }
    Ok(())
}

fn rewrite_variant_order(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    scene_id: SceneId,
    ordered: &[SceneVariantId],
    previous: &BTreeMap<SceneVariantId, u32>,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE scene_variants SET ordinal=ordinal+1000000 WHERE character_id=?1 AND scene_id=?2",
        params![character_id.to_string(), scene_id.to_string()],
    )
    .map_err(db_error)?;
    for (ordinal, variant_id) in ordered.iter().enumerate() {
        let changed = previous
            .get(variant_id)
            .is_some_and(|old| *old != ordinal as u32);
        tx.execute("UPDATE scene_variants SET ordinal=?3,revision=revision+?4,updated_at=CASE WHEN ?4=1 THEN ?5 ELSE updated_at END WHERE character_id=?1 AND id=?2", params![character_id.to_string(), variant_id.to_string(), i64::try_from(ordinal).map_err(|error| RepositoryError::Storage {
            reason: error.to_string(),
        })?, changed as i64, now.get()]).map_err(db_error)?;
    }
    Ok(())
}

fn rewrite_starter_order(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    ordered: &[ConversationStarterId],
    previous: &BTreeMap<ConversationStarterId, u32>,
    now: TimestampMillis,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE conversation_starters SET ordinal=ordinal+1000000 WHERE character_id=?1",
        [character_id.to_string()],
    )
    .map_err(db_error)?;
    for (ordinal, starter_id) in ordered.iter().enumerate() {
        let changed = previous
            .get(starter_id)
            .is_some_and(|old| *old != ordinal as u32);
        tx.execute("UPDATE conversation_starters SET ordinal=?3,revision=revision+?4,updated_at=CASE WHEN ?4=1 THEN ?5 ELSE updated_at END WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), i64::try_from(ordinal).map_err(|error| RepositoryError::Storage {
            reason: error.to_string(),
        })?, changed as i64, now.get()]).map_err(db_error)?;
    }
    Ok(())
}

fn rewrite_message_order(
    tx: &Transaction<'_>,
    character_id: CharacterId,
    starter_id: ConversationStarterId,
    ordered: &[StarterMessageId],
) -> Result<(), RepositoryError> {
    tx.execute("UPDATE starter_messages SET ordinal=ordinal+1000000 WHERE character_id=?1 AND starter_id=?2", params![character_id.to_string(), starter_id.to_string()]).map_err(db_error)?;
    for (ordinal, message_id) in ordered.iter().enumerate() {
        tx.execute(
            "UPDATE starter_messages SET ordinal=?3 WHERE character_id=?1 AND id=?2",
            params![
                character_id.to_string(),
                message_id.to_string(),
                i64::try_from(ordinal).map_err(|error| RepositoryError::Storage {
                    reason: error.to_string(),
                })?
            ],
        )
        .map_err(db_error)?;
    }
    Ok(())
}

impl SceneRepository for Database {
    fn add_scene(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene: Scene,
        now: TimestampMillis,
    ) -> Result<Scene, RepositoryError> {
        let mut scene = scene;
        scene.updated_at = now;
        validate(scene.validate())?;
        if scene.owner != SceneOwner::Character(character_id) {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "scene.owner",
                },
            ));
        }
        scene.validate_selected_variant(&[])?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        image_assets(&connection, scene.assets.iter().map(|asset| asset.asset_id))?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        if details.scenes.iter().any(|value| value.id == scene.id) {
            return Err(RepositoryError::AlreadyExists);
        }
        if scene.ordinal as usize > details.scenes.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "scene.ordinal",
                },
            ));
        }
        let mut ordered: Vec<_> = details.scenes.iter().map(|value| value.id).collect();
        ordered.insert(scene.ordinal as usize, scene.id);
        let previous = details
            .scenes
            .iter()
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_scene_order(&tx, character_id, &ordered, &previous, now)?;
        insert_scene(&tx, character_id, &scene)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        let result = load_details(&tx, character_id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "add scene: a required value is missing".to_owned(),
            })?
            .scenes
            .into_iter()
            .find(|value| value.id == scene.id)
            .ok_or_else(|| RepositoryError::Storage {
                reason: "add scene: a required value is missing".to_owned(),
            })?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    fn update_scene(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        draft: SceneDraftUpdate,
        now: TimestampMillis,
    ) -> Result<Scene, RepositoryError> {
        draft.validate()?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        let replacement = Scene {
            content: draft.content.clone(),
            direction: draft.direction.clone(),
            ..scene.clone()
        };
        let variants: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.scene_id == scene_id)
            .cloned()
            .collect();
        validate_scene_graph(&details, &replacement, &variants)?;
        tx.execute("UPDATE scenes SET content_json=?3,direction=?4,revision=revision+1,updated_at=?5 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), scene_id.to_string(), encode(&draft.content, DOCUMENT_VERSION)?, draft.direction, now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        let result = load_details(&tx, character_id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update scene: a required value is missing".to_owned(),
            })?
            .scenes
            .into_iter()
            .find(|value| value.id == scene_id)
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update scene: a required value is missing".to_owned(),
            })?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    fn remove_scene(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        replacement_default: Option<SceneId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        if details
            .starters
            .iter()
            .any(|starter| starter.scene_id == Some(scene_id))
        {
            return Err(RepositoryError::HasDependencies);
        }
        let replacement = if details.character.defaults.default_scene_id == Some(scene_id) {
            let value = replacement_default.ok_or(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.default_scene_id",
                },
            ))?;
            if value == scene_id || !details.scenes.iter().any(|candidate| candidate.id == value) {
                return Err(RepositoryError::Invalid(
                    lettuce_characters::ValidationError::InvalidReference {
                        field: "character.default_scene_id",
                    },
                ));
            }
            Some(value)
        } else if replacement_default.is_some() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.default_scene_id",
                },
            ));
        } else {
            None
        };
        tx.execute(
            "DELETE FROM scenes WHERE character_id=?1 AND id=?2",
            params![character_id.to_string(), scene_id.to_string()],
        )
        .map_err(db_error)?;
        let ordered: Vec<_> = details
            .scenes
            .iter()
            .filter_map(|value| (value.id != scene_id).then_some(value.id))
            .collect();
        let previous = details
            .scenes
            .iter()
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_scene_order(&tx, character_id, &ordered, &previous, now)?;
        if details.character.defaults.default_scene_id == Some(scene_id) {
            let mut defaults = details.character.defaults;
            defaults.default_scene_id = replacement;
            tx.execute(
                "UPDATE characters SET defaults_json=?2,default_scene_id=?3 WHERE id=?1",
                params![
                    character_id.to_string(),
                    encode(&defaults, DEFAULTS_VERSION)?,
                    id_text(replacement)
                ],
            )
            .map_err(db_error)?;
        }
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn reorder_scene(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        if target_ordinal as usize >= details.scenes.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "scene.ordinal",
                },
            ));
        }
        let mut ordered: Vec<_> = details.scenes.iter().map(|value| value.id).collect();
        let value = ordered.remove(scene.ordinal as usize);
        ordered.insert(target_ordinal as usize, value);
        let previous = details
            .scenes
            .iter()
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_scene_order(&tx, character_id, &ordered, &previous, now)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn add_variant(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        variant: SceneVariant,
        now: TimestampMillis,
    ) -> Result<SceneVariant, RepositoryError> {
        let mut variant = variant;
        variant.updated_at = now;
        validate(variant.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, variant.scene_id)?;
        ensure_scene_active(&scene)?;
        if details.variants.iter().any(|value| value.id == variant.id) {
            return Err(RepositoryError::AlreadyExists);
        }
        let siblings: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.scene_id == variant.scene_id)
            .map(|value| value.id)
            .collect();
        if variant.ordinal as usize > siblings.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "scene.variant.ordinal",
                },
            ));
        }
        let all_variants: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.scene_id == variant.scene_id)
            .cloned()
            .chain(std::iter::once(variant.clone()))
            .collect();
        validate_scene_graph(&details, &scene, &all_variants)?;
        let mut ordered = siblings;
        ordered.insert(variant.ordinal as usize, variant.id);
        let previous = details
            .variants
            .iter()
            .filter(|value| value.scene_id == variant.scene_id)
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_variant_order(
            &tx,
            character_id,
            variant.scene_id,
            &ordered,
            &previous,
            now,
        )?;
        insert_variant(&tx, character_id, &variant)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        let result = load_details(&tx, character_id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "add variant: a required value is missing".to_owned(),
            })?
            .variants
            .into_iter()
            .find(|value| value.id == variant.id)
            .ok_or_else(|| RepositoryError::Storage {
                reason: "add variant: a required value is missing".to_owned(),
            })?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    fn update_variant(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        variant_id: SceneVariantId,
        draft: SceneVariantDraftUpdate,
        now: TimestampMillis,
    ) -> Result<SceneVariant, RepositoryError> {
        draft.validate()?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let variant = find_variant(&details, variant_id)?;
        let scene = find_scene(&details, variant.scene_id)?;
        ensure_scene_active(&scene)?;
        let replacement = SceneVariant {
            content: draft.content.clone(),
            direction: draft.direction.clone(),
            ..variant.clone()
        };
        let variants: Vec<_> = details
            .variants
            .iter()
            .map(|value| {
                if value.id == variant_id {
                    replacement.clone()
                } else {
                    value.clone()
                }
            })
            .filter(|value| value.scene_id == variant.scene_id)
            .collect();
        validate_scene_graph(&details, &scene, &variants)?;
        tx.execute("UPDATE scene_variants SET content_json=?3,direction=?4,revision=revision+1,updated_at=?5 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), variant_id.to_string(), encode(&draft.content, DOCUMENT_VERSION)?, draft.direction, now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        let result = load_details(&tx, character_id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update variant: a required value is missing".to_owned(),
            })?
            .variants
            .into_iter()
            .find(|value| value.id == variant_id)
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update variant: a required value is missing".to_owned(),
            })?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    fn remove_variant(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        variant_id: SceneVariantId,
        replacement_selected: Option<SceneVariantId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        let variant = find_variant(&details, variant_id)?;
        if variant.scene_id != scene_id {
            return Err(RepositoryError::NotFound);
        }
        let prospective_selected = if scene.selected_variant_id == Some(variant_id) {
            Some(replacement_selected.ok_or(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "scene.selected_variant_id",
                },
            ))?)
        } else {
            scene.selected_variant_id
        };
        let prospective_scene = Scene {
            selected_variant_id: prospective_selected,
            ..scene.clone()
        };
        let prospective_variants: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.id != variant_id)
            .filter(|value| value.scene_id == scene_id)
            .cloned()
            .collect();
        validate_scene_graph(&details, &prospective_scene, &prospective_variants)?;
        if scene.selected_variant_id == Some(variant_id) {
            let replacement = replacement_selected.ok_or(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "scene.selected_variant_id",
                },
            ))?;
            if replacement == variant_id
                || !details
                    .variants
                    .iter()
                    .any(|value| value.id == replacement && value.scene_id == scene_id)
            {
                return Err(RepositoryError::Invalid(
                    lettuce_characters::ValidationError::InvalidReference {
                        field: "scene.selected_variant_id",
                    },
                ));
            }
            tx.execute("UPDATE scenes SET selected_variant_id=?3,revision=revision+1,updated_at=?4 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), scene_id.to_string(), replacement.to_string(), now.get()]).map_err(db_error)?;
        } else if replacement_selected.is_some() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "scene.selected_variant_id",
                },
            ));
        }
        tx.execute(
            "DELETE FROM scene_variants WHERE character_id=?1 AND id=?2",
            params![character_id.to_string(), variant_id.to_string()],
        )
        .map_err(db_error)?;
        let ordered: Vec<_> = details
            .variants
            .iter()
            .filter_map(|value| {
                (value.scene_id == scene_id && value.id != variant_id).then_some(value.id)
            })
            .collect();
        let previous = details
            .variants
            .iter()
            .filter(|value| value.scene_id == scene_id)
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_variant_order(&tx, character_id, scene_id, &ordered, &previous, now)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn reorder_variant(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        variant_id: SceneVariantId,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        ensure_scene_active(&find_scene(&details, scene_id)?)?;
        let variant = find_variant(&details, variant_id)?;
        if variant.scene_id != scene_id {
            return Err(RepositoryError::NotFound);
        }
        let mut ordered: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.scene_id == scene_id)
            .map(|value| value.id)
            .collect();
        if target_ordinal as usize >= ordered.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "scene.variant.ordinal",
                },
            ));
        }
        let value = ordered.remove(variant.ordinal as usize);
        ordered.insert(target_ordinal as usize, value);
        let previous = details
            .variants
            .iter()
            .filter(|value| value.scene_id == scene_id)
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_variant_order(&tx, character_id, scene_id, &ordered, &previous, now)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn select_variant(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        variant_id: Option<SceneVariantId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        if let Some(value) = variant_id
            && !details
                .variants
                .iter()
                .any(|variant| variant.id == value && variant.scene_id == scene_id)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "scene.selected_variant_id",
                },
            ));
        }
        tx.execute("UPDATE scenes SET selected_variant_id=?3,revision=revision+1,updated_at=?4 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), scene_id.to_string(), id_text(variant_id), now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn replace_scene_assets(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        scene_id: SceneId,
        assets: Vec<SceneAssetLink>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        image_assets(&connection, assets.iter().map(|asset| asset.asset_id))?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let scene = find_scene(&details, scene_id)?;
        ensure_scene_active(&scene)?;
        let mut replacement = scene.clone();
        replacement.assets = assets.clone();
        let variants: Vec<_> = details
            .variants
            .iter()
            .filter(|value| value.scene_id == scene_id)
            .cloned()
            .collect();
        replacement.validate_selected_variant(&variants)?;
        tx.execute(
            "DELETE FROM scene_assets WHERE character_id=?1 AND scene_id=?2",
            params![character_id.to_string(), scene_id.to_string()],
        )
        .map_err(db_error)?;
        insert_scene_assets(&tx, character_id, scene_id, &assets)?;
        tx.execute(
            "UPDATE scenes SET revision=revision+1,updated_at=?3 WHERE character_id=?1 AND id=?2",
            params![character_id.to_string(), scene_id.to_string(), now.get()],
        )
        .map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }
}

impl crate::ApiOperationTransaction<'_, '_> {
    pub fn import_starter(
        &self,
        character_id: CharacterId,
        expected: Revision,
        starter: ConversationStarter,
        now: TimestampMillis,
    ) -> Result<ConversationStarter, RepositoryError> {
        add_starter_in(self.transaction, character_id, expected, starter, now)
    }
}

fn add_starter_in(
    tx: &rusqlite::Transaction<'_>,
    character_id: CharacterId,
    expected_character_revision: Revision,
    starter: ConversationStarter,
    now: TimestampMillis,
) -> Result<ConversationStarter, RepositoryError> {
    let mut starter = starter;
    starter.updated_at = now;
    validate(starter.validate())?;
    if starter.character_id != character_id {
        return Err(RepositoryError::Invalid(
            lettuce_characters::ValidationError::InvalidReference {
                field: "starter.character_id",
            },
        ));
    }
    let details = ensure_root(tx, character_id, expected_character_revision, false)?;
    if details.starters.iter().any(|value| value.id == starter.id) {
        return Err(RepositoryError::AlreadyExists);
    }
    if let Some(scene_id) = starter.scene_id
        && !details.scenes.iter().any(|scene| scene.id == scene_id)
    {
        return Err(RepositoryError::Invalid(
            lettuce_characters::ValidationError::InvalidReference {
                field: "starter.scene_id",
            },
        ));
    }
    if starter.ordinal as usize > details.starters.len() {
        return Err(RepositoryError::Invalid(
            lettuce_characters::ValidationError::InvalidValue {
                field: "starter.ordinal",
            },
        ));
    }
    let mut ordered: Vec<_> = details.starters.iter().map(|value| value.id).collect();
    ordered.insert(starter.ordinal as usize, starter.id);
    let previous = details
        .starters
        .iter()
        .map(|value| (value.id, value.ordinal))
        .collect();
    rewrite_starter_order(tx, character_id, &ordered, &previous, now)?;
    insert_starter(tx, character_id, &starter)?;
    bump_root(tx, character_id, expected_character_revision, now)?;
    let result = load_details(tx, character_id)
        .map_err(db_error)?
        .ok_or_else(|| RepositoryError::Storage {
            reason: "add starter in: a required value is missing".to_owned(),
        })?
        .starters
        .into_iter()
        .find(|value| value.id == starter.id)
        .ok_or_else(|| RepositoryError::Storage {
            reason: "add starter in: a required value is missing".to_owned(),
        })?;
    Ok(result)
}

impl StarterRepository for Database {
    fn add_starter(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter: ConversationStarter,
        now: TimestampMillis,
    ) -> Result<ConversationStarter, RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let starter = add_starter_in(&tx, character_id, expected_character_revision, starter, now)?;
        tx.commit().map_err(db_error)?;
        Ok(starter)
    }

    fn update_starter(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        draft: ConversationStarterDraftUpdate,
        now: TimestampMillis,
    ) -> Result<ConversationStarter, RepositoryError> {
        draft.validate()?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let current = find_starter(&details, starter_id)?;
        if let Some(scene_id) = draft.scene_id
            && !details.scenes.iter().any(|scene| scene.id == scene_id)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "starter.scene_id",
                },
            ));
        }
        let replacement = ConversationStarter {
            name: draft.name.clone(),
            scene_id: draft.scene_id,
            prompt_id: draft.prompt_id,
            lorebooks: draft.lorebooks.clone(),
            ..current.clone()
        };
        validate(replacement.validate())?;
        tx.execute("UPDATE conversation_starters SET name=?3,scene_id=?4,prompt_id=?5,lorebooks_json=?6,revision=revision+1,updated_at=?7 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), draft.name, id_text(draft.scene_id), id_text(draft.prompt_id), encode(&draft.lorebooks, LOREBOOK_VERSION)?, now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        let result = load_details(&tx, character_id)
            .map_err(db_error)?
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update starter: a required value is missing".to_owned(),
            })?
            .starters
            .into_iter()
            .find(|value| value.id == starter_id)
            .ok_or_else(|| RepositoryError::Storage {
                reason: "update starter: a required value is missing".to_owned(),
            })?;
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    fn remove_starter(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        replacement_default: Option<ConversationStarterId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let _starter = find_starter(&details, starter_id)?;
        let replacement = if details.character.defaults.default_starter_id == Some(starter_id) {
            let value = replacement_default.ok_or(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.default_starter_id",
                },
            ))?;
            if value == starter_id || !details.starters.iter().any(|starter| starter.id == value) {
                return Err(RepositoryError::Invalid(
                    lettuce_characters::ValidationError::InvalidReference {
                        field: "character.default_starter_id",
                    },
                ));
            }
            Some(value)
        } else if replacement_default.is_some() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.default_starter_id",
                },
            ));
        } else {
            None
        };
        tx.execute(
            "DELETE FROM conversation_starters WHERE character_id=?1 AND id=?2",
            params![character_id.to_string(), starter_id.to_string()],
        )
        .map_err(db_error)?;
        let ordered: Vec<_> = details
            .starters
            .iter()
            .filter_map(|value| (value.id != starter_id).then_some(value.id))
            .collect();
        let previous = details
            .starters
            .iter()
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_starter_order(&tx, character_id, &ordered, &previous, now)?;
        if details.character.defaults.default_starter_id == Some(starter_id) {
            let mut defaults = details.character.defaults;
            defaults.default_starter_id = replacement;
            tx.execute(
                "UPDATE characters SET defaults_json=?2,default_starter_id=?3 WHERE id=?1",
                params![
                    character_id.to_string(),
                    encode(&defaults, DEFAULTS_VERSION)?,
                    id_text(replacement)
                ],
            )
            .map_err(db_error)?;
        }
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn reorder_starter(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let starter = find_starter(&details, starter_id)?;
        if target_ordinal as usize >= details.starters.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "starter.ordinal",
                },
            ));
        }
        let mut ordered: Vec<_> = details.starters.iter().map(|value| value.id).collect();
        let value = ordered.remove(starter.ordinal as usize);
        ordered.insert(target_ordinal as usize, value);
        let previous = details
            .starters
            .iter()
            .map(|value| (value.id, value.ordinal))
            .collect();
        rewrite_starter_order(&tx, character_id, &ordered, &previous, now)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn insert_message(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        message: StarterMessage,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        validate(message.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let starter = find_starter(&details, starter_id)?;
        if starter.messages.iter().any(|value| value.id == message.id) {
            return Err(RepositoryError::AlreadyExists);
        }
        if target_ordinal as usize > starter.messages.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "starter.message.ordinal",
                },
            ));
        }
        let mut ordered: Vec<_> = starter.messages.iter().map(|value| value.id).collect();
        ordered.insert(target_ordinal as usize, message.id);
        rewrite_message_order(&tx, character_id, starter_id, &ordered)?;
        tx.execute("INSERT INTO starter_messages(character_id,starter_id,id,role,content,ordinal) VALUES (?1,?2,?3,?4,?5,?6)", params![character_id.to_string(), starter_id.to_string(), message.id.to_string(), role_name(message.role), message.content, i64::from(target_ordinal)]).map_err(db_error)?;
        tx.execute("UPDATE conversation_starters SET revision=revision+1,updated_at=?3 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn update_message(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        message: StarterMessage,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        validate(message.validate())?;
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let starter = find_starter(&details, starter_id)?;
        if !starter.messages.iter().any(|value| value.id == message.id) {
            return Err(RepositoryError::NotFound);
        }
        tx.execute(
            "UPDATE starter_messages SET role=?3,content=?4 WHERE character_id=?1 AND id=?2",
            params![
                character_id.to_string(),
                message.id.to_string(),
                role_name(message.role),
                message.content
            ],
        )
        .map_err(db_error)?;
        tx.execute("UPDATE conversation_starters SET revision=revision+1,updated_at=?3 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn remove_message(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        message_id: StarterMessageId,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let starter = find_starter(&details, starter_id)?;
        if !starter.messages.iter().any(|value| value.id == message_id) {
            return Err(RepositoryError::NotFound);
        }
        tx.execute(
            "DELETE FROM starter_messages WHERE character_id=?1 AND id=?2",
            params![character_id.to_string(), message_id.to_string()],
        )
        .map_err(db_error)?;
        let ordered: Vec<_> = starter
            .messages
            .iter()
            .filter_map(|value| (value.id != message_id).then_some(value.id))
            .collect();
        rewrite_message_order(&tx, character_id, starter_id, &ordered)?;
        tx.execute("UPDATE conversation_starters SET revision=revision+1,updated_at=?3 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn reorder_message(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        message_id: StarterMessageId,
        target_ordinal: u32,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let starter = find_starter(&details, starter_id)?;
        let Some(current) = starter
            .messages
            .iter()
            .position(|value| value.id == message_id)
        else {
            return Err(RepositoryError::NotFound);
        };
        if target_ordinal as usize >= starter.messages.len() {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidValue {
                    field: "starter.message.ordinal",
                },
            ));
        }
        let mut ordered: Vec<_> = starter.messages.iter().map(|value| value.id).collect();
        let value = ordered.remove(current);
        ordered.insert(target_ordinal as usize, value);
        rewrite_message_order(&tx, character_id, starter_id, &ordered)?;
        tx.execute("UPDATE conversation_starters SET revision=revision+1,updated_at=?3 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }

    fn change_scene(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        scene_id: Option<SceneId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        self.update_starter_selection(
            character_id,
            expected_character_revision,
            starter_id,
            Some(scene_id),
            None,
            None,
            now,
        )
    }
    fn change_prompt(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        prompt_id: Option<PromptDocumentId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        self.update_starter_selection(
            character_id,
            expected_character_revision,
            starter_id,
            None,
            Some(prompt_id),
            None,
            now,
        )
    }
    fn change_lorebooks(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        lorebooks: Selection<Vec<LorebookId>>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        self.update_starter_selection(
            character_id,
            expected_character_revision,
            starter_id,
            None,
            None,
            Some(lorebooks),
            now,
        )
    }
    fn set_default_starter(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: Option<ConversationStarterId>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        if let Some(value) = starter_id
            && !details.starters.iter().any(|starter| starter.id == value)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "character.default_starter_id",
                },
            ));
        }
        let mut defaults = details.character.defaults;
        defaults.default_starter_id = starter_id;
        tx.execute(
            "UPDATE characters SET defaults_json=?2,default_starter_id=?3 WHERE id=?1",
            params![
                character_id.to_string(),
                encode(&defaults, DEFAULTS_VERSION)?,
                id_text(starter_id)
            ],
        )
        .map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }
}

impl Database {
    #[allow(clippy::too_many_arguments)]
    fn update_starter_selection(
        &self,
        character_id: CharacterId,
        expected_character_revision: Revision,
        starter_id: ConversationStarterId,
        scene_id: Option<Option<SceneId>>,
        prompt_id: Option<Option<PromptDocumentId>>,
        lorebooks: Option<Selection<Vec<LorebookId>>>,
        now: TimestampMillis,
    ) -> Result<(), RepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| RepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let details = ensure_root(&tx, character_id, expected_character_revision, false)?;
        let current = find_starter(&details, starter_id)?;
        let new_scene = scene_id.unwrap_or(current.scene_id);
        if let Some(value) = new_scene
            && !details.scenes.iter().any(|scene| scene.id == value)
        {
            return Err(RepositoryError::Invalid(
                lettuce_characters::ValidationError::InvalidReference {
                    field: "starter.scene_id",
                },
            ));
        }
        let new_prompt = prompt_id.unwrap_or(current.prompt_id);
        let new_lorebooks = lorebooks.unwrap_or(current.lorebooks);
        let draft = ConversationStarterDraftUpdate {
            name: current.name,
            scene_id: new_scene,
            prompt_id: new_prompt,
            lorebooks: new_lorebooks.clone(),
        };
        draft.validate()?;
        tx.execute("UPDATE conversation_starters SET scene_id=?3,prompt_id=?4,lorebooks_json=?5,revision=revision+1,updated_at=?6 WHERE character_id=?1 AND id=?2", params![character_id.to_string(), starter_id.to_string(), id_text(new_scene), id_text(new_prompt), encode(&new_lorebooks, LOREBOOK_VERSION)?, now.get()]).map_err(db_error)?;
        bump_root(&tx, character_id, expected_character_revision, now)?;
        tx.commit().map_err(db_error)
    }
}

/// Clears `prompt_id` from every character default (direct, group and
/// companion prompts) and starter that selects it, and moves each changed
/// character's revision. Returns the characters that changed.
pub(crate) fn clear_prompt_references_in(
    tx: &Transaction<'_>,
    prompt_id: PromptDocumentId,
    now: TimestampMillis,
) -> Result<BTreeSet<CharacterId>, rusqlite::Error> {
    let mut changed = BTreeSet::new();
    let rows = tx
        .prepare(
            "SELECT id,defaults_json FROM characters WHERE direct_prompt_id=?1 OR group_roleplay_prompt_id=?1 OR instr(defaults_json,?1)>0 ORDER BY id",
        )?
        .query_map([prompt_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, payload) in rows {
        let mut defaults: CharacterDefaults = decode(&payload, DEFAULTS_VERSION)?;
        let mut touched = false;
        for selection in [
            &mut defaults.direct_prompt_id,
            &mut defaults.group_roleplay_prompt_id,
        ] {
            if *selection == Some(prompt_id) {
                *selection = None;
                touched = true;
            }
        }
        if let Some(soul) = defaults.companion_soul.as_mut()
            && soul.prompting.prompt_template_id == Some(prompt_id)
        {
            soul.prompting.prompt_template_id = None;
            touched = true;
        }
        if !touched {
            continue;
        }
        tx.execute(
            "UPDATE characters SET defaults_json=?2,direct_prompt_id=?3,group_conversation_prompt_id=?4,group_roleplay_prompt_id=?5 WHERE id=?1",
            params![
                id,
                encode(&defaults, DEFAULTS_VERSION).map_err(|_| invalid())?,
                id_text(defaults.direct_prompt_id),
                None::<String>,
                id_text(defaults.group_roleplay_prompt_id),
            ],
        )?;
        changed.insert(parse_id(id)?);
    }
    let starters = tx
        .prepare("UPDATE conversation_starters SET prompt_id=NULL,revision=revision+1,updated_at=max(updated_at,?2) WHERE prompt_id=?1 RETURNING character_id")?
        .query_map(params![prompt_id.to_string(), now.get()], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for character in starters {
        changed.insert(parse_id(character)?);
    }
    bump_characters_in(tx, &changed, now)?;
    Ok(changed)
}

/// Clears `voice_id` from every character that speaks with it and moves each
/// changed character's revision. Returns the characters that changed.
pub(crate) fn clear_voice_profile_references_in(
    tx: &Transaction<'_>,
    voice_id: lettuce_types::VoiceProfileId,
    now: TimestampMillis,
) -> Result<BTreeSet<CharacterId>, rusqlite::Error> {
    let mut changed = BTreeSet::new();
    let rows = tx
        .prepare("SELECT id,defaults_json FROM characters WHERE voice_profile_id=?1 ORDER BY id")?
        .query_map([voice_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, payload) in rows {
        let mut defaults: CharacterDefaults = decode(&payload, DEFAULTS_VERSION)?;
        if defaults.voice == Some(lettuce_characters::VoicePreference::VoiceProfile(voice_id)) {
            defaults.voice = None;
        }
        tx.execute(
            "UPDATE characters SET defaults_json=?2,voice_profile_id=NULL WHERE id=?1",
            params![
                id,
                encode(&defaults, DEFAULTS_VERSION).map_err(|_| invalid())?
            ],
        )?;
        changed.insert(parse_id(id)?);
    }
    bump_characters_in(tx, &changed, now)?;
    Ok(changed)
}

/// Clears every saved voice of the provider from the characters that speak
/// with it, since deleting the provider deletes those voices.
pub(crate) fn clear_provider_voice_references_in(
    tx: &Transaction<'_>,
    provider_id: lettuce_types::AudioProviderId,
) -> Result<(), rusqlite::Error> {
    let voices = tx
        .prepare("SELECT id FROM user_voices WHERE provider_id=?1 ORDER BY id")?
        .query_map([provider_id.to_string()], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = crate::now()?;
    for voice in voices {
        clear_voice_profile_references_in(tx, parse_id(voice)?, now)?;
    }
    Ok(())
}

/// Removes `lorebook_id` from every starter's explicit lorebook selection and
/// moves each changed character's revision. Returns the characters that
/// changed.
pub(crate) fn clear_starter_lorebook_in(
    tx: &Transaction<'_>,
    lorebook_id: LorebookId,
    now: TimestampMillis,
) -> Result<BTreeSet<CharacterId>, rusqlite::Error> {
    let mut changed = BTreeSet::new();
    let rows = tx
        .prepare("SELECT character_id,id,lorebooks_json FROM conversation_starters WHERE instr(lorebooks_json,?1)>0 ORDER BY character_id,id")?
        .query_map([lorebook_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (character, starter, payload) in rows {
        let selection: Selection<Vec<LorebookId>> = decode(&payload, LOREBOOK_VERSION)?;
        let Selection::Explicit(mut books) = selection else {
            continue;
        };
        let before = books.len();
        books.retain(|book| *book != lorebook_id);
        if books.len() == before {
            continue;
        }
        tx.execute(
            "UPDATE conversation_starters SET lorebooks_json=?3,revision=revision+1,updated_at=max(updated_at,?4) WHERE character_id=?1 AND id=?2",
            params![
                character,
                starter,
                encode(&Selection::Explicit(books), LOREBOOK_VERSION).map_err(|_| invalid())?,
                now.get()
            ],
        )?;
        changed.insert(parse_id(character)?);
    }
    bump_characters_in(tx, &changed, now)?;
    Ok(changed)
}

fn bump_characters_in(
    tx: &Transaction<'_>,
    characters: &BTreeSet<CharacterId>,
    now: TimestampMillis,
) -> Result<(), rusqlite::Error> {
    for character in characters {
        tx.execute(
            "UPDATE characters SET revision=revision+1,updated_at=max(updated_at,?2) WHERE id=?1",
            params![character.to_string(), now.get()],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod smoke_tests {
    use super::*;
    use lettuce_characters::{
        CharacterMedia, CharacterPresentationV1, CharacterProvenance, ScenePart,
    };
    use lettuce_companions::{
        CompanionSoulConfig, CompanionSoulIdentity, SoulCategory, SoulFact, SoulFactKind,
        SoulFactPolicy, SoulOwner, SoulRepository,
    };
    use lettuce_models::ModelProfileRepository;
    use lettuce_types::{PageLimit, PageRequest};

    fn image_asset(database: &Database, byte: u8) -> AssetId {
        let blob_id = lettuce_types::MediaBlobId::new();
        let asset_id = AssetId::new();
        let mut hash = asset_id.to_string().replace('-', "");
        hash.push_str(&hash.clone());
        hash.replace_range(0..2, &format!("{byte:02x}"));
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "INSERT INTO media_blobs (id,content_hash,kind,mime_type,byte_size,width,height,duration_ms,validation_version,state,created_at,updated_at) VALUES (?1,?2,'image','image/png',1,1,1,NULL,1,'ready',1,1)",
                params![blob_id.to_string(), hash],
            )
            .expect("blob");
        connection
            .execute(
                "INSERT INTO media_assets (id,blob_id,blob_kind,kind,origin,retention,expires_at,provenance_json,revision,created_at,updated_at) VALUES (?1,?2,'image','other_image','upload','library',NULL,'{}',1,1,1)",
                params![asset_id.to_string(), blob_id.to_string()],
            )
            .expect("asset");
        asset_id
    }

    fn companion_plan(character_id: CharacterId) -> CreateCharacterPlan {
        let companion_soul = CompanionSoulConfig {
            soul: CompanionSoulIdentity {
                essence: "Quietly determined".into(),
                traits: "Patient and observant".into(),
                backstory: "Moved to the coast".into(),
                appearance: "Weathered coat".into(),
                goals: "Build a home".into(),
                likes: "Rain".into(),
                voice: "Low and measured".into(),
                relational_style: "Earns trust slowly".into(),
                vulnerabilities: "Fears dependence".into(),
                fears: "Being forgotten".into(),
                habits: "Counts doorways".into(),
                boundaries: "Needs solitude".into(),
                ..CompanionSoulIdentity::default()
            },
            authored_facts: [
                SoulCategory::Essence,
                SoulCategory::Traits,
                SoulCategory::Backstory,
                SoulCategory::Appearance,
                SoulCategory::Goals,
                SoulCategory::Likes,
                SoulCategory::Voice,
                SoulCategory::RelationalStyle,
                SoulCategory::Vulnerabilities,
                SoulCategory::Fears,
                SoulCategory::Habits,
                SoulCategory::Boundaries,
            ]
            .into_iter()
            .map(|category| SoulFact {
                id: String::new(),
                category,
                value: category.as_str().to_owned(),
                kind: SoulFactKind::Authored,
                policy: if category == SoulCategory::Backstory {
                    SoulFactPolicy::Historical
                } else {
                    SoulFactPolicy::Adaptive
                },
                slot: category.as_str().to_owned(),
                confidence: 1.0,
                evidence_count: 1,
                weight: 1.0,
                valid_from: TimestampMillis::UNIX_EPOCH,
                valid_until: None,
                locked: false,
                source_memory_ids: Vec::new(),
                created_at: TimestampMillis::UNIX_EPOCH,
                supersedes: Vec::new(),
                superseded_by: None,
                superseded_at: None,
            })
            .collect(),
            relationship_defaults: lettuce_companions::RelationshipDefaults::default(),
            prompting: lettuce_companions::CompanionPromptingConfig::default(),
        };
        let character = Character::new(
            character_id,
            CharacterProfile {
                name: "Companion Ada".into(),
                nickname: None,
                description: None,
                definition: Some("A companion".into()),
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul: Some(companion_soul),
                ..CharacterDefaults::default()
            },
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(7),
        )
        .expect("companion character");
        CreateCharacterPlan {
            character,
            scenes: Vec::new(),
            variants: Vec::new(),
            starters: Vec::new(),
        }
    }

    #[test]
    fn scheduled_notes_belong_to_any_character_and_survive_a_mode_switch() {
        use lettuce_companions::{
            CompanionScheduledNote, CompanionScheduledNoteError, CompanionScheduledNoteRepository,
            ScheduledNoteRecurrence,
        };
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let mut plan = companion_plan(character_id);
        let companion_soul = plan.character.defaults.companion_soul.take();
        plan.character.defaults.interaction_mode = lettuce_characters::InteractionMode::Roleplay;
        let created = CharacterRepository::create(&database, plan).expect("create");
        let note = |character_id| CompanionScheduledNote {
            id: uuid::Uuid::new_v4(),
            character_id,
            label: "Birthday".into(),
            content: "Her birthday is today.".into(),
            available_at: TimestampMillis::new(100),
            expires_at: None,
            recurrence: ScheduledNoteRecurrence::Yearly,
            recurrence_window_ms: None,
            enabled: true,
            created_at: TimestampMillis::new(8),
            updated_at: TimestampMillis::new(8),
        };
        let stored = database
            .upsert_scheduled_note(note(character_id))
            .expect("a roleplay character takes notes");
        let changed = database
            .upsert_scheduled_note(CompanionScheduledNote {
                content: "Updated".into(),
                ..stored.clone()
            })
            .expect("update");
        assert_eq!(changed.content, "Updated");
        assert_eq!(
            database.list_scheduled_notes(character_id).expect("list"),
            std::slice::from_ref(&changed),
        );
        let switched = CharacterRepository::update_defaults(
            &database,
            character_id,
            created.character.revision,
            CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul,
                ..created.character.defaults.clone()
            },
            TimestampMillis::new(9),
        )
        .expect("switch to companion");
        assert_eq!(
            switched.defaults.interaction_mode,
            lettuce_characters::InteractionMode::Companion
        );
        assert_eq!(
            database.list_scheduled_notes(character_id).expect("list"),
            std::slice::from_ref(&changed),
        );
        database.delete_scheduled_note(changed.id).expect("delete");
        assert!(
            database
                .list_scheduled_notes(character_id)
                .expect("list")
                .is_empty()
        );
        let unknown = CharacterId::new();
        assert_eq!(
            database
                .list_scheduled_notes(unknown)
                .expect_err("unknown character"),
            CompanionScheduledNoteError::CharacterNotFound
        );
        assert_eq!(
            database
                .upsert_scheduled_note(note(unknown))
                .expect_err("unknown character"),
            CompanionScheduledNoteError::CharacterNotFound
        );
    }

    #[test]
    fn character_provider_voice_waits_for_deferred_provider_and_clears_a_deleted_one() {
        use lettuce_speech::{AudioProvider, AudioProviderConfig, TtsConfigurationRepository};
        use lettuce_sync::{
            CanonicalPayload, ChangeOperation, LocalChangeJournal, NewCanonicalChange, SyncEntity,
        };
        let database = Database::open_in_memory().expect("database");
        let provider = AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            label: "Voice provider".into(),
            api_key_ref: None,
            config: AudioProviderConfig::OpenAiCompatible {
                base_url: None,
                request_path: None,
            },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let mut plan = companion_plan(CharacterId::new());
        plan.character.defaults.voice = Some(lettuce_characters::VoicePreference::Provider {
            provider_id: provider.id,
            voice_id: "narrator".into(),
            model_id: None,
            voice_name: None,
        });
        let details = lettuce_characters::CharacterDetails {
            character: plan.character,
            scenes: plan.scenes,
            variants: plan.variants,
            starters: plan.starters,
        };
        let change = database
            .record_local_change(
                lettuce_types::OperationId::new(),
                NewCanonicalChange::new(
                    SyncEntity::new(
                        lettuce_sync::AUDIO_PROVIDER_SYNC_KIND,
                        provider.id.to_string(),
                    )
                    .expect("entity"),
                    ChangeOperation::Insert,
                    None,
                    Some(
                        CanonicalPayload::new(
                            lettuce_sync::AUDIO_PROVIDER_SYNC_SCHEMA,
                            lettuce_sync::AUDIO_PROVIDER_SYNC_VERSION,
                            serde_json::to_vec(&provider).expect("payload"),
                        )
                        .expect("canonical"),
                    ),
                )
                .expect("change"),
                TimestampMillis::new(1),
            )
            .expect("journal");
        {
            let mut connection = database.connection().expect("connection");
            connection.execute("INSERT INTO sync_deferred_changes(change_id,entity_kind,entity_id,deferred_at) VALUES (?1,'audio_provider',?2,1)",
                params![change.change.id().as_uuid().to_string(), provider.id.to_string()]).expect("provider is deferred");
            let transaction = connection.transaction().expect("transaction");
            assert_eq!(
                sync_replace_character(&transaction, &details),
                Err(RepositoryError::NotFound)
            );
        }
        database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider arrives");
        {
            let mut connection = database.connection().expect("connection");
            connection
                .execute("DELETE FROM sync_deferred_changes", [])
                .expect("delivered");
            let transaction = connection.transaction().expect("transaction");
            sync_replace_character(&transaction, &details).expect("character applies");
            transaction.commit().expect("commit");
        }
        assert_eq!(
            CharacterRepository::get(&database, details.character.id)
                .expect("character")
                .expect("present")
                .character
                .defaults
                .voice,
            details.character.defaults.voice
        );
        let without_provider = Database::open_in_memory().expect("deleted provider target");
        {
            let mut connection = without_provider.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            sync_replace_character(&transaction, &details)
                .expect("missing provider no longer deferred");
            transaction.commit().expect("commit");
        }
        assert_eq!(
            CharacterRepository::get(&without_provider, details.character.id)
                .expect("character")
                .expect("present")
                .character
                .defaults
                .voice,
            None
        );
    }

    fn soul_rows(database: &Database, character_id: CharacterId, scope: Option<&str>) -> i64 {
        database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT (SELECT count(*) FROM companion_soul_states WHERE character_id = ?1 AND (?2 IS NULL OR scope = ?2))
                      + (SELECT count(*) FROM companion_soul_facts WHERE character_id = ?1 AND (?2 IS NULL OR scope = ?2))",
                params![character_id.to_string(), scope],
                |row| row.get(0),
            )
            .expect("soul rows")
    }

    /// A stored chat of the given kind with its own Soul of the companion, formed from the current settings.
    fn chat_with_soul(
        database: &Database,
        character_id: CharacterId,
        kind: &str,
        now: i64,
    ) -> SoulOwner {
        let conversation_id = lettuce_types::ConversationId::new();
        let branch_id = lettuce_types::ConversationBranchId::new().to_string();
        let mut connection = database.connection().expect("connection");
        let tx = connection.transaction().expect("transaction");
        tx.execute(
            "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json, revision, created_at, updated_at)
             VALUES (?1, ?3, 'active', 'Chat', ?2, '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
            params![conversation_id.to_string(), branch_id, kind],
        )
        .expect("conversation");
        tx.execute(
            "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at)
             VALUES (?1, ?2, 'active', 1, 1, 1)",
            params![conversation_id.to_string(), branch_id],
        )
        .expect("branch");
        ensure_companion_soul_in(
            &tx,
            character_id,
            conversation_id,
            TimestampMillis::new(now),
        )
        .expect("chat soul");
        tx.commit().expect("commit");
        SoulOwner {
            character_id,
            conversation_id,
        }
    }

    #[test]
    fn a_new_chat_forms_its_soul_from_the_authored_settings_and_the_character_holds_none() {
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let plan = companion_plan(character_id);
        CharacterRepository::create(&database, plan.clone()).expect("create");
        let loaded = CharacterRepository::get(&database, character_id)
            .expect("get character")
            .expect("character");
        assert_eq!(
            loaded.character.defaults.companion_soul,
            plan.character.defaults.companion_soul
        );
        assert_eq!(soul_rows(&database, character_id, None), 0);

        let chat = chat_with_soul(&database, character_id, "direct", 7);
        assert_eq!(soul_rows(&database, character_id, Some("")), 0);
        let state = SoulRepository::get(&database, chat)
            .expect("get soul")
            .expect("soul");
        assert_eq!(state.revision, Revision::INITIAL);
        assert_eq!(state.facts.len(), 12);
        assert!(state.facts.iter().all(|fact| {
            fact.created_at == TimestampMillis::new(7) && fact.valid_from == TimestampMillis::new(7)
        }));
        assert!(
            state
                .facts
                .iter()
                .find(|fact| fact.category == SoulCategory::Backstory)
                .expect("backstory")
                .locked
        );
    }

    /// Creating a companion, switching a roleplay character to companion, syncing that switch and duplicating a companion all leave the Soul to the chats.
    #[test]
    fn creating_switching_syncing_and_duplicating_a_companion_write_no_character_soul() {
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let mut plan = companion_plan(character_id);
        let companion_soul = plan.character.defaults.companion_soul.take();
        plan.character.defaults.interaction_mode = lettuce_characters::InteractionMode::Roleplay;
        let created = CharacterRepository::create(&database, plan).expect("create");
        let defaults = CharacterDefaults {
            interaction_mode: lettuce_characters::InteractionMode::Companion,
            companion_soul: companion_soul.clone(),
            ..created.character.defaults.clone()
        };
        CharacterRepository::update_defaults(
            &database,
            character_id,
            created.character.revision,
            defaults,
            TimestampMillis::new(20),
        )
        .expect("switch to companion");
        assert_eq!(soul_rows(&database, character_id, None), 0);

        let copy = ProfileDuplicateRepository::duplicate_character(
            &database,
            ProfileDuplicateRequest {
                source_character_id: character_id,
                destination_character_id: CharacterId::new(),
                destination_name: None,
                now: TimestampMillis::new(30),
            },
        )
        .expect("duplicate");
        assert_eq!(soul_rows(&database, copy.character_id, None), 0);
        let copied_chat = chat_with_soul(&database, copy.character_id, "direct", 31);
        assert_eq!(
            SoulRepository::get(&database, copied_chat)
                .expect("get copied soul")
                .expect("copied soul")
                .facts
                .len(),
            12
        );

        let synced_id = CharacterId::new();
        let mut synced = companion_plan(synced_id);
        let synced_soul = synced.character.defaults.companion_soul.take();
        synced.character.defaults.interaction_mode = lettuce_characters::InteractionMode::Roleplay;
        let mut details = CharacterRepository::create(&database, synced).expect("synced source");
        details.character.defaults.interaction_mode =
            lettuce_characters::InteractionMode::Companion;
        details.character.defaults.companion_soul = synced_soul;
        {
            let mut connection = database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            sync_replace_character(&transaction, &details).expect("sync switch");
            transaction.commit().expect("commit");
        }
        assert_eq!(soul_rows(&database, synced_id, None), 0);
        let created_id = CharacterId::new();
        CharacterRepository::create(&database, companion_plan(created_id)).expect("companion");
        assert_eq!(soul_rows(&database, created_id, None), 0);
    }

    /// An authored fact saved after creation reaches the Soul of every chat of the companion by its id, a 1:1 chat's and a group chat's alike.
    #[test]
    fn authored_facts_saved_later_join_every_chat_soul_by_id() {
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let created =
            CharacterRepository::create(&database, companion_plan(character_id)).expect("create");
        let chats = [
            chat_with_soul(&database, character_id, "direct", 8),
            chat_with_soul(&database, character_id, "direct", 9),
            chat_with_soul(&database, character_id, "group", 10),
        ];
        let mut config = created
            .character
            .defaults
            .companion_soul
            .clone()
            .expect("companion settings");
        config.authored_facts[0].value = "edited in settings".into();
        let mut added = config.authored_facts[0].clone();
        added.id = "grew-up-in-oslo".into();
        added.value = "Grew up in Oslo".into();
        config.authored_facts.push(added);
        CharacterRepository::update_defaults(
            &database,
            character_id,
            created.character.revision,
            CharacterDefaults {
                companion_soul: Some(config),
                ..created.character.defaults.clone()
            },
            TimestampMillis::new(20),
        )
        .expect("save authored facts");
        for chat in chats {
            let soul = SoulRepository::get(&database, chat)
                .expect("get soul")
                .expect("soul");
            assert_eq!(soul.facts.len(), 13);
            assert!(
                soul.facts
                    .iter()
                    .any(|fact| fact.id == "grew-up-in-oslo" && fact.value == "Grew up in Oslo")
            );
            assert!(
                soul.facts
                    .iter()
                    .all(|fact| fact.value != "edited in settings")
            );
        }
        assert_eq!(soul_rows(&database, character_id, Some("")), 0);
    }

    #[test]
    fn roleplay_character_create_does_not_seed_soul_state() {
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let mut plan = companion_plan(character_id);
        plan.character.defaults.interaction_mode = lettuce_characters::InteractionMode::Roleplay;
        plan.character.defaults.companion_soul = None;
        CharacterRepository::create(&database, plan).expect("create");
        assert_eq!(soul_rows(&database, character_id, None), 0);
    }

    /// Authored settings no chat could form a Soul from are refused when the companion is created.
    #[test]
    fn unusable_authored_soul_settings_roll_back_the_character_root() {
        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        let mut plan = companion_plan(character_id);
        let config = plan
            .character
            .defaults
            .companion_soul
            .as_mut()
            .expect("companion settings");
        // Valid on its own, but it ends before the companion exists.
        config.authored_facts[0].valid_until = Some(TimestampMillis::new(5));
        assert!(matches!(
            CharacterRepository::create(&database, plan),
            Err(RepositoryError::Storage { .. })
        ));
        assert_eq!(
            CharacterRepository::get(&database, character_id).expect("get character"),
            None
        );
        assert_eq!(soul_rows(&database, character_id, None), 0);
    }

    fn graph_fixture(
        database: &Database,
    ) -> (CreateCharacterPlan, AssetId, SceneId, ConversationStarterId) {
        let media_asset = image_asset(database, 1);
        let scene_asset_a = image_asset(database, 2);
        let scene_asset_b = image_asset(database, 3);
        let character_id = CharacterId::new();
        let scene_id = SceneId::new();
        let link_a = SceneAssetLinkId::new();
        let link_b = SceneAssetLinkId::new();
        let variant_id = SceneVariantId::new();
        let starter_id = ConversationStarterId::new();
        let scene = Scene {
            id: scene_id,
            owner: SceneOwner::Character(character_id),
            status: LifecycleStatus::Active,
            ordinal: 0,
            content: SceneDocumentV1::new(vec![ScenePart::InlineAsset { link_id: link_a }])
                .expect("scene document"),
            direction: Some("Begin quietly".into()),
            selected_variant_id: Some(variant_id),
            assets: vec![
                SceneAssetLink {
                    id: link_a,
                    asset_id: scene_asset_a,
                    slot: SceneAssetSlot::Inline,
                    ordinal: 0,
                },
                SceneAssetLink {
                    id: link_b,
                    asset_id: scene_asset_b,
                    slot: SceneAssetSlot::Inline,
                    ordinal: 1,
                },
            ],
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let variant = SceneVariant {
            id: variant_id,
            scene_id,
            ordinal: 0,
            content: SceneDocumentV1::new(vec![ScenePart::InlineAsset { link_id: link_b }])
                .expect("variant document"),
            direction: Some("Or with urgency".into()),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let starter = ConversationStarter {
            id: starter_id,
            character_id,
            name: "Opening".into(),
            ordinal: 0,
            messages: vec![StarterMessage {
                id: StarterMessageId::new(),
                role: StarterRole::Assistant,
                content: "You are awake.".into(),
            }],
            scene_id: Some(scene_id),
            prompt_id: Some(PromptDocumentId::new()),
            lorebooks: Selection::Explicit(vec![LorebookId::new()]),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let character = Character::new(
            character_id,
            CharacterProfile {
                name: "Graph Ada".into(),
                nickname: Some("Ada".into()),
                description: Some("A complete graph fixture".into()),
                definition: None,
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            CharacterDefaults {
                default_scene_id: Some(scene_id),
                default_starter_id: Some(starter_id),
                ..CharacterDefaults::default()
            },
            CharacterPresentationV1::default(),
            None,
            CharacterMedia {
                links: vec![CharacterMediaLink {
                    asset_id: media_asset,
                    slot: CharacterMediaSlot::AvatarOriginal,
                    ordinal: 0,
                }],
            },
            TimestampMillis::new(1),
        )
        .expect("character");
        (
            CreateCharacterPlan {
                character,
                scenes: vec![scene],
                variants: vec![variant],
                starters: vec![starter],
            },
            media_asset,
            scene_id,
            starter_id,
        )
    }

    #[test]
    fn detached_media_is_queued_atomically_and_stale_writes_leave_it_attached() {
        let database = Database::open_in_memory().expect("database");
        let (plan, asset, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        assert!(
            CharacterRepository::update_media(
                &database,
                before.character.id,
                Revision::new(99),
                CharacterMedia::default(),
                TimestampMillis::new(2),
            )
            .is_err()
        );
        let count = |database: &Database| -> i64 {
            database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT count(*) FROM media_gc_candidates WHERE asset_id=?1",
                    [asset.to_string()],
                    |row| row.get(0),
                )
                .expect("candidates")
        };
        assert_eq!(count(&database), 0);
        database.connection().expect("connection").execute_batch(
            "CREATE TEMP TRIGGER fail_media_bump BEFORE UPDATE OF revision ON characters BEGIN SELECT RAISE(ABORT,'fault'); END;",
        ).expect("fault");
        assert!(
            CharacterRepository::update_media(
                &database,
                before.character.id,
                before.character.revision,
                CharacterMedia::default(),
                TimestampMillis::new(2),
            )
            .is_err()
        );
        assert_eq!(count(&database), 0);
        assert_eq!(
            CharacterRepository::get(&database, before.character.id)
                .expect("get")
                .expect("exists"),
            before
        );
        database
            .connection()
            .expect("connection")
            .execute_batch("DROP TRIGGER fail_media_bump")
            .expect("clear fault");
        CharacterRepository::update_media(
            &database,
            before.character.id,
            before.character.revision,
            CharacterMedia::default(),
            TimestampMillis::new(2),
        )
        .expect("detach");
        assert_eq!(count(&database), 1);
    }

    #[test]
    fn duplicate_preserves_archived_bindings_and_scheduled_notes_atomically() {
        use lettuce_companions::CompanionScheduledNoteRepository;
        use lettuce_context::{CharacterLorebookBindingRepository, LorebookRepository};
        let database = Database::open_in_memory().expect("database");
        let source = CharacterId::new();
        CharacterRepository::create(&database, companion_plan(source)).expect("companion");
        let book = LorebookRepository::create(
            &database,
            lettuce_context::LorebookMetadataDraft {
                name: "Archived world".into(),
                detection_policy: lettuce_context::DetectionPolicy::RecentMessageWindow,
                icon_asset_id: None,
                behavior_version: lettuce_context::LorebookBehaviorVersion::LegacyV1,
            },
            vec![],
            TimestampMillis::new(8),
        )
        .expect("book");
        CharacterLorebookBindingRepository::bind_character_lorebook(
            &database,
            source,
            Revision::INITIAL,
            lettuce_context::LorebookBindingCreate {
                lorebook_id: book.book.id,
                target: lettuce_context::BindingInsertionTarget::Append,
            },
            TimestampMillis::new(9),
        )
        .expect("bind");
        LorebookRepository::archive(
            &database,
            book.book.id,
            book.book.revision,
            TimestampMillis::new(10),
        )
        .expect("archive");
        let id = uuid::Uuid::new_v4();
        database.connection().expect("connection").execute(
            "INSERT INTO companion_scheduled_notes(id,character_id,label,content,available_at,expires_at,recurrence,recurrence_window_ms,enabled,created_at,updated_at) VALUES (?1,?2,'Birthday','Remember this',100,NULL,'yearly',NULL,1,8,8)",
            params![id.to_string(),source.to_string()],
        ).expect("note");
        let destination = CharacterId::new();
        let request = ProfileDuplicateRequest {
            source_character_id: source,
            destination_character_id: destination,
            destination_name: Some("Ada (Copy)".into()),
            now: TimestampMillis::new(11),
        };
        ProfileDuplicateRepository::duplicate_character(&database, request.clone())
            .expect("duplicate");
        let bindings =
            CharacterLorebookBindingRepository::list_character_bindings(&database, destination)
                .expect("bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].lorebook_id, book.book.id);
        let notes = database.list_scheduled_notes(destination).expect("notes");
        assert_eq!(notes.len(), 1);
        assert_ne!(notes[0].id, id);
        assert_eq!(notes[0].available_at, TimestampMillis::new(100));
        let failed_destination = CharacterId::new();
        database.connection().expect("connection").execute_batch(
            "CREATE TEMP TRIGGER fail_duplicate_note BEFORE INSERT ON companion_scheduled_notes BEGIN SELECT RAISE(ABORT,'fault'); END;",
        ).expect("fault");
        assert!(
            ProfileDuplicateRepository::duplicate_character(
                &database,
                ProfileDuplicateRequest {
                    destination_character_id: failed_destination,
                    ..request
                }
            )
            .is_err()
        );
        assert!(
            CharacterRepository::get(&database, failed_destination)
                .expect("get")
                .is_none()
        );
    }

    fn sync_characters(from: &Database, to: &Database, at: i64) {
        use lettuce_sync::{IncomingBatchState, IncomingChangeRepository, LocalChangeJournal};
        from.journal_current_state(TimestampMillis::new(at))
            .expect("source scan");
        to.journal_current_state(TimestampMillis::new(at))
            .expect("target scan");
        let batch = from
            .outbound_changes(
                &to.local_frontier().expect("frontier"),
                lettuce_sync::MAX_OUTBOUND_CHANGES,
                lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
            )
            .expect("outbound");
        if batch.changes.is_empty() {
            return;
        }
        let id = lettuce_types::OperationId::new();
        to.stage_incoming_batch(
            lettuce_sync::SyncDeviceId::new(),
            id,
            &lettuce_sync::canonical_batch_hash(&batch.changes),
            &batch.changes,
            TimestampMillis::new(at),
        )
        .expect("stage");
        assert_eq!(
            to.apply_incoming_batch(id, TimestampMillis::new(at))
                .expect("apply")
                .state,
            IncomingBatchState::Committed
        );
        let deferred: i64 = to
            .connection()
            .expect("target")
            .query_row("SELECT COUNT(*) FROM sync_deferred_changes", [], |row| {
                row.get(0)
            })
            .expect("deferred");
        if deferred > 0 {
            let source = from.connection().expect("source");
            let target = to.connection().expect("target");
            for table in ["media_blobs", "media_assets"] {
                let mut statement = source
                    .prepare(&format!("SELECT * FROM {table}"))
                    .expect("select media");
                let columns = statement.column_count();
                let rows = statement
                    .query_map([], |row| {
                        (0..columns)
                            .map(|index| row.get::<_, rusqlite::types::Value>(index))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .expect("query media")
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .expect("media rows");
                let placeholders = (1..=columns)
                    .map(|index| format!("?{index}"))
                    .collect::<Vec<_>>()
                    .join(",");
                for row in rows {
                    target
                        .execute(
                            &format!("INSERT OR IGNORE INTO {table} VALUES ({placeholders})"),
                            rusqlite::params_from_iter(row),
                        )
                        .expect("copy media");
                }
            }
            drop((source, target));
            lettuce_sync::MediaSyncRepository::retry_deferred_changes(
                to,
                TimestampMillis::new(at + 1),
            )
            .expect("retry after media");
        }
    }

    #[test]
    fn characters_converge_through_state_sync_with_media_and_companion_souls() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let (plan, _, _, _) = graph_fixture(&a);
        a.connection()
            .expect("a")
            .execute(
                "UPDATE media_assets SET provenance_json=?1",
                [
                    serde_json::to_string(&lettuce_media::AssetProvenanceV1::default())
                        .expect("provenance"),
                ],
            )
            .expect("valid provenance");
        let created = CharacterRepository::create(&a, plan).expect("create graph");
        let companion_id = CharacterId::new();
        CharacterRepository::create(&a, companion_plan(companion_id)).expect("companion");

        sync_characters(&a, &b, 100);
        assert_eq!(
            CharacterRepository::get(&b, created.character.id).expect("b graph"),
            Some(created.clone())
        );
        assert_eq!(
            CharacterRepository::get(&b, companion_id).expect("b companion"),
            CharacterRepository::get(&a, companion_id).expect("a companion")
        );
        assert_eq!(soul_rows(&b, companion_id, None), 0);

        let renamed = CharacterRepository::revise_profile(
            &b,
            created.character.id,
            created.character.revision,
            CharacterProfile {
                name: "Renamed on b".into(),
                ..created.character.profile.clone()
            },
            TimestampMillis::new(200),
        )
        .expect("rename on b");
        sync_characters(&b, &a, 300);
        let on_a = CharacterRepository::get(&a, created.character.id)
            .expect("a graph")
            .expect("present");
        assert_eq!(on_a.character, renamed);
        assert_eq!(on_a.scenes, created.scenes);
        assert_eq!(on_a.starters, created.starters);
        {
            use lettuce_sync::LocalChangeJournal;
            assert_eq!(
                a.journal_current_state(TimestampMillis::new(400))
                    .expect("a"),
                0
            );
            assert_eq!(
                b.journal_current_state(TimestampMillis::new(400))
                    .expect("b"),
                0
            );
        }
    }

    #[test]
    fn characters_wait_for_their_media_to_be_ready_before_they_are_journaled() {
        for settled in ["ready", "missing"] {
            use lettuce_sync::LocalChangeJournal;
            let a = Database::open_in_memory().expect("a");
            let (plan, _, _, _) = graph_fixture(&a);
            let connection = a.connection().expect("a");
            connection
                .execute(
                    "UPDATE media_assets SET provenance_json=?1",
                    [
                        serde_json::to_string(&lettuce_media::AssetProvenanceV1::default())
                            .expect("provenance"),
                    ],
                )
                .expect("valid provenance");
            drop(connection);
            let created = CharacterRepository::create(&a, plan).expect("create graph");
            a.connection()
                .expect("a")
                .execute("UPDATE media_blobs SET state='staged'", [])
                .expect("staged blobs");
            a.journal_current_state(TimestampMillis::new(10))
                .expect("scan while staged");
            let character_changes = |database: &Database| -> i64 {
                database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT COUNT(*) FROM sync_changes WHERE entity_kind='character' AND entity_id=?1",
                    [created.character.id.to_string()],
                    |row| row.get(0),
                )
                .expect("count")
            };
            assert_eq!(character_changes(&a), 0);
            a.connection()
                .expect("a")
                .execute("UPDATE media_blobs SET state=?1", [settled])
                .expect("settled blobs");
            a.journal_current_state(TimestampMillis::new(20))
                .expect("scan when settled");
            assert_eq!(character_changes(&a), 1);
        }
    }

    #[test]
    fn provider_voice_preference_round_trips_and_enforces_exclusive_references() {
        use lettuce_speech::{AudioProvider, AudioProviderConfig, TtsConfigurationRepository};
        let database = Database::open_in_memory().expect("database");
        let provider = AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            label: "Local narrator".into(),
            api_key_ref: None,
            config: AudioProviderConfig::Kokoro { variant: None },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider");
        let mut plan = companion_plan(CharacterId::new());
        let preference = lettuce_characters::VoicePreference::Provider {
            provider_id: provider.id,
            voice_id: "af_heart".into(),
            model_id: Some("kokoro".into()),
            voice_name: Some("Heart".into()),
        };
        plan.character.defaults.voice = Some(preference.clone());
        let id = plan.character.id;
        CharacterRepository::create(&database, plan).expect("create");
        let loaded = CharacterRepository::get(&database, id)
            .expect("reload")
            .expect("character");
        assert_eq!(loaded.character.defaults.voice, Some(preference));
        let connection = database.connection().expect("connection");
        for sql in [
            "UPDATE characters SET voice_provider_voice_id=NULL",
            "UPDATE characters SET voice_provider_voice_id=' '",
            "UPDATE characters SET voice_legacy_locator='legacy'",
            "UPDATE characters SET voice_audio_provider_id='missing-provider'",
            "DELETE FROM audio_providers",
        ] {
            assert!(connection.execute(sql, []).is_err(), "allowed {sql}");
        }
        drop(connection);
        assert_eq!(
            database.delete_audio_provider(provider.id, provider.revision),
            Err(lettuce_speech::TtsConfigurationRepositoryError::InUse {
                characters: vec![lettuce_speech::AudioProviderCharacterReference {
                    id,
                    name: "Companion Ada".into()
                }]
            })
        );
        use lettuce_transfer::{ProviderBackupRestoreWriter, ProviderBackupSource};
        let graph = database.read_provider_backup_graph().expect("backup graph");
        let restored = Database::open_in_memory().expect("restore database");
        restored
            .restore_provider_backup_graph(&graph, &[])
            .expect("restore");
        assert_eq!(
            CharacterRepository::get(&restored, id)
                .expect("restored character")
                .expect("character")
                .character
                .defaults
                .voice,
            loaded.character.defaults.voice
        );
    }

    #[test]
    fn deleting_a_voice_provider_leaves_no_character_with_a_missing_voice() {
        use lettuce_speech::{
            AudioProvider, AudioProviderConfig, TtsConfigurationRepository, UserVoice,
        };
        use lettuce_transfer::{ProviderBackupRestoreWriter, ProviderBackupSource};
        let database = Database::open_in_memory().expect("database");
        let provider = AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            label: "Local narrator".into(),
            api_key_ref: None,
            config: AudioProviderConfig::Kokoro { variant: None },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        database
            .upsert_audio_provider(provider.clone(), None)
            .expect("provider");
        let voice = UserVoice {
            id: lettuce_types::VoiceProfileId::new(),
            provider_id: provider.id,
            name: "Heart".into(),
            model_id: "kokoro".into(),
            voice_id: "af_heart".into(),
            prompt: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        database
            .upsert_user_voice(voice.clone(), None)
            .expect("voice");
        let preference = lettuce_characters::VoicePreference::VoiceProfile(voice.id);
        let mut plan = companion_plan(CharacterId::new());
        plan.character.defaults.voice = Some(preference.clone());
        let id = plan.character.id;
        CharacterRepository::create(&database, plan).expect("create");
        let backed_up_voice = |database: &Database| {
            let graph = database.read_provider_backup_graph().expect("backup graph");
            let restored = Database::open_in_memory().expect("restore database");
            restored
                .restore_provider_backup_graph(&graph, &[])
                .expect("restore");
            CharacterRepository::get(&restored, id)
                .expect("restored character")
                .expect("character")
                .character
                .defaults
                .voice
        };
        assert_eq!(backed_up_voice(&database), Some(preference));
        let stale = database.read_provider_backup_graph().expect("backup graph");
        database
            .delete_audio_provider(provider.id, provider.revision)
            .expect("provider delete");
        assert_eq!(
            CharacterRepository::get(&database, id)
                .expect("character")
                .expect("present")
                .character
                .defaults
                .voice,
            None
        );
        assert_eq!(backed_up_voice(&database), None);

        let older = Database::open_in_memory().expect("older database");
        older
            .restore_provider_backup_graph(&stale, &[])
            .expect("older state");
        older
            .connection()
            .expect("connection")
            .execute("DELETE FROM audio_providers", [])
            .expect("provider removed without its references");
        assert_eq!(backed_up_voice(&older), None);
    }

    #[test]
    fn character_create_and_get_round_trip() {
        let database = Database::open_in_memory().expect("database");
        let character = Character::new(
            CharacterId::new(),
            CharacterProfile {
                name: "Ada".into(),
                nickname: Some("A".into()),
                description: None,
                definition: None,
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            CharacterDefaults::default(),
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        let details = CharacterRepository::create(
            &database,
            CreateCharacterPlan {
                character: character.clone(),
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create");
        assert_eq!(details.character, character);
        assert_eq!(
            CharacterRepository::get(&database, character.id).expect("get"),
            Some(details)
        );
    }

    #[test]
    fn complete_graph_round_trip_and_dependency_report_are_exact() {
        let database = Database::open_in_memory().expect("database");
        let (plan, media_asset, scene_id, starter_id) = graph_fixture(&database);
        let expected = plan.clone();
        let details = CharacterRepository::create(&database, plan).expect("create graph");
        assert_eq!(details.character.media.links[0].asset_id, media_asset);
        assert_eq!(details.scenes[0].assets.len(), 2);
        assert_eq!(details.variants[0].content, expected.variants[0].content);
        assert_eq!(details.starters[0].messages.len(), 1);
        assert_eq!(
            CharacterRepository::get(&database, details.character.id).expect("reload"),
            Some(details.clone())
        );
        let dependencies = CharacterDependencyReader::dependencies(&database, details.character.id)
            .expect("dependencies")
            .references;
        assert!(dependencies.contains(&DependencyReference::CharacterDefaultScene { scene_id }));
        assert!(
            dependencies.contains(&DependencyReference::CharacterDefaultStarter { starter_id })
        );
        assert!(dependencies.contains(&DependencyReference::Asset {
            asset_id: media_asset
        }));
        assert!(dependencies.iter().any(|reference| matches!(
            reference,
            DependencyReference::StarterScene { starter_id: id, scene_id: scene }
                if *id == starter_id && *scene == scene_id
        )));
    }

    #[test]
    fn starter_messages_round_trip_empty_content() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _, _) = graph_fixture(&database);
        plan.starters[0].messages[0].content.clear();
        let details = CharacterRepository::create(&database, plan).expect("create graph");
        assert_eq!(details.starters[0].messages[0].content, "");
        assert_eq!(
            CharacterRepository::get(&database, details.character.id)
                .expect("reload")
                .expect("character")
                .starters[0]
                .messages[0]
                .content,
            ""
        );
    }

    #[test]
    fn canonical_unicode_names_are_searchable_and_verified_on_read() {
        let database = Database::open_in_memory().expect("database");
        let character = Character::new(
            CharacterId::new(),
            CharacterProfile {
                name: "Äda Lovelace".into(),
                nickname: Some("Женя".into()),
                description: None,
                definition: None,
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            CharacterDefaults::default(),
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        CharacterRepository::create(
            &database,
            CreateCharacterPlan {
                character: character.clone(),
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create");
        let by_name = CharacterRepository::search(
            &database,
            CharacterSearch {
                text: "äDA".into(),
                include_archived: false,
                ..Default::default()
            },
            PageRequest::default(),
        )
        .expect("name search");
        assert_eq!(by_name.items[0].id, character.id);
        let by_nickname = CharacterRepository::search(
            &database,
            CharacterSearch {
                text: "ЖЕН".into(),
                include_archived: false,
                ..Default::default()
            },
            PageRequest::default(),
        )
        .expect("nickname search");
        assert_eq!(by_nickname.items[0].id, character.id);

        let connection = database.connection().expect("database lock");
        let normalized: (String, Option<String>) = connection
            .query_row(
                "SELECT normalized_name,normalized_nickname FROM characters WHERE id=?1",
                [character.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("normalized names");
        assert_eq!(normalized.0, character.profile.name.to_lowercase());
        let expected_nickname = character.profile.nickname.as_deref().map(str::to_lowercase);
        assert_eq!(normalized.1.as_deref(), expected_nickname.as_deref());
        connection
            .execute(
                "UPDATE characters SET normalized_name='corrupt' WHERE id=?1",
                [character.id.to_string()],
            )
            .expect("corrupt normalized name");
        drop(connection);
        assert!(matches!(
            CharacterRepository::get(&database, character.id),
            Err(RepositoryError::Invalid(_))
        ));
    }

    #[test]
    fn aggregate_read_transaction_keeps_a_two_handle_snapshot() {
        let path =
            std::env::temp_dir().join(format!("lettuce-character-snapshot-{}.db", AssetId::new()));
        let setup = Database::open(&path).expect("database");
        let (plan, _, _, starter_id) = graph_fixture(&setup);
        let details = CharacterRepository::create(&setup, plan).expect("create graph");
        let character_id = details.character.id;
        let old_name = details.starters[0].name.clone();
        drop(setup);

        let reader = Database::open(&path).expect("reader");
        let writer = Database::open(&path).expect("writer");
        let mut reader_connection = reader.connection().expect("reader lock");
        let tx = reader_connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .expect("read transaction");
        tx.query_row(
            "SELECT revision FROM characters WHERE id=?1",
            [character_id.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .expect("establish snapshot");
        let writer_connection = writer.connection().expect("writer lock");
        writer_connection
            .execute(
                "UPDATE conversation_starters SET name='Changed' WHERE character_id=?1 AND id=?2",
                params![character_id.to_string(), starter_id.to_string()],
            )
            .expect("write after snapshot");
        drop(writer_connection);

        let snapshot = load_details(&tx, character_id)
            .expect("read snapshot")
            .expect("character");
        assert_eq!(snapshot.starters[0].name, old_name);
        tx.commit().expect("commit read transaction");
        drop(reader_connection);
        let latest = CharacterRepository::get(&reader, character_id)
            .expect("latest read")
            .expect("latest character");
        assert_eq!(latest.starters[0].name, "Changed");
        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn selected_variant_foreign_key_includes_scene_identity() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, first_scene_id, _) = graph_fixture(&database);
        let second_scene_id = SceneId::new();
        let second_variant_id = SceneVariantId::new();
        let character_id = plan.character.id;
        plan.scenes.push(Scene {
            id: second_scene_id,
            owner: SceneOwner::Character(character_id),
            status: LifecycleStatus::Active,
            ordinal: 1,
            content: SceneDocumentV1::new(Vec::new()).expect("scene document"),
            direction: None,
            selected_variant_id: None,
            assets: Vec::new(),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        });
        plan.variants.push(SceneVariant {
            id: second_variant_id,
            scene_id: second_scene_id,
            ordinal: 0,
            content: SceneDocumentV1::new(Vec::new()).expect("variant document"),
            direction: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        });
        CharacterRepository::create(&database, plan).expect("create graph");
        let connection = database.connection().expect("database lock");
        let error = connection
            .execute(
                "UPDATE scenes SET selected_variant_id=?3 WHERE character_id=?1 AND id=?2",
                params![
                    character_id.to_string(),
                    first_scene_id.to_string(),
                    second_variant_id.to_string()
                ],
            )
            .expect_err("cross-scene selected variant must fail");
        assert!(matches!(error, rusqlite::Error::SqliteFailure(_, _)));
        drop(connection);
        assert!(
            CharacterRepository::get(&database, character_id)
                .expect("reload")
                .is_some()
        );
    }

    #[test]
    fn starter_scene_can_be_cleared_and_media_detach_compacts_design_order() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _scene_id, starter_id) = graph_fixture(&database);
        let design_a = image_asset(&database, 4);
        let design_b = image_asset(&database, 5);
        plan.character.media = CharacterMedia {
            links: vec![
                CharacterMediaLink {
                    asset_id: design_a,
                    slot: CharacterMediaSlot::DesignReference,
                    ordinal: 0,
                },
                CharacterMediaLink {
                    asset_id: design_b,
                    slot: CharacterMediaSlot::DesignReference,
                    ordinal: 1,
                },
            ],
        };
        let details = CharacterRepository::create(&database, plan).expect("create graph");
        StarterRepository::change_scene(
            &database,
            details.character.id,
            details.character.revision,
            starter_id,
            None,
            TimestampMillis::new(2),
        )
        .expect("clear starter scene");
        let after_scene = CharacterRepository::get(&database, details.character.id)
            .expect("get")
            .expect("character");
        assert_eq!(after_scene.starters[0].scene_id, None);
        let after_detach = CharacterRepository::detach_media(
            &database,
            details.character.id,
            after_scene.character.revision,
            design_a,
            CharacterMediaSlot::DesignReference,
            TimestampMillis::new(3),
        )
        .expect("detach");
        assert_eq!(after_detach.media.links[0].asset_id, design_b);
        assert_eq!(after_detach.media.links[0].ordinal, 0);
        assert_eq!(after_detach.revision, Revision::new(3));
    }

    #[test]
    fn duplication_remaps_owned_graph_ids_and_shares_external_assets() {
        let database = Database::open_in_memory().expect("database");
        let (plan, media_asset, _, _) = graph_fixture(&database);
        let source = CharacterRepository::create(&database, plan).expect("source");
        let request = ProfileDuplicateRequest {
            source_character_id: source.character.id,
            destination_character_id: CharacterId::new(),
            destination_name: Some("Copied Ada".into()),
            now: TimestampMillis::new(10),
        };
        let result = ProfileDuplicateRepository::duplicate_character(&database, request.clone())
            .expect("duplicate");
        result.validate_for(&request).expect("valid remaps");
        let copy = CharacterRepository::get(&database, result.character_id)
            .expect("copy get")
            .expect("copy");
        assert_eq!(copy.character.profile.name, "Copied Ada");
        assert_eq!(copy.character.media.links[0].asset_id, media_asset);
        assert_ne!(copy.scenes[0].id, source.scenes[0].id);
        assert_ne!(copy.variants[0].id, source.variants[0].id);
        assert_eq!(copy.character.revision, Revision::INITIAL);
        assert_eq!(copy.scenes[0].revision, Revision::INITIAL);
        assert_eq!(copy.starters[0].revision, Revision::INITIAL);
    }

    #[test]
    fn invalid_inline_asset_replacement_and_corrupt_rows_roll_back_strictly() {
        let database = Database::open_in_memory().expect("database");
        let (plan, _, scene_id, _) = graph_fixture(&database);
        let details = CharacterRepository::create(&database, plan).expect("create");
        let original_revision = details.character.revision;
        let original_assets = details.scenes[0].assets.clone();
        assert!(matches!(
            SceneRepository::replace_scene_assets(
                &database,
                details.character.id,
                original_revision,
                scene_id,
                vec![original_assets[0].clone()],
                TimestampMillis::new(2),
            ),
            Err(RepositoryError::Invalid(_))
        ));
        let unchanged = CharacterRepository::get(&database, details.character.id)
            .expect("get")
            .expect("character");
        assert_eq!(unchanged.character.revision, original_revision);
        assert_eq!(unchanged.scenes[0].assets, original_assets);

        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "UPDATE characters SET profile_json='not-json' WHERE id=?1",
                [details.character.id.to_string()],
            )
            .expect("corrupt row");
        drop(connection);
        assert!(matches!(
            CharacterRepository::get(&database, details.character.id),
            Err(RepositoryError::Invalid(_))
        ));
    }

    #[test]
    fn model_profile_delete_clears_character_default_and_advances_revision() {
        let database = Database::open_in_memory().expect("database");
        let provider_id = lettuce_types::ProviderAccountId::new();
        let model_id = lettuce_types::ModelProfileId::new();
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "INSERT INTO provider_accounts (id,provider_kind,protocol,label,endpoint,enabled,streaming_enabled,allow_invalid_tls,api_key_secret_ref,secret_owner_id,secret_headers_json,config_json,revision,created_at,updated_at) VALUES (?1,'test','open_ai_compatible','Test',NULL,1,1,0,NULL,?2,'[]','{\"format_version\":1,\"value\":{\"kind\":\"standard\"}}',1,1,1)",
                rusqlite::params![provider_id.to_string(), lettuce_settings::SecretOwnerId::new().as_uuid().to_string()],
            )
            .expect("provider");
        connection
            .execute(
                "INSERT INTO model_profiles (id,provider_account_id,external_model_id,display_name,kind,config_json,revision,created_at,updated_at) VALUES (?1,?2,'test-model','Test Model','chat','{\"format_version\":1,\"value\":{\"chat_parameters\":{},\"capabilities\":{\"format_version\":1,\"evidence\":{\"source\":\"unspecified\",\"source_version\":0,\"observed_at\":0},\"input_modalities\":{\"text\":\"unknown\",\"image\":\"unknown\",\"audio\":\"unknown\"},\"output_modalities\":{\"text\":\"unknown\",\"image\":\"unknown\",\"audio\":\"unknown\"},\"streaming\":\"unknown\",\"tools\":\"unknown\",\"structured_output\":\"unknown\",\"reasoning\":\"unknown\",\"prompt_cache\":\"unknown\",\"context_length\":null,\"max_visible_output_tokens\":null,\"max_total_completion_tokens\":null,\"parameter_support\":{\"temperature\":\"unknown\",\"top_p\":\"unknown\",\"top_k\":\"unknown\",\"frequency_penalty\":\"unknown\",\"presence_penalty\":\"unknown\",\"repetition_penalty\":\"unknown\"}}}}',1,1,1)",
                params![model_id.to_string(), provider_id.to_string()],
            )
            .expect("model");
        drop(connection);
        let mut character = graph_fixture(&database).0.character;
        character.id = CharacterId::new();
        character.defaults = CharacterDefaults {
            model_profile_id: Some(model_id),
            ..CharacterDefaults::default()
        };
        character.media = CharacterMedia::default();
        let created = CharacterRepository::create(
            &database,
            CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("character");
        ModelProfileRepository::delete_and_clear_default(&database, model_id).expect("delete");
        let changed = CharacterRepository::get(&database, created.character.id)
            .expect("read")
            .expect("exists");
        assert_eq!(changed.character.defaults.model_profile_id, None);
        assert_eq!(
            changed.character.revision,
            created.character.revision.next().expect("revision")
        );
    }

    #[test]
    fn description_search_is_paged_and_cursor_scoped() {
        let database = Database::open_in_memory().expect("database");
        for name in ["First", "Second"] {
            let mut plan = graph_fixture(&database).0;
            plan.character.id = CharacterId::new();
            plan.character.profile.name = name.into();
            plan.character.profile.description = Some("Hidden SÄILOR 100%".into());
            plan.scenes.clear();
            plan.variants.clear();
            plan.starters.clear();
            plan.character.defaults = CharacterDefaults::default();
            plan.character.media = CharacterMedia::default();
            CharacterRepository::create(&database, plan).expect("create");
        }
        let search = CharacterSearch {
            text: "säilor 100%".into(),
            search_description: true,
            ..Default::default()
        };
        let first = CharacterRepository::search(
            &database,
            search.clone(),
            PageRequest {
                cursor: None,
                limit: PageLimit::new(1),
            },
        )
        .expect("search");
        assert_eq!(first.items.len(), 1);
        let cursor = first.next_cursor.expect("next");
        let second = CharacterRepository::search(
            &database,
            search.clone(),
            PageRequest {
                cursor: Some(cursor.clone()),
                limit: PageLimit::new(1),
            },
        )
        .expect("next page");
        assert_eq!(second.items.len(), 1);
        assert_ne!(first.items[0].id, second.items[0].id);
        assert!(second.next_cursor.is_none());
        assert!(
            CharacterRepository::search(
                &database,
                CharacterSearch {
                    search_description: false,
                    ..search.clone()
                },
                PageRequest {
                    cursor: Some(cursor),
                    limit: PageLimit::new(1)
                }
            )
            .is_err()
        );
        assert!(
            CharacterRepository::search(
                &database,
                CharacterSearch {
                    search_description: false,
                    ..search
                },
                PageRequest::default()
            )
            .expect("names only")
            .items
            .is_empty()
        );
    }

    #[test]
    fn list_and_search_use_keyset_pages_without_archived_records() {
        let database = Database::open_in_memory().expect("database");
        let mut ids = Vec::new();
        for name in ["Alpha", "Alpine", "Beta"] {
            let mut plan = graph_fixture(&database).0;
            plan.character.id = CharacterId::new();
            plan.character.profile.name = name.into();
            plan.scenes.clear();
            plan.variants.clear();
            plan.starters.clear();
            plan.character.defaults = CharacterDefaults::default();
            plan.character.media = CharacterMedia::default();
            ids.push(
                CharacterRepository::create(&database, plan)
                    .expect("create")
                    .character
                    .id,
            );
        }
        let first = CharacterRepository::search(
            &database,
            lettuce_characters::CharacterSearch {
                include_archived: false,
                search_nickname: false,
                ..Default::default()
            },
            PageRequest {
                cursor: None,
                limit: PageLimit::new(2),
            },
        )
        .expect("first page");
        assert_eq!(first.items.len(), 2);
        let second = CharacterRepository::search(
            &database,
            lettuce_characters::CharacterSearch {
                include_archived: false,
                search_nickname: false,
                ..Default::default()
            },
            PageRequest {
                cursor: first.next_cursor,
                limit: PageLimit::new(2),
            },
        )
        .expect("second page");
        assert_eq!(second.items.len(), 1);
        let search = CharacterRepository::search(
            &database,
            CharacterSearch {
                text: "alp".into(),
                include_archived: false,
                ..Default::default()
            },
            PageRequest {
                cursor: None,
                limit: PageLimit::new(50),
            },
        )
        .expect("search");
        assert_eq!(search.items.len(), 2);
        CharacterRepository::archive(
            &database,
            ids[0],
            CharacterRepository::get(&database, ids[0])
                .expect("get")
                .expect("character")
                .character
                .revision,
            TimestampMillis::new(20),
        )
        .expect("archive");
        assert_eq!(
            CharacterRepository::search(
                &database,
                CharacterSearch {
                    text: "alp".into(),
                    include_archived: false,
                    ..Default::default()
                },
                PageRequest::default()
            )
            .expect("search active")
            .items
            .len(),
            1
        );
    }

    fn persistent_media(database: &Database) {
        database
            .connection()
            .expect("lock")
            .execute("UPDATE media_assets SET retention = 'persistent'", [])
            .expect("persistent media");
    }

    fn asset_and_blob(database: &Database, id: AssetId) -> (bool, bool) {
        let connection = database.connection().expect("lock");
        let asset: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id = ?1)",
                [id.to_string()],
                |row| row.get(0),
            )
            .expect("asset");
        let blob: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media_blobs WHERE content_hash IN (
                     SELECT content_hash FROM media_blobs WHERE id IN (
                         SELECT blob_id FROM media_assets WHERE id = ?1)))",
                [id.to_string()],
                |row| row.get(0),
            )
            .expect("blob");
        (asset, blob)
    }

    fn blob_hash(database: &Database, id: AssetId) -> String {
        database
            .connection()
            .expect("lock")
            .query_row(
                "SELECT b.content_hash FROM media_assets a JOIN media_blobs b ON b.id = a.blob_id WHERE a.id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .expect("hash")
    }

    /// Deleting a character removes its rules, lorebook links, scenes, chat
    /// templates, conversations, companion data and shared companion memory.
    /// Its media is collected once unused.
    #[test]
    fn purging_a_character_deletes_its_graph_and_only_the_media_nothing_else_uses() {
        use crate::purge::tests::{execute, remaining_rows};
        let database = Database::open_in_memory().expect("database");
        let (plan, avatar, _, _) = graph_fixture(&database);
        let scene_assets: Vec<AssetId> = plan.scenes[0]
            .assets
            .iter()
            .map(|link| link.asset_id)
            .collect();
        persistent_media(&database);
        let created = CharacterRepository::create(&database, plan).expect("create");
        let id = created.character.id.to_string();
        let json_referenced = scene_assets[0];
        let released_hashes = [
            blob_hash(&database, avatar),
            blob_hash(&database, scene_assets[1]),
        ];
        execute(
            &database,
            "INSERT INTO playground_history (id, origin, created_at, provider_kind, model_name, prompt, params_json, status)
             VALUES ('history-1', 'generated', 5, 'comfyui', 'model', 'prompt', ?1, 'succeeded')",
            &[&format!("{{\"format_version\":1,\"init_image\":\"{json_referenced}\"}}")],
        )
        .expect("playground history");

        let receipt = database
            .purge_character(created.character.id, TimestampMillis::new(10))
            .expect("purge");
        assert_eq!(receipt.characters, vec![created.character.id]);
        assert_eq!(receipt.media_candidates, 3);
        assert_eq!(remaining_rows(&database, "character_id", &id), Vec::new());
        assert_eq!(remaining_rows(&database, "id", &id), Vec::new());
        assert_eq!(
            CharacterRepository::get(&database, created.character.id).expect("get"),
            None
        );

        let mut released: Vec<String> = database
            .collect_media_garbage(TimestampMillis::new(11))
            .expect("collect")
            .into_iter()
            .map(|object| object.content_hash.as_str().to_owned())
            .collect();
        released.sort();
        let mut expected = released_hashes.to_vec();
        expected.sort();
        assert_eq!(released, expected);
        assert_eq!(asset_and_blob(&database, avatar), (false, false));
        assert_eq!(asset_and_blob(&database, scene_assets[1]), (false, false));
        assert_eq!(asset_and_blob(&database, json_referenced), (true, true));
        assert_eq!(
            database.collect_media_garbage(TimestampMillis::new(12)),
            Ok(Vec::new())
        );
        assert_eq!(
            database.media_object_retained(
                &lettuce_types::ContentHash::parse(released_hashes[0].clone()).expect("hash")
            ),
            Ok(false)
        );
        assert_eq!(
            database.media_object_retained(
                &lettuce_types::ContentHash::parse(blob_hash(&database, json_referenced))
                    .expect("hash")
            ),
            Ok(true)
        );
    }

    #[test]
    fn purging_a_character_keeps_the_media_a_duplicate_shares() {
        let database = Database::open_in_memory().expect("database");
        let (plan, avatar, _, _) = graph_fixture(&database);
        persistent_media(&database);
        let source = CharacterRepository::create(&database, plan).expect("source");
        let copy_id = CharacterId::new();
        ProfileDuplicateRepository::duplicate_character(
            &database,
            ProfileDuplicateRequest {
                source_character_id: source.character.id,
                destination_character_id: copy_id,
                destination_name: Some("Copied Ada".into()),
                now: TimestampMillis::new(10),
            },
        )
        .expect("duplicate");
        let copy = CharacterRepository::get(&database, copy_id)
            .expect("copy")
            .expect("present");
        database
            .purge_character(source.character.id, TimestampMillis::new(20))
            .expect("purge");
        assert_eq!(
            database.collect_media_garbage(TimestampMillis::new(21)),
            Ok(Vec::new())
        );
        assert_eq!(asset_and_blob(&database, avatar), (true, true));
        assert_eq!(
            CharacterRepository::get(&database, copy_id).expect("copy after"),
            Some(copy)
        );
    }

    #[test]
    fn a_purged_companion_is_purged_on_the_sync_peer_and_never_comes_back() {
        use crate::purge::tests::remaining_rows;
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let companion = CharacterId::new();
        CharacterRepository::create(&a, companion_plan(companion)).expect("companion");
        sync_characters(&a, &b, 100);
        assert_eq!(soul_rows(&b, companion, None), 0);
        // An install older than chat-owned Souls still holds the character-wide Soul; the purge takes it along.
        {
            let mut connection = b.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            crate::companion::soul_adapter::stage_retired_character_baseline_in(
                &transaction,
                companion,
                companion_plan(companion)
                    .character
                    .defaults
                    .companion_soul
                    .as_ref(),
                TimestampMillis::new(101),
            )
            .expect("retired character soul");
            transaction.commit().expect("commit");
        }
        assert_eq!(soul_rows(&b, companion, Some("")), 13);

        a.purge_character(companion, TimestampMillis::new(200))
            .expect("purge on a");
        assert_eq!(
            remaining_rows(&a, "character_id", &companion.to_string()),
            Vec::new()
        );
        sync_characters(&a, &b, 300);
        assert_eq!(CharacterRepository::get(&b, companion).expect("b"), None);
        assert_eq!(
            remaining_rows(&b, "character_id", &companion.to_string()),
            Vec::new()
        );
        assert_eq!(soul_rows(&b, companion, None), 0);
        assert!(
            remaining_rows(&b, "entity_id", &companion.to_string())
                .iter()
                .all(|(table, _)| table.starts_with("sync_")),
            "only the sync journal remembers the purged character"
        );
        sync_characters(&b, &a, 400);
        assert_eq!(CharacterRepository::get(&a, companion).expect("a"), None);
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(500))
                    .expect("rescan"),
                0
            );
        }
    }

    #[test]
    fn a_purge_the_offline_peer_missed_survives_a_journal_restart_on_both_devices() {
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let companion = CharacterId::new();
        CharacterRepository::create(&a, companion_plan(companion)).expect("companion");
        sync_characters(&a, &b, 100);
        sync_characters(&b, &a, 110);
        a.purge_character(companion, TimestampMillis::new(200))
            .expect("purge on a");
        a.journal_current_state(TimestampMillis::new(1_000))
            .expect("a journals the delete");
        let stamped: i64 = a
            .connection()
            .expect("connection")
            .query_row(
                "SELECT hlc_wall_time FROM sync_changes
                 WHERE entity_kind = 'character' AND operation = 'delete'",
                [],
                |row| row.get(0),
            )
            .expect("delete stamp");
        assert_eq!(stamped, 200, "the delete carries the time of the purge");
        for database in [&a, &b] {
            database
                .connection()
                .expect("connection")
                .execute(
                    "UPDATE sync_journal_format SET schema_fingerprint = ?1",
                    ["00".repeat(32)],
                )
                .expect("an update that changed payload schemas");
        }

        for (from, to, at) in [
            (&b, &a, 1_100),
            (&a, &b, 1_110),
            (&b, &a, 1_120),
            (&a, &b, 1_130),
        ] {
            sync_characters(from, to, at);
        }

        for database in [&a, &b] {
            assert_eq!(
                CharacterRepository::get(database, companion).expect("get"),
                None
            );
            assert_eq!(soul_rows(database, companion, None), 0);
            let notices = database.purge_notices().expect("notices");
            assert!(notices.is_empty(), "{notices:?}");
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(1_200))
                    .expect("rescan"),
                0
            );
        }
    }

    #[test]
    fn a_received_character_delete_keeps_a_character_edited_here_since() {
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let (plan, _, _, _) = graph_fixture(&a);
        a.connection()
            .expect("a")
            .execute(
                "UPDATE media_assets SET provenance_json=?1",
                [
                    serde_json::to_string(&lettuce_media::AssetProvenanceV1::default())
                        .expect("provenance"),
                ],
            )
            .expect("valid provenance");
        let created = CharacterRepository::create(&a, plan).expect("create");
        let id = created.character.id;
        sync_characters(&a, &b, 100);
        sync_characters(&b, &a, 110);
        a.purge_character(id, TimestampMillis::new(200))
            .expect("purge on a");
        let on_b = CharacterRepository::get(&b, id)
            .expect("b")
            .expect("present on b");
        let renamed = CharacterRepository::revise_profile(
            &b,
            id,
            on_b.character.revision,
            CharacterProfile {
                name: "Renamed on b".into(),
                ..on_b.character.profile.clone()
            },
            TimestampMillis::new(210),
        )
        .expect("rename on b");

        sync_characters(&a, &b, 300);
        assert_eq!(
            CharacterRepository::get(&b, id)
                .expect("b")
                .expect("kept on b")
                .character,
            renamed
        );
        let notices = b.purge_notices().expect("notices");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].entity, crate::PurgeNoticeEntity::Character);
        assert_eq!(
            notices[0].reason,
            crate::PurgeNoticeReason::KeptUnsentLocalChanges
        );
        sync_characters(&b, &a, 400);
        assert_eq!(
            CharacterRepository::get(&a, id)
                .expect("a")
                .expect("back on a")
                .character
                .profile
                .name,
            "Renamed on b"
        );
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(500))
                    .expect("rescan"),
                0
            );
        }
    }

    #[test]
    fn a_received_delete_that_keeps_failing_is_given_up_with_a_notice() {
        let database = Database::open_in_memory().expect("database");
        let character = CharacterId::new();
        CharacterRepository::create(&database, companion_plan(character)).expect("companion");
        let id = character.to_string();
        database
            .connection()
            .expect("lock")
            .execute(
                "INSERT INTO purge_queue (entity_kind, entity_id, change_id, queued_at)
                 VALUES ('character', ?1, ?2, 1)",
                [&id, &uuid::Uuid::new_v4().to_string()],
            )
            .expect("queue");
        database
            .connection()
            .expect("lock")
            .execute(
                "CREATE TRIGGER block_character_delete BEFORE DELETE ON characters
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
                [],
            )
            .expect("block");
        for attempt in 0..8 {
            assert_eq!(
                database.run_queued_purges(TimestampMillis::new(10 + attempt)),
                Ok(Vec::new())
            );
        }
        assert!(
            CharacterRepository::get(&database, character)
                .expect("get")
                .is_some()
        );
        let queued: i64 = database
            .connection()
            .expect("lock")
            .query_row("SELECT count(*) FROM purge_queue", [], |row| row.get(0))
            .expect("queue");
        assert_eq!(queued, 0);
        let notices = database.purge_notices().expect("notices");
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].reason,
            crate::PurgeNoticeReason::DroppedAfterFailures
        );
        assert!(
            database
                .dismiss_purge_notice(notices[0].id, TimestampMillis::new(30))
                .expect("dismiss")
        );
        assert!(database.purge_notices().expect("notices").is_empty());
    }

    #[test]
    fn two_devices_removing_the_same_character_from_a_group_agree_without_a_conflict() {
        use lettuce_characters::{CreateGroupPlan, GroupMember, GroupProfile, GroupRepository};
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let members: Vec<CharacterId> = (0..3).map(|_| CharacterId::new()).collect();
        for member in &members {
            CharacterRepository::create(&a, companion_plan(*member)).expect("member");
        }
        let group = GroupProfile::new(
            lettuce_types::GroupId::new(),
            "Cast".into(),
            members
                .iter()
                .enumerate()
                .map(|(ordinal, character_id)| GroupMember {
                    character_id: *character_id,
                    ordinal: u32::try_from(ordinal).expect("ordinal"),
                    muted: false,
                    model_profile_override: None,
                })
                .collect(),
            TimestampMillis::new(1),
        )
        .expect("group");
        let group_id = group.id;
        GroupRepository::create(
            &a,
            CreateGroupPlan {
                group,
                starting_scene: None,
            },
        )
        .expect("create group");
        sync_characters(&a, &b, 100);
        sync_characters(&b, &a, 110);
        let conflicts = |database: &Database| {
            database
                .unresolved_sync_conflict_count()
                .expect("conflicts")
        };
        let before = (conflicts(&a), conflicts(&b));

        a.purge_character(members[1], TimestampMillis::new(200))
            .expect("purge on a");
        b.purge_character(members[1], TimestampMillis::new(300))
            .expect("purge on b");
        sync_characters(&a, &b, 400);
        sync_characters(&b, &a, 410);
        sync_characters(&a, &b, 420);
        let on_a = GroupRepository::get(&a, group_id)
            .expect("a")
            .expect("group on a");
        let on_b = GroupRepository::get(&b, group_id)
            .expect("b")
            .expect("group on b");
        assert_eq!(on_a, on_b);
        assert_eq!(
            on_a.group
                .members
                .iter()
                .map(|member| (member.character_id, member.ordinal))
                .collect::<Vec<_>>(),
            vec![(members[0], 0), (members[2], 1)]
        );
        assert_eq!((conflicts(&a), conflicts(&b)), before);
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(500))
                    .expect("rescan"),
                0
            );
        }
    }
    #[test]
    fn library_purges_sync_and_character_apply_emits_once() {
        use lettuce_characters::{CreateGroupPlan, GroupMember, GroupProfile, GroupRepository};
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let first = CharacterId::new();
        let second = CharacterId::new();
        CharacterRepository::create(&a, companion_plan(first)).expect("first");
        CharacterRepository::create(&a, companion_plan(second)).expect("second");
        let persona = lettuce_types::PersonaId::new();
        a.connection().expect("lock").execute("INSERT INTO personas (id,status,title,normalized_title,description,revision,created_at,updated_at) VALUES (?1,'active','Persona','persona','Description',1,1,1)", [persona.to_string()]).expect("persona");
        let mut group = GroupProfile::new(
            lettuce_types::GroupId::new(),
            "Cast".into(),
            vec![
                GroupMember {
                    character_id: first,
                    ordinal: 0,
                    muted: false,
                    model_profile_override: None,
                },
                GroupMember {
                    character_id: second,
                    ordinal: 1,
                    muted: false,
                    model_profile_override: None,
                },
            ],
            TimestampMillis::new(1),
        )
        .expect("group");
        group.persona = lettuce_characters::Selection::Explicit(persona);
        let id = group.id;
        GroupRepository::create(
            &a,
            CreateGroupPlan {
                group,
                starting_scene: None,
            },
        )
        .expect("create group");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = events.clone();
        b.on_library_change(move |kind, id| {
            capture.lock().expect("events").push((kind, id.to_owned()))
        });
        sync_characters(&a, &b, 100);
        assert_eq!(
            events
                .lock()
                .expect("events")
                .iter()
                .filter(
                    |(kind, id)| *kind == crate::LibraryKind::Character && *id == first.to_string()
                )
                .count(),
            1
        );
        sync_characters(&b, &a, 110);
        a.purge_library_operation(
            crate::LibraryKind::Persona,
            &persona.to_string(),
            Revision::INITIAL,
            "persona",
            "persona-digest",
            TimestampMillis::new(200),
        )
        .expect("persona purge");
        sync_characters(&a, &b, 210);
        assert!(
            lettuce_characters::PersonaRepository::get(&b, persona)
                .expect("persona")
                .is_none()
        );
        assert_eq!(
            GroupRepository::get(&b, id)
                .expect("group")
                .expect("exists")
                .group
                .persona,
            lettuce_characters::Selection::Inherit
        );
        a.purge_library_operation(
            crate::LibraryKind::Group,
            &id.to_string(),
            Revision::new(2),
            "group",
            "group-digest",
            TimestampMillis::new(300),
        )
        .expect("group purge");
        sync_characters(&a, &b, 310);
        assert!(GroupRepository::get(&b, id).expect("group").is_none());
        assert!(
            CharacterRepository::get(&b, first)
                .expect("character")
                .is_some()
        );
    }

    #[test]
    fn duplicate_and_operation_receipt_roll_back_and_replay_together() {
        let database = Database::open_in_memory().expect("database");
        let source = CharacterId::new();
        CharacterRepository::create(&database, companion_plan(source)).expect("source");
        let destination = CharacterId::new();
        database.connection().expect("lock").execute_batch("CREATE TEMP TRIGGER fail_duplicate_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'late failure'); END;").expect("fault");
        let apply = |digest: &str| {
            database.commit_api_operation::<String, crate::ApiOperationError>(
                "character_duplicate",
                "duplicate",
                digest,
                TimestampMillis::new(20),
                |scope| {
                    scope
                        .duplicate_character(ProfileDuplicateRequest {
                            source_character_id: source,
                            destination_character_id: destination,
                            destination_name: Some("Copy".into()),
                            now: TimestampMillis::new(20),
                        })
                        .map(|result| result.character_id.to_string())
                        .map_err(|error| { tracing::warn!(%error, "duplicate and operation receipt roll back and replay together failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
        };
        assert!(matches!(
            apply("digest"),
            Err(crate::ApiOperationError::Storage { .. })
        ));
        assert!(
            CharacterRepository::get(&database, destination)
                .expect("copy")
                .is_none()
        );
        assert!(
            database
                .lookup_api_operation("character_duplicate", "duplicate")
                .expect("receipt")
                .is_none()
        );
        database
            .connection()
            .expect("lock")
            .execute_batch("DROP TRIGGER fail_duplicate_receipt;")
            .expect("clear fault");
        assert_eq!(apply("digest").expect("duplicate"), destination.to_string());
        assert_eq!(apply("digest").expect("replay"), destination.to_string());
        assert_eq!(apply("different"), Err(crate::ApiOperationError::Conflict));
    }
    #[test]
    fn adding_scene_rejects_an_existing_link_identity() {
        let database = Database::open_in_memory().expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan.clone()).expect("create");
        let mut scene = plan.scenes[0].clone();
        scene.id = SceneId::new();
        scene.ordinal = 1;
        scene.selected_variant_id = None;
        scene.assets.truncate(1);
        assert_eq!(
            SceneRepository::add_scene(
                &database,
                plan.character.id,
                Revision::INITIAL,
                scene,
                TimestampMillis::new(10)
            ),
            Err(RepositoryError::AlreadyExists)
        );
        assert_eq!(
            CharacterRepository::get(&database, plan.character.id).expect("get"),
            Some(before)
        );
    }

    #[test]
    fn character_save_moves_scene_asset_link_to_an_earlier_scene() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _, _) = graph_fixture(&database);
        plan.variants.clear();
        plan.scenes[0].selected_variant_id = None;
        let moved = plan.scenes[0].assets.pop().expect("second link");
        let mut second = plan.scenes[0].clone();
        second.id = SceneId::new();
        second.ordinal = 1;
        second.content = SceneDocumentV1::new(vec![ScenePart::InlineAsset { link_id: moved.id }])
            .expect("content");
        second.assets = vec![SceneAssetLink {
            ordinal: 0,
            ..moved.clone()
        }];
        plan.scenes.push(second);
        CharacterRepository::create(&database, plan.clone()).expect("create");
        plan.scenes[1].assets.clear();
        plan.scenes[1].content = SceneDocumentV1::new(vec![ScenePart::Text {
            text: "Second scene".into(),
        }])
        .expect("content");
        plan.scenes[0].content = SceneDocumentV1::new(vec![
            ScenePart::InlineAsset {
                link_id: plan.scenes[0].assets[0].id,
            },
            ScenePart::InlineAsset { link_id: moved.id },
        ])
        .expect("content");
        plan.scenes[0].assets.push(moved);
        let saved = database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", "move-link", "move-link", TimestampMillis::new(10), |scope| scope.save_character(plan.clone(), Some(Revision::INITIAL), TimestampMillis::new(10)).map_err(|error| { tracing::warn!(%error, "character save moves scene asset link to an earlier scene failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("move link");
        assert_eq!(saved.scenes[0].assets, plan.scenes[0].assets);
        assert!(saved.scenes[1].assets.is_empty());
        assert_eq!(
            CharacterRepository::get(&database, plan.character.id).expect("get"),
            Some(saved)
        );
    }

    #[test]
    fn character_save_swaps_scene_asset_ordinals() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _, _) = graph_fixture(&database);
        CharacterRepository::create(&database, plan.clone()).expect("create");
        plan.scenes[0].assets[0].ordinal = 1;
        plan.scenes[0].assets[1].ordinal = 0;
        plan.scenes[0].assets.sort_by_key(|link| link.ordinal);
        let saved = database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", "swap-links", "swap-links", TimestampMillis::new(10), |scope| scope.save_character(plan.clone(), Some(Revision::INITIAL), TimestampMillis::new(10)).map_err(|error| { tracing::warn!(%error, "character save swaps scene asset ordinals failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("swap ordinals");
        assert_eq!(saved.scenes[0].assets, plan.scenes[0].assets);
        assert_eq!(
            CharacterRepository::get(&database, plan.character.id).expect("get"),
            Some(saved)
        );
    }

    #[test]
    fn character_save_queues_only_detached_assets() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, avatar, _, _) = graph_fixture(&database);
        CharacterRepository::create(&database, plan.clone()).expect("create");
        let save = |plan: CreateCharacterPlan, revision, key: &str| {
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", key, key, TimestampMillis::new(10), |scope| scope.save_character(plan, Some(Revision::new(revision)), TimestampMillis::new(10)).map_err(|error| { tracing::warn!(%error, "character save queues only detached assets failed"); crate::ApiOperationError::Storage {
                reason: "injected failure",
            } })).expect("save");
        };
        let queued = || {
            let connection = database.connection().expect("lock");
            connection
                .prepare("SELECT asset_id FROM media_gc_candidates ORDER BY asset_id")
                .expect("query")
                .query_map([], |row| row.get::<_, String>(0))
                .expect("rows")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("ids")
        };
        save(plan.clone(), 1, "unchanged");
        assert!(
            queued().is_empty(),
            "unchanged avatar and scene assets must stay out of GC"
        );
        plan.scenes[0].direction = Some("Edited scene".into());
        save(plan.clone(), 2, "scene-edit");
        assert!(
            queued().is_empty(),
            "editing scene text must retain its assets"
        );
        plan.character
            .media
            .links
            .retain(|link| link.asset_id != avatar);
        save(plan, 3, "detach");
        assert_eq!(queued(), vec![avatar.to_string()]);
    }

    #[test]
    fn character_save_and_receipt_are_atomic_and_preserve_authored_fields() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, avatar, _, _) = graph_fixture(&database);
        plan.character.profile.scenario = Some("authored-scenario".into());
        plan.character.provenance.sources = vec!["authored-source".into()];
        plan.character.image_recommendation = Some(ImageRecommendation {
            artifact_id: None,
            unresolved_legacy_name: Some("authored-lora".into()),
            strength: 0.75,
        });
        let before = CharacterRepository::create(&database, plan.clone()).expect("create");
        plan.character.profile.name = "Edited".into();
        plan.character.media.links.clear();
        plan.scenes[0].direction = Some("Edited direction".into());
        plan.variants[0].direction = Some("Edited variant".into());
        plan.starters[0].messages[0].content = "Edited starter".into();
        let apply = |key: &str, digest: &str| {
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", key, digest, TimestampMillis::new(2), |scope| {
            scope.save_character(plan.clone(), Some(Revision::INITIAL), TimestampMillis::new(2)).map_err(|error| match error {
                RepositoryError::StaleRevision { .. } => crate::ApiOperationError::Conflict,
                _ => crate::ApiOperationError::Storage {
                    reason: "injected failure",
                },
            })
        })
        };
        database.connection().expect("lock").execute_batch("CREATE TEMP TRIGGER fail_character_save_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'late failure'); END;").expect("fault");
        assert!(matches!(
            apply("save", "digest"),
            Err(crate::ApiOperationError::Storage { .. })
        ));
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            database
                .lookup_api_operation("character_save", "save")
                .expect("receipt")
                .is_none()
        );
        database
            .connection()
            .expect("lock")
            .execute_batch("DROP TRIGGER fail_character_save_receipt;")
            .expect("clear");
        let saved = apply("save", "digest").expect("save");
        assert_eq!(saved.character.revision, Revision::new(2));
        assert_eq!(saved.character.created_at, before.character.created_at);
        assert_eq!(
            saved.character.profile.scenario,
            before.character.profile.scenario
        );
        assert_eq!(
            saved.character.provenance.sources,
            before.character.provenance.sources
        );
        assert_eq!(
            saved.character.image_recommendation,
            before.character.image_recommendation
        );
        assert_eq!(saved.scenes[0].revision, Revision::new(2));
        assert_eq!(saved.variants[0].revision, Revision::new(2));
        assert_eq!(saved.starters[0].revision, Revision::new(2));
        assert_eq!(apply("save", "digest").expect("replay"), saved);
        assert_eq!(
            apply("save", "different"),
            Err(crate::ApiOperationError::Conflict)
        );
        assert_eq!(
            apply("stale", "digest"),
            Err(crate::ApiOperationError::Conflict)
        );
        let queued: i64 = database
            .connection()
            .expect("lock")
            .query_row(
                "SELECT count(*) FROM media_gc_candidates WHERE asset_id=?1",
                [avatar.to_string()],
                |row| row.get(0),
            )
            .expect("candidate");
        assert_eq!(queued, 1);
    }

    #[test]
    fn character_save_process_exit_mid_graph_preserves_the_complete_original() {
        if let Some(path) = std::env::var_os("LETTUCE_CHARACTER_SAVE_CRASH_DATABASE") {
            let database = Database::open(path).expect("child database");
            let id = std::env::var("LETTUCE_CHARACTER_SAVE_CRASH_ID")
                .expect("id")
                .parse()
                .expect("character id");
            let original = CharacterRepository::get(&database, id)
                .expect("get")
                .expect("exists");
            let mut plan = CreateCharacterPlan {
                character: original.character,
                scenes: original.scenes,
                variants: original.variants,
                starters: original.starters,
            };
            plan.character.profile.name = "Edited".into();
            {
                let connection = database.connection().expect("lock");
                connection
                    .create_scalar_function(
                        "crash_character_save",
                        0,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                        |_| -> rusqlite::Result<i64> {
                            std::process::exit(77);
                        },
                    )
                    .expect("function");
                connection.execute_batch("CREATE TEMP TRIGGER crash_character_save_scene BEFORE INSERT ON scenes BEGIN SELECT crash_character_save(); END;").expect("trigger");
            }
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", "crash", "digest", TimestampMillis::new(2), |scope| {
                scope.save_character(plan, Some(Revision::INITIAL), TimestampMillis::new(2)).map_err(|error| { tracing::warn!(%error, "character save process exit mid graph preserves the complete original failed"); crate::ApiOperationError::Storage {
                    reason: "injected failure",
                } })
            }).expect("save");
            panic!("crash hook was not reached");
        }
        let root = std::env::temp_dir().join(format!(
            "slice5-character-save-crash-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).expect("directory");
        let path = root.join("library.sqlite3");
        let database = Database::open(&path).expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan.clone()).expect("create");
        drop(database);
        let output = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", "catalog::character_adapter::smoke_tests::character_save_process_exit_mid_graph_preserves_the_complete_original"])
            .env("LETTUCE_CHARACTER_SAVE_CRASH_DATABASE", &path).env("LETTUCE_CHARACTER_SAVE_CRASH_ID", before.character.id.to_string()).output().expect("child");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "child test must run"
        );
        assert_eq!(
            output.status.code(),
            Some(77),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let database = Database::open(&path).expect("reopen");
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before)
        );
        assert!(
            database
                .lookup_api_operation("character_save", "crash")
                .expect("receipt")
                .is_none()
        );
        database
            .commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
                "character_save",
                "crash",
                "digest",
                TimestampMillis::new(2),
                |scope| {
                    scope
                        .save_character(plan, Some(Revision::INITIAL), TimestampMillis::new(2))
                        .map_err(|error| { tracing::warn!(%error, "character save process exit mid graph preserves the complete original failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("retry");
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[test]
    fn character_save_serializes_concurrent_revision_writers() {
        let database = std::sync::Arc::new(Database::open_in_memory().expect("database"));
        let (plan, _, _, _) = graph_fixture(&database);
        CharacterRepository::create(&*database, plan.clone()).expect("create");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writers: Vec<_> = (0..2).map(|index| {
            let database = database.clone();
            let barrier = barrier.clone();
            let mut plan = plan.clone();
            plan.character.profile.name = format!("Writer {index}");
            std::thread::spawn(move || {
                barrier.wait();
                database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_save", &format!("writer-{index}"), "digest", TimestampMillis::new(2), |scope| {
                    scope.save_character(plan, Some(Revision::INITIAL), TimestampMillis::new(2)).map_err(|error| match error {
                        RepositoryError::StaleRevision { .. } => crate::ApiOperationError::Conflict,
                        _ => crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        },
                    })
                })
            })
        }).collect();
        let outcomes: Vec<_> = writers
            .into_iter()
            .map(|writer| writer.join().expect("join"))
            .collect();
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| **result == Err(crate::ApiOperationError::Conflict))
                .count(),
            1
        );
        let after = CharacterRepository::get(&*database, plan.character.id)
            .expect("get")
            .expect("exists");
        assert_eq!(after.character.revision, Revision::new(2));
        assert_eq!(after.scenes, plan.scenes);
        assert_eq!(after.variants, plan.variants);
        assert_eq!(after.starters, plan.starters);
    }

    #[test]
    fn character_save_assigns_metadata_and_rejects_missing_live_references() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _, _) = graph_fixture(&database);
        plan.character.status = LifecycleStatus::Archived;
        plan.character.revision = Revision::new(99);
        let saved = database
            .commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
                "character_save",
                "new",
                "digest",
                TimestampMillis::new(5),
                |scope| {
                    scope
                        .save_character(plan.clone(), None, TimestampMillis::new(5))
                        .map_err(|error| { tracing::warn!(%error, "character save assigns metadata and rejects missing live references failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("create");
        assert_eq!(saved.character.status, LifecycleStatus::Active);
        assert_eq!(saved.character.revision, Revision::INITIAL);
        assert_eq!(saved.character.created_at, TimestampMillis::new(5));
        assert_eq!(saved.scenes[0].created_at, TimestampMillis::new(5));
        assert_eq!(saved.variants[0].created_at, TimestampMillis::new(5));
        assert_eq!(saved.starters[0].created_at, TimestampMillis::new(5));
        let mut plan = CreateCharacterPlan {
            character: saved.character.clone(),
            scenes: saved.scenes.clone(),
            variants: saved.variants.clone(),
            starters: saved.starters.clone(),
        };
        plan.character.defaults.model_profile_id = Some(lettuce_types::ModelProfileId::new());
        let result = database.commit_api_operation::<(), crate::ApiOperationError>(
            "character_save",
            "missing-model",
            "digest",
            TimestampMillis::new(6),
            |scope| match scope.save_character(
                plan,
                Some(Revision::INITIAL),
                TimestampMillis::new(6),
            ) {
                Err(RepositoryError::Invalid(
                    lettuce_characters::ValidationError::InvalidReference { .. },
                )) => Err(crate::ApiOperationError::Conflict),
                _ => panic!("missing live model must fail typed"),
            },
        );
        assert_eq!(result, Err(crate::ApiOperationError::Conflict));
        assert_eq!(
            CharacterRepository::get(&database, saved.character.id).expect("get"),
            Some(saved)
        );
        assert!(
            database
                .lookup_api_operation("character_save", "missing-model")
                .expect("receipt")
                .is_none()
        );
    }
    #[test]
    fn character_save_preserves_existing_scene_lifecycle() {
        let database = Database::open_in_memory().expect("database");
        let (mut plan, _, _, _) = graph_fixture(&database);
        plan.scenes[0].status = LifecycleStatus::Archived;
        let before = CharacterRepository::create(&database, plan.clone()).expect("create");
        plan.scenes[0].status = LifecycleStatus::Active;
        let after = database
            .commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
                "character_save",
                "lifecycle",
                "digest",
                TimestampMillis::new(2),
                |scope| {
                    scope
                        .save_character(plan, Some(Revision::INITIAL), TimestampMillis::new(2))
                        .map_err(|error| { tracing::warn!(%error, "character save preserves existing scene lifecycle failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("save");
        assert_eq!(after.scenes, before.scenes);
    }
    #[test]
    fn character_lifecycle_and_receipt_roll_back_together() {
        let database = Database::open_in_memory().expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        let apply = || {
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
            "character_archive", "archive", "digest", TimestampMillis::new(2), |scope| {
                scope.set_library_character_status(before.character.id, Revision::INITIAL, LifecycleStatus::Archived, TimestampMillis::new(2))
                    .map_err(|error| { tracing::warn!(%error, "character lifecycle and receipt roll back together failed"); crate::ApiOperationError::Storage {
                        reason: "injected failure",
                    } })
            })
        };
        database.connection().expect("lock").execute_batch("CREATE TEMP TRIGGER fail_archive_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'late failure'); END;").expect("fault");
        assert!(matches!(
            apply(),
            Err(crate::ApiOperationError::Storage { .. })
        ));
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            database
                .lookup_api_operation("character_archive", "archive")
                .expect("receipt")
                .is_none()
        );
        database
            .connection()
            .expect("lock")
            .execute_batch("DROP TRIGGER fail_archive_receipt;")
            .expect("clear");
        let archived = apply().expect("archive");
        assert_eq!(archived.character.status, LifecycleStatus::Archived);
        assert_eq!(archived.scenes, before.scenes);
        assert_eq!(archived.starters, before.starters);
        assert_eq!(apply().expect("replay"), archived);
    }
    #[test]
    fn character_delete_receipt_failure_preserves_graph_and_retry_is_safe() {
        let database = Database::open_in_memory().expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        let apply = |digest| {
            database.purge_library_operation(
                crate::LibraryKind::Character,
                &before.character.id.to_string(),
                Revision::INITIAL,
                "delete",
                digest,
                TimestampMillis::new(2),
            )
        };
        database.connection().expect("lock").execute_batch("CREATE TEMP TRIGGER fail_character_delete_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'late failure'); END;").expect("fault");
        assert!(matches!(
            apply("digest"),
            Err(crate::PurgeError::Storage { .. })
        ));
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            database
                .lookup_api_operation("character_delete", "delete")
                .expect("receipt")
                .is_none()
        );
        database
            .connection()
            .expect("lock")
            .execute_batch("DROP TRIGGER fail_character_delete_receipt;")
            .expect("clear");
        assert_eq!(
            database.purge_library_operation(
                crate::LibraryKind::Character,
                &before.character.id.to_string(),
                Revision::new(2),
                "stale",
                "digest",
                TimestampMillis::new(2)
            ),
            Err(crate::PurgeError::Conflict)
        );
        apply("digest").expect("delete");
        apply("digest").expect("replay");
        assert_eq!(apply("different"), Err(crate::PurgeError::Conflict));
        assert!(
            CharacterRepository::get(&database, before.character.id)
                .expect("get")
                .is_none()
        );
    }
    fn library_upload_candidate() -> lettuce_media::IngestedMedia {
        use lettuce_media::{
            AssetKind, AssetOrigin, AssetProvenanceV1, BlobState, MediaAsset, MediaBlob, MediaKind,
            RetentionClass,
        };
        let now = TimestampMillis::new(2);
        let blob = MediaBlob {
            id: lettuce_types::MediaBlobId::new(),
            content_hash: lettuce_types::ContentHash::parse("ab".repeat(32)).expect("hash"),
            kind: MediaKind::Image,
            mime_type: "image/png".into(),
            byte_size: 1,
            width: Some(1),
            height: Some(1),
            duration_ms: None,
            validation_version: 1,
            state: BlobState::Ready,
            created_at: now,
            updated_at: now,
        };
        let asset = MediaAsset::new(
            AssetId::new(),
            blob.id,
            AssetKind::OtherImage,
            AssetOrigin::Upload,
            RetentionClass::Persistent,
            AssetProvenanceV1::default(),
            Revision::INITIAL,
            now,
            now,
        )
        .expect("asset");
        lettuce_media::IngestedMedia { asset, blob }
    }

    #[test]
    fn library_media_receipt_failure_rolls_back_catalog_owner_and_gc_queue() {
        let database = Database::open_in_memory().expect("database");
        let (plan, old_asset, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        database
            .connection()
            .expect("lock")
            .execute(
                "UPDATE media_assets SET retention='persistent' WHERE id=?1",
                [old_asset.to_string()],
            )
            .expect("persistent asset");
        let upload = library_upload_candidate();
        let asset_id = upload.asset.id;
        let blob_id = upload.blob.id;
        let apply = || {
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
            "character_media_set", "upload", "digest", TimestampMillis::new(2), |scope| {
                let asset = scope.install_library_upload(lettuce_media::IngestedMedia { asset: upload.asset.clone(), blob: upload.blob.clone() }).map_err(|error| { tracing::warn!(%error, "library media receipt failure rolls back catalog owner and gc queue failed"); crate::ApiOperationError::Storage {
                    reason: "injected failure",
                } })?;
                scope.set_library_character_media(before.character.id, Revision::INITIAL, CharacterMediaSlot::AvatarOriginal, 0, Some(asset), TimestampMillis::new(2)).map_err(|error| { tracing::warn!(%error, "library media receipt failure rolls back catalog owner and gc queue failed"); crate::ApiOperationError::Storage {
                    reason: "injected failure",
                } })
            })
        };
        database.connection().expect("lock").execute_batch("CREATE TEMP TRIGGER fail_library_upload_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'late failure'); END;").expect("fault");
        assert!(matches!(
            apply(),
            Err(crate::ApiOperationError::Storage { .. })
        ));
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            lettuce_media::MediaAssetRepository::get(&database, asset_id)
                .expect("asset")
                .is_none()
        );
        assert!(
            lettuce_media::MediaBlobRepository::get(&database, blob_id)
                .expect("blob")
                .is_none()
        );
        let queued = || {
            database
                .connection()
                .expect("lock")
                .query_row(
                    "SELECT count(*) FROM media_gc_candidates WHERE asset_id=?1",
                    [old_asset.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .expect("queue")
        };
        assert_eq!(queued(), 0);
        database
            .connection()
            .expect("lock")
            .execute_batch("DROP TRIGGER fail_library_upload_receipt;")
            .expect("clear");
        let saved = apply().expect("upload");
        assert_eq!(saved.character.revision, Revision::new(2));
        assert_eq!(queued(), 1);
        assert_eq!(apply().expect("replay"), saved);
    }

    #[test]
    fn library_media_process_exit_before_receipt_preserves_original_catalog_and_owner() {
        if let Some(path) = std::env::var_os("LETTUCE_LIBRARY_UPLOAD_CRASH_DATABASE") {
            let database = Database::open(path).expect("child database");
            let id = std::env::var("LETTUCE_LIBRARY_UPLOAD_CRASH_ID")
                .expect("id")
                .parse()
                .expect("character id");
            {
                let connection = database.connection().expect("lock");
                connection
                    .create_scalar_function(
                        "crash_library_upload",
                        0,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                        |_| -> rusqlite::Result<i64> {
                            std::process::exit(77);
                        },
                    )
                    .expect("function");
                connection.execute_batch("CREATE TEMP TRIGGER crash_upload_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT crash_library_upload(); END;").expect("trigger");
            }
            database.commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>("character_media_set", "crash-upload", "digest", TimestampMillis::new(2), |scope| {
                let asset = scope.install_library_upload(library_upload_candidate()).map_err(|error| { tracing::warn!(%error, "library media process exit before receipt preserves original catalog and owner failed"); crate::ApiOperationError::Storage {
                    reason: "injected failure",
                } })?;
                scope.set_library_character_media(id, Revision::INITIAL, CharacterMediaSlot::AvatarOriginal, 0, Some(asset), TimestampMillis::new(2)).map_err(|error| { tracing::warn!(%error, "library media process exit before receipt preserves original catalog and owner failed"); crate::ApiOperationError::Storage {
                    reason: "injected failure",
                } })
            }).expect("upload");
            panic!("crash hook was not reached");
        }
        let root = std::env::temp_dir().join(format!(
            "slice5-library-upload-crash-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).expect("directory");
        let path = root.join("library.sqlite3");
        let database = Database::open(&path).expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        drop(database);
        let output = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", "catalog::character_adapter::smoke_tests::library_media_process_exit_before_receipt_preserves_original_catalog_and_owner"])
            .env("LETTUCE_LIBRARY_UPLOAD_CRASH_DATABASE", &path).env("LETTUCE_LIBRARY_UPLOAD_CRASH_ID", before.character.id.to_string()).output().expect("child");
        assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        assert_eq!(
            output.status.code(),
            Some(77),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let database = Database::open(&path).expect("reopen");
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            lettuce_media::MediaBlobRepository::find_by_hash(
                &database,
                &lettuce_types::ContentHash::parse("ab".repeat(32)).expect("hash")
            )
            .expect("blob")
            .is_none()
        );
        assert!(
            database
                .lookup_api_operation("character_media_set", "crash-upload")
                .expect("receipt")
                .is_none()
        );
        database
            .commit_api_operation::<lettuce_characters::CharacterDetails, crate::ApiOperationError>(
                "character_media_set",
                "crash-upload",
                "digest",
                TimestampMillis::new(2),
                |scope| {
                    let asset = scope
                        .install_library_upload(library_upload_candidate())
                        .map_err(|error| { tracing::warn!(%error, "library media process exit before receipt preserves original catalog and owner failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })?;
                    scope
                        .set_library_character_media(
                            before.character.id,
                            Revision::INITIAL,
                            CharacterMediaSlot::AvatarOriginal,
                            0,
                            Some(asset),
                            TimestampMillis::new(2),
                        )
                        .map_err(|error| { tracing::warn!(%error, "library media process exit before receipt preserves original catalog and owner failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("retry");
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[test]
    fn character_delete_process_exit_before_receipt_preserves_the_complete_graph() {
        if let Some(path) = std::env::var_os("LETTUCE_CHARACTER_DELETE_CRASH_DATABASE") {
            let database = Database::open(path).expect("child database");
            let id: CharacterId = std::env::var("LETTUCE_CHARACTER_DELETE_CRASH_ID")
                .expect("id")
                .parse()
                .expect("character id");
            {
                let connection = database.connection().expect("lock");
                connection
                    .create_scalar_function(
                        "crash_character_delete",
                        0,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                        |_| -> rusqlite::Result<i64> {
                            std::process::exit(77);
                        },
                    )
                    .expect("function");
                connection.execute_batch("CREATE TEMP TRIGGER crash_character_delete_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT crash_character_delete(); END;").expect("trigger");
            }
            database
                .purge_library_operation(
                    crate::LibraryKind::Character,
                    &id.to_string(),
                    Revision::INITIAL,
                    "crash-delete",
                    "digest",
                    TimestampMillis::new(2),
                )
                .expect("delete");
            panic!("crash hook was not reached");
        }
        let root = std::env::temp_dir().join(format!(
            "slice5-character-delete-crash-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).expect("directory");
        let path = root.join("library.sqlite3");
        let database = Database::open(&path).expect("database");
        let (plan, _, _, _) = graph_fixture(&database);
        let before = CharacterRepository::create(&database, plan).expect("create");
        drop(database);
        let output = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", "catalog::character_adapter::smoke_tests::character_delete_process_exit_before_receipt_preserves_the_complete_graph"])
            .env("LETTUCE_CHARACTER_DELETE_CRASH_DATABASE", &path).env("LETTUCE_CHARACTER_DELETE_CRASH_ID", before.character.id.to_string()).output().expect("child");
        assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        assert_eq!(
            output.status.code(),
            Some(77),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let database = Database::open(&path).expect("reopen");
        assert_eq!(
            CharacterRepository::get(&database, before.character.id).expect("get"),
            Some(before.clone())
        );
        assert!(
            database
                .lookup_api_operation("character_delete", "crash-delete")
                .expect("receipt")
                .is_none()
        );
        database
            .purge_library_operation(
                crate::LibraryKind::Character,
                &before.character.id.to_string(),
                Revision::INITIAL,
                "crash-delete",
                "digest",
                TimestampMillis::new(2),
            )
            .expect("retry");
        database
            .purge_library_operation(
                crate::LibraryKind::Character,
                &before.character.id.to_string(),
                Revision::INITIAL,
                "crash-delete",
                "digest",
                TimestampMillis::new(2),
            )
            .expect("replay");
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
