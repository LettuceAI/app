use lettuce_contracts::{self as dto, ApiErrorCode};

use crate::api::tests::{Reply, harness};
use crate::api::*;

fn draft() -> dto::PersonaDraft {
    dto::PersonaDraft {
        title: "Writer".into(),
        description: "A writer".into(),
        intro: None,
        nickname: Some("W".into()),
        design_description: None,
        avatar_crop: None,
        image_recommendation: Some(dto::LibraryImageRecommendation {
            artifact_id: None,
            unresolved_legacy_name: Some("authored-lora".into()),
            strength: 0.75,
        }),
        media: vec![],
    }
}

#[tokio::test]
async fn persona_save_creates_edits_replays_and_rejects_stale_or_changed_requests() {
    let harness = harness(Reply::Text("reply"));
    let request = dto::PersonaSaveRequest {
        persona_id: None,
        draft: draft(),
        expected_revision: None,
        client_operation_id: "create-persona".into(),
    };
    let created = persona_save(&harness.context, request.clone())
        .await
        .expect("create");
    assert_eq!(created.revision, 1);
    assert_eq!(created.draft, draft());
    assert_eq!(
        persona_save(&harness.context, request.clone())
            .await
            .expect("replay"),
        created
    );
    assert_eq!(
        persona_get(
            &harness.context,
            dto::PersonaGetRequest {
                persona_id: created.id.clone()
            }
        )
        .await
        .expect("get"),
        created
    );
    let mut changed = request;
    changed.draft.title = "Another".into();
    assert_eq!(
        persona_save(&harness.context, changed)
            .await
            .expect_err("changed digest")
            .code,
        ApiErrorCode::Conflict
    );
    let mut update = dto::PersonaSaveRequest {
        persona_id: Some(created.id.clone()),
        draft: created.draft.clone(),
        expected_revision: Some(created.revision),
        client_operation_id: "update-persona".into(),
    };
    update.draft.description = "Edited".into();
    update.draft.intro = Some("Harbour scribe".into());
    let edited = persona_save(&harness.context, update.clone())
        .await
        .expect("edit");
    assert_eq!(edited.revision, 2);
    assert_eq!(edited.draft.description, "Edited");
    assert_eq!(edited.draft.intro.as_deref(), Some("Harbour scribe"));
    let listed = personas_list(
        &harness.context,
        dto::PersonasListRequest {
            query: Some("harbour".into()),
            search_description: true,
            ..Default::default()
        },
    )
    .await
    .expect("search by intro");
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].id, edited.id);
    assert_eq!(listed.items[0].intro.as_deref(), Some("Harbour scribe"));
    assert_eq!(
        edited.draft.image_recommendation,
        created.draft.image_recommendation
    );
    update.client_operation_id = "stale-persona".into();
    assert_eq!(
        persona_save(&harness.context, update)
            .await
            .expect_err("stale")
            .code,
        ApiErrorCode::Conflict
    );
    let mut draft = edited.draft;
    draft.intro = None;
    let cleared = persona_save(
        &harness.context,
        dto::PersonaSaveRequest {
            persona_id: Some(edited.id),
            draft,
            expected_revision: Some(edited.revision),
            client_operation_id: "clear-persona-intro".into(),
        },
    )
    .await
    .expect("clear intro");
    assert_eq!(cleared.draft.intro, None);
}

#[tokio::test]
async fn persona_save_rejects_shutdown_before_writing() {
    let harness = harness(Reply::Text("reply"));
    harness.context.begin_shutdown();
    let error = persona_save(
        &harness.context,
        dto::PersonaSaveRequest {
            persona_id: None,
            draft: draft(),
            expected_revision: None,
            client_operation_id: "shutdown-persona".into(),
        },
    )
    .await
    .expect_err("shutdown");
    assert_eq!(error.code, ApiErrorCode::Cancelled);
    assert!(
        harness
            .context
            .backend()
            .database()
            .lookup_api_operation("persona_save", "shutdown-persona")
            .expect("receipt")
            .is_none()
    );
}

#[tokio::test]
async fn duplicate_copies_fields_but_leaves_bindings_and_default_behind() {
    let harness = harness(Reply::Text("unused"));
    let source = persona_save(
        &harness.context,
        dto::PersonaSaveRequest {
            persona_id: None,
            draft: draft(),
            expected_revision: None,
            client_operation_id: "create".into(),
        },
    )
    .await
    .expect("create persona");
    let source_id = source.id.clone();

    // Bind a lorebook and make the source the default persona.
    let book = crate::api::lorebooks::tests::create(&harness, "book", "Book", Vec::new())
        .await
        .lorebook
        .id;
    persona_lorebooks_bind(
        &harness.context,
        dto::PersonaLorebookBindRequest {
            persona_id: source_id.clone(),
            lorebook_id: book,
            expected_revision: source.revision,
            client_operation_id: "bind".into(),
            target_ordinal: None,
        },
    )
    .await
    .expect("bind");
    let default_revision = personas_list(&harness.context, dto::PersonasListRequest::default())
        .await
        .expect("list")
        .default_persona
        .revision;
    persona_default_set(
        &harness.context,
        dto::PersonaDefaultSetRequest {
            persona_id: source_id.clone(),
            expected_revision: default_revision,
            client_operation_id: "default".into(),
        },
    )
    .await
    .expect("set default");

    let copy = persona_duplicate(
        &harness.context,
        dto::PersonaDuplicateRequest {
            persona_id: source_id.clone(),
            client_operation_id: "dup".into(),
        },
    )
    .await
    .expect("duplicate");

    assert_ne!(copy.id, source_id);
    assert_eq!(copy.draft.title, "Writer (Copy)");
    assert_eq!(copy.draft.nickname, source.draft.nickname);
    assert_eq!(
        copy.draft.image_recommendation,
        source.draft.image_recommendation
    );
    assert_eq!(copy.revision, 1);
    assert!(!copy.archived);

    // The copy stays off the default slot, which still points at the source.
    let listed = personas_list(&harness.context, dto::PersonasListRequest::default())
        .await
        .expect("list");
    assert_eq!(
        listed.default_persona.persona_id.as_deref(),
        Some(source_id.as_str()),
    );

    // The copy is unbound.
    assert!(
        persona_lorebooks_list(
            &harness.context,
            dto::PersonaLorebooksListRequest {
                persona_id: copy.id.clone(),
            },
        )
        .await
        .expect("list bindings")
        .is_empty()
    );

    // The operation key replays the first copy, but conflicts for another persona.
    assert_eq!(
        persona_duplicate(
            &harness.context,
            dto::PersonaDuplicateRequest {
                persona_id: source_id.clone(),
                client_operation_id: "dup".into(),
            },
        )
        .await
        .expect("replay"),
        copy,
    );
    let other = persona_save(
        &harness.context,
        dto::PersonaSaveRequest {
            persona_id: None,
            draft: draft(),
            expected_revision: None,
            client_operation_id: "other".into(),
        },
    )
    .await
    .expect("other persona")
    .id;
    assert_eq!(
        persona_duplicate(
            &harness.context,
            dto::PersonaDuplicateRequest {
                persona_id: other,
                client_operation_id: "dup".into(),
            },
        )
        .await
        .expect_err("changed digest")
        .code,
        ApiErrorCode::Conflict,
    );
    assert_eq!(
        persona_duplicate(
            &harness.context,
            dto::PersonaDuplicateRequest {
                persona_id: lettuce_types::PersonaId::new().to_string(),
                client_operation_id: "missing".into(),
            },
        )
        .await
        .expect_err("missing source")
        .code,
        ApiErrorCode::NotFound,
    );
}
