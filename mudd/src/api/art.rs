//! Builder commands and background work for the room scene.

use tracing::warn;

use super::{AppState, ServerMessage};
use crate::images::{ArtKind, ImageJob};
use crate::objects::Object;
use crate::permissions::{AccessLevel, Action, ObjectContext};
use crate::theme::DEFAULT_THEME_ID;

pub(super) fn configured(state: &AppState, kind: ArtKind) -> bool {
    state.openai_images.is_some()
        || matches!(kind, ArtKind::Background) && state.venice.is_configured()
}

struct Request {
    object: Object,
    kind: ArtKind,
    account: String,
    direction: String,
    reference: bool,
    requester: Option<String>,
}

pub(super) async fn generate_on_visit(state: &AppState, room: &Object, account: &str) {
    if !state.auto_room_art
        || !configured(state, ArtKind::Background)
        || room
            .get_property("image_hash")
            .is_some_and(|value| !value.is_null())
    {
        return;
    }
    if let Some(job) = state.image_jobs.try_start(&room.universe_id, &room.id) {
        start(
            state,
            job,
            Request {
                object: room.clone(),
                kind: ArtKind::Background,
                account: account.to_string(),
                direction: String::new(),
                reference: false,
                requester: None,
            },
        )
        .await;
    }
}

pub(super) async fn command(
    state: &AppState,
    universe: &str,
    account: &str,
    player: &str,
    kind: ArtKind,
    arguments: &str,
) -> Result<String, String> {
    let user = state.permissions.get_user_context(account, universe).await;
    if user.access_level < AccessLevel::Builder {
        return Err("Room art requires builder access.".into());
    }
    if !configured(state, kind) {
        return Err("This server has no image provider for that kind of art.".into());
    }
    let room = state
        .connections
        .get_room_id(universe, player)
        .await
        .ok_or("You are nowhere.")?;
    let (target, notes) = match kind {
        ArtKind::Background => (room.as_str(), arguments),
        ArtKind::Sprite => {
            let (id, notes) = arguments
                .split_once(char::is_whitespace)
                .unwrap_or((arguments, ""));
            if !id.starts_with('/') {
                return Err("Usage: spriteart <object path> [--reference] [art direction]".into());
            }
            (id, notes.trim_start())
        }
    };
    let object = state
        .object_store
        .get(universe, target)
        .await
        .map_err(|_| "Could not load the art subject.")?
        .ok_or("Art subject not found.")?;
    if matches!(kind, ArtKind::Sprite) && object.parent_id.as_deref() != Some(room.as_str()) {
        return Err("The sprite subject must be in your room.".into());
    }
    if !state
        .permissions
        .check_permission(
            &user,
            Action::Modify,
            &ObjectContext {
                object_id: object.id.clone(),
                owner_id: object.owner_id.clone(),
                is_fixed: object.get_bool("fixed").unwrap_or(false),
            },
        )
        .is_allowed()
    {
        return Err("You do not have permission to edit this subject.".into());
    }
    let (reference, direction) = match notes.split_once(char::is_whitespace).unwrap_or((notes, ""))
    {
        ("--reference", direction) => (true, direction.trim()),
        _ => (false, notes),
    };
    if direction.chars().count() > 500 {
        return Err("Art direction can be at most 500 characters.".into());
    }
    if reference && (state.openai_images.is_none() || object.get_string(kind.property()).is_none())
    {
        return Err(
            "Reference generation requires OpenAI and existing art on this subject.".into(),
        );
    }
    let job = state
        .image_jobs
        .try_start(universe, &object.id)
        .ok_or("Image generation is busy. Try again when the current art is ready.")?;
    let name = object
        .get_string("name")
        .unwrap_or(&object.class)
        .to_owned();
    start(
        state,
        job,
        Request {
            object,
            kind,
            account: account.to_string(),
            direction: direction.to_string(),
            reference,
            requester: Some(player.to_string()),
        },
    )
    .await;
    Ok(format!("Generating art for {name}…"))
}

async fn start(state: &AppState, job: ImageJob, request: Request) {
    let state = state.clone();
    crate::db::run::after_commit(move || async move {
        tokio::spawn(async move {
            let result = {
                let _slot = state.image_jobs.provider_slot().await;
                generate(&state, &request).await
            };
            drop(job);
            let object = &request.object;
            let name = object.get_string("name").unwrap_or(&object.class);
            let message = match result {
                Ok(()) => ServerMessage::Output { text: format!("Art for {name} is ready.") },
                Err(message) => {
                    warn!(universe = %object.universe_id, subject = %object.id, %message, "Art generation failed");
                    ServerMessage::Error { message }
                }
            };
            if let Some(player) = &request.requester {
                state.connections.send_to_player(&object.universe_id, player, message).await;
            }
        });
    }).await;
}

async fn generate(state: &AppState, request: &Request) -> Result<(), String> {
    let object = &request.object;
    let kind = request.kind;
    if !state.primary_active() {
        return Err("Image generation was interrupted by a change of primary server.".into());
    }
    let current = state
        .object_store
        .get(&object.universe_id, &object.id)
        .await
        .map_err(|_| "Could not load the art subject.")?
        .ok_or("The art subject has been removed.")?;
    if current.created_at != object.created_at
        || current.owner_id != object.owner_id
        || current.get_property(kind.property()) != object.get_property(kind.property())
    {
        return Err("The subject or its art changed before generation could start.".into());
    }
    let theme = state.themes.get(DEFAULT_THEME_ID);
    let mut prompt = kind.prompt(&current, &theme, &request.direction, request.reference);
    if matches!(kind, ArtKind::Background)
        && let Some(region_id) = current.get_string("region_id")
        && let Ok(Some(region)) = state.object_store.get(&object.universe_id, region_id).await
        && let Some(environment) = region.get_string("environment_type")
    {
        let environment: String = environment.chars().take(100).collect();
        prompt.push_str(&format!("\nEnvironment: {environment}"));
    }
    let (data, source) = if let Some(openai) = &state.openai_images {
        let reference = if request.reference {
            let hash = object
                .get_string(kind.property())
                .ok_or("No reference image is available.")?;
            Some(
                state
                    .image_store
                    .get(hash)
                    .await
                    .map_err(|_| "Could not load the reference image.")?
                    .ok_or("The reference image could not be found.")?,
            )
        } else {
            None
        };
        (
            openai
                .generate(&prompt, matches!(kind, ArtKind::Sprite), reference)
                .await?,
            "openai",
        )
    } else {
        let bytes = state
            .venice
            .generate_room_art(&request.account, &prompt)
            .await
            .map_err(|_| "Venice could not generate this image.")?;
        (bytes, "venice")
    };
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") || data.len() > 8 * 1024 * 1024 {
        return Err("The provider returned an unsupported image.".into());
    }
    let hash = state
        .image_store
        .store_art(object, kind, &data, source)
        .await
        .map_err(|error| {
            warn!(%error, "Saving generated image");
            "Could not save the image."
        })?;
    let current = state
        .object_store
        .get(&object.universe_id, &object.id)
        .await
        .map_err(|_| "Could not check the saved image.")?;
    if current
        .as_ref()
        .and_then(|current| current.get_string(kind.property()))
        != Some(&hash)
    {
        return Err("The subject or its art changed while generation was running.".into());
    }
    Ok(())
}
