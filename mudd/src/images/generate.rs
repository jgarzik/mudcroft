//! Prompts and guarded write-back for room and sprite art.

use serde_json::{Value, json};

use crate::db::run::Statement;
use crate::objects::{Object, ObjectStore};
use crate::theme::Theme;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ArtKind {
    Background,
    Sprite,
}

impl ArtKind {
    pub(crate) fn property(self) -> &'static str {
        match self {
            Self::Background => "image_hash",
            Self::Sprite => "sprite_hash",
        }
    }

    /// Changed art or a replaced object wins over an in-flight generation.
    pub(crate) fn update(self, target: &Object, hash: &str) -> anyhow::Result<Statement> {
        let (mut sql, mut params) = ObjectStore::set_properties_statement(
            &target.universe_id,
            &target.id,
            &[
                (self.property(), json!(hash)),
                (
                    match self {
                        Self::Background => "image_generated_at",
                        Self::Sprite => "sprite_generated_at",
                    },
                    json!(chrono::Utc::now().timestamp()),
                ),
            ],
        )?;
        sql.push_str(
            " AND created_at = ? AND owner_id IS ?
              AND (properties -> ?) IS ?",
        );
        params.extend([
            json!(target.created_at),
            json!(target.owner_id),
            json!(self.property()),
            target
                .get_property(self.property())
                .map_or(Value::Null, |value| json!(value.to_string())),
        ]);
        Ok((sql, params))
    }

    pub(crate) fn prompt(
        self,
        target: &Object,
        theme: &Theme,
        direction: &str,
        reference: bool,
    ) -> String {
        let design = match self {
            Self::Background => {
                "Create a landscape 3:2 environment illustration for a text adventure. Show the architecture, landscape and permanent fixtures described below from a slightly elevated, eye-level game camera. Leave an open, legible foreground in the lower half for composited sprites. Keep people, creatures, movable items, text and interface elements out of the image."
            }
            Self::Sprite => {
                "Create one isolated game sprite on a fully transparent background. Show the entire named subject at a slight three-quarter angle, including its base or feet. It should fill most of the canvas with a small clear margin and a readable silhouette at thumbnail scale. Include no scene, floor, frame, lettering or shadow outside the subject."
            }
        };
        let name: String = target
            .get_string("name")
            .unwrap_or(&target.class)
            .chars()
            .take(160)
            .collect();
        let description: String = target
            .get_string("description")
            .unwrap_or_default()
            .chars()
            .take(600)
            .collect();
        let notes = if direction.is_empty() {
            String::new()
        } else {
            format!("\nArt direction: {direction}")
        };
        let reference = if reference {
            "\nUse the attached image as a visual reference. Retain its style and defining details while applying the art direction."
        } else {
            ""
        };
        format!(
            "{design}\nStyle: {}\nSubject: {name}\nDescription: {description}{notes}{reference}",
            theme.image_prompt_style,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn generation_preserves_edits_and_rejects_a_replaced_image() {
        let pool = crate::db::test_utils::test_pool().await;
        sqlx::query(
            "INSERT INTO accounts (id, username, password_hash, access_level, created_at)
             VALUES ('a', 'a', 'x', 'admin', '2026-01-01');
             INSERT INTO universes (id, name, owner_id, config, created_at)
             VALUES ('u', 'u', 'a', '{}', '2026-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let store = ObjectStore::new(pool, None);
        let room = Object::new("/rooms/a", "u", "room").unwrap();
        let art = ArtKind::Background;
        store.create(&room).await.unwrap();
        store
            .set_properties("u", "/rooms/a", &[("name", json!("New"))])
            .await
            .unwrap();
        store
            .execute_batch(vec![art.update(&room, "first").unwrap()])
            .await
            .unwrap();

        let saved = store.get("u", "/rooms/a").await.unwrap().unwrap();
        assert_eq!(saved.get_string("image_hash"), Some("first"));
        assert_eq!(saved.get_string("name"), Some("New"));
        store
            .execute_batch(vec![art.update(&room, "stale").unwrap()])
            .await
            .unwrap();
        assert_eq!(
            store
                .get("u", "/rooms/a")
                .await
                .unwrap()
                .unwrap()
                .get_string("image_hash"),
            Some("first")
        );

        store
            .execute_batch(vec![art.update(&saved, "revised").unwrap()])
            .await
            .unwrap();
        assert_eq!(
            store
                .get("u", "/rooms/a")
                .await
                .unwrap()
                .unwrap()
                .get_string("image_hash"),
            Some("revised")
        );
    }
}
