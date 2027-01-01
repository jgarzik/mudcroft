//! Built-in commands for looking at things and talking to other players

use serde::Serialize;
use serde_json::Value;

use super::AppState;
use super::websocket::{ServerMessage, display_name, execute_lua_with_args};
use crate::combat::engine::Combatant;
use crate::credits::Holder;
use crate::objects::Object;

/// HP of a player whose object does not say
const PLAYER_DEFAULT_HP: i32 = 100;

fn output(text: String) -> ServerMessage {
    ServerMessage::Output { text }
}

fn error(message: impl Into<String>) -> ServerMessage {
    ServerMessage::Error {
        message: message.into(),
    }
}

/// look <thing>, examine <thing>: describe something in the room or carried
pub async fn examine(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    player_id: &str,
    target: &str,
) -> ServerMessage {
    let target = ["at ", "in ", "inside "]
        .iter()
        .find_map(|word| target.strip_prefix(word))
        .unwrap_or(target)
        .trim();
    if target.is_empty() {
        return error("Examine what?");
    }
    // A universe keeps the library it was created with: before 0.6 the text
    // was called `description`
    execute_lua_with_args(
        state,
        universe_id,
        account_id,
        "local pid, target = ...; local r = Commands.look(pid, target); \
         return r.message or r.description",
        vec![player_id.to_string(), target.to_string()],
    )
    .await
}

/// What a player's own numbers are right now
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Vitals {
    pub hp: i32,
    pub max_hp: i32,
    pub xp: i64,
    pub credits: i64,
}

/// Read a player's numbers from the tables
pub async fn vitals(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    player: &Object,
) -> Vitals {
    let fighter = Combatant::from_object(player, PLAYER_DEFAULT_HP);
    let account = Holder::Account(account_id.to_string());
    Vitals {
        hp: fighter.hp,
        max_hp: fighter.max_hp,
        xp: player
            .properties
            .get("xp")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        credits: state
            .credits
            .balance(universe_id, &account)
            .await
            .unwrap_or(0),
    }
}

/// score: the player's numbers, gear and effects
pub async fn score(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    player_id: &str,
) -> ServerMessage {
    let Ok(Some(player)) = state.object_store.get(universe_id, player_id).await else {
        return error("You have no body.");
    };
    let v = vitals(state, universe_id, account_id, &player).await;
    let gear = super::equipment::equipped(state, universe_id, player_id).await;
    let armor_class = Combatant::from_object(&player, PLAYER_DEFAULT_HP)
        .armor_class
        .saturating_add(super::equipment::armor_bonus(&gear));
    let weapon = super::equipment::weapon(&gear)
        .and_then(|w| w.get_string("name"))
        .unwrap_or("bare hands");

    let mut lines = vec![
        player.get_string("name").unwrap_or("Someone").to_string(),
        format!("  Health: {} of {}", v.hp, v.max_hp),
        format!("  Experience: {}", v.xp),
        format!("  Credits: {}", v.credits),
        format!("  Armor class: {}", armor_class),
        format!("  Weapon: {}", weapon),
    ];
    let effects = state.effects.get(universe_id, player_id).await;
    let active: Vec<String> = effects
        .active(crate::combat::now_ms())
        .iter()
        .map(|e| e.effect_type.to_string())
        .collect();
    if !active.is_empty() {
        lines.push(format!("  Effects: {}", active.join(", ")));
    }
    output(lines.join("\n"))
}

/// Someone playing in the universe right now
#[derive(Debug, Clone)]
pub struct OnlinePlayer {
    pub player_id: String,
    pub name: String,
}

/// Everyone connected to the universe, by name
pub async fn online_players(state: &AppState, universe_id: &str) -> Vec<OnlinePlayer> {
    let mut players = Vec::new();
    for player_id in state.connections.player_ids(universe_id).await {
        let name = display_name(state, universe_id, &player_id).await;
        players.push(OnlinePlayer { player_id, name });
    }
    players.sort_by(|a, b| a.name.cmp(&b.name));
    players
}

/// The player `word` names: their whole name, else the only name it starts
fn find_by_name<'a>(players: &'a [OnlinePlayer], word: &str) -> Option<&'a OnlinePlayer> {
    let word = word.to_lowercase();
    let exact = players.iter().find(|p| p.name.to_lowercase() == word);
    exact.or_else(|| {
        let mut starts = players
            .iter()
            .filter(|p| p.name.to_lowercase().starts_with(&word));
        let only = starts.next()?;
        starts.next().is_none().then_some(only)
    })
}

/// tell <player> <message>: a private message to anyone in the universe
pub async fn tell(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    args: &str,
) -> ServerMessage {
    let Some((who, message)) = args.split_once(char::is_whitespace) else {
        return error("Usage: tell <player> <message>");
    };
    let players = online_players(state, universe_id).await;
    let Some(target) = find_by_name(&players, who) else {
        return error(format!("There is no player called '{}' here now.", who));
    };
    if target.player_id == player_id {
        return output("You mutter to yourself.".to_string());
    }
    let message = message.trim();
    let sender = display_name(state, universe_id, player_id).await;
    let heard = output(format!("{} tells you: {}", sender, message));
    state
        .connections
        .send_to_player(universe_id, &target.player_id, heard)
        .await;
    output(format!("You tell {}: {}", target.name, message))
}

/// emote <action>: "Ann waves.", seen by everyone in the room
pub async fn emote(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    action: &str,
) -> ServerMessage {
    if action.is_empty() {
        return error("Emote what?");
    }
    let Some(room_id) = state.connections.get_room_id(universe_id, player_id).await else {
        return output("You are nowhere.".to_string());
    };
    let name = display_name(state, universe_id, player_id).await;
    let seen = output(format!("{} {}", name, action));
    state
        .connections
        .broadcast_room_except(universe_id, &room_id, Some(player_id), seen.clone())
        .await;
    seen
}

/// Whether the universe lets players shout (config `shout`: on or off)
async fn shouting_allowed(state: &AppState, universe_id: &str) -> bool {
    let universe = state.object_store.get_universe(universe_id).await;
    let Ok(Some(universe)) = universe else {
        return false;
    };
    universe.config.get("shout").and_then(Value::as_str) != Some("off")
}

/// shout <message>: heard by everyone in the universe
pub async fn shout(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    message: &str,
) -> ServerMessage {
    if message.is_empty() {
        return error("Shout what?");
    }
    if !shouting_allowed(state, universe_id).await {
        return error("Nobody can shout in this world.");
    }
    let name = display_name(state, universe_id, player_id).await;
    let heard = output(format!("{} shouts: {}", name, message));
    for other in state.connections.player_ids(universe_id).await {
        if other != player_id {
            state
                .connections
                .send_to_player(universe_id, &other, heard.clone())
                .await;
        }
    }
    output(format!("You shout: {}", message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn players(names: &[&str]) -> Vec<OnlinePlayer> {
        names
            .iter()
            .map(|name| OnlinePlayer {
                player_id: format!("/players/{}", name),
                name: name.to_string(),
            })
            .collect()
    }

    fn found<'a>(players: &'a [OnlinePlayer], word: &str) -> Option<&'a str> {
        find_by_name(players, word).map(|p| p.name.as_str())
    }

    #[test]
    fn a_whole_name_beats_a_longer_one() {
        let all = players(&["Anna", "ann", "bob"]);
        assert_eq!(found(&all, "ANN"), Some("ann"));
    }

    #[test]
    fn a_prefix_must_be_unambiguous() {
        let all = players(&["anna", "andy", "bob"]);
        assert_eq!(found(&all, "b"), Some("bob"));
        assert_eq!(found(&all, "an"), None);
        assert_eq!(found(&all, "zed"), None);
    }
}
