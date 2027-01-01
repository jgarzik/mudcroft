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

/// The object's name in lower case, if it has one
fn lower_name(object: &Object) -> Option<String> {
    object.get_string("name").map(str::to_lowercase)
}

/// What a player can see: the room's contents as the room view shows them
/// (without the bodies of players who left), then what they carry
async fn visible_things(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
) -> anyhow::Result<Vec<Object>> {
    let mut things = Vec::new();
    if let Some(room_id) = state.connections.get_room_id(universe_id, player_id).await {
        let contents = state
            .object_store
            .scene_contents(universe_id, &room_id)
            .await?;
        let classes = state.classes.read().await;
        things.extend(
            contents
                .into_iter()
                .filter(|(o, online)| *online || !classes.is_a(universe_id, &o.class, "player"))
                .map(|(object, _)| object),
        );
    }
    let carried = state.object_store.get_contents(universe_id, player_id);
    things.extend(carried.await?);
    Ok(things)
}

/// The thing `name` means: an exact name first, else part of one (never
/// the looker's own)
fn pick_thing<'a>(things: &'a [Object], name: &str, looker: &str) -> Option<&'a Object> {
    let wanted = name.to_lowercase();
    things
        .iter()
        .find(|o| lower_name(o).as_ref() == Some(&wanted))
        .or_else(|| {
            things
                .iter()
                .filter(|o| o.id != looker)
                .find(|o| lower_name(o).is_some_and(|n| n.contains(&wanted)))
        })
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
    let myself = ["me", "myself", "self"].contains(&target.to_lowercase().as_str());
    let found = if myself {
        state.object_store.get(universe_id, player_id).await
    } else {
        visible_things(state, universe_id, player_id)
            .await
            .map(|things| pick_thing(&things, target, player_id).cloned())
    };
    let Ok(Some(thing)) = found else {
        return error("You don't see that here.");
    };
    describe(state, universe_id, account_id, player_id, &thing).await
}

/// Describe a thing with the universe's library. That library is its own:
/// it may be an older one (which looks by name and calls the text
/// `description`) or have no Commands.look at all.
async fn describe(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    player_id: &str,
    thing: &Object,
) -> ServerMessage {
    let name = thing.get_string("name").unwrap_or(&thing.class);
    let description = thing
        .get_string("description")
        .filter(|text| !text.is_empty())
        .unwrap_or("You see nothing special.");
    let plain = format!("{}\n{}", name, description);
    execute_lua_with_args(
        state,
        universe_id,
        account_id,
        "local pid, name, id, plain = ...; \
         local look = type(Commands) == 'table' and Commands.look; \
         local r = look and look(pid, name, id); \
         return type(r) == 'table' and (r.message or r.description) or plain",
        vec![
            player_id.to_string(),
            name.to_string(),
            thing.id.clone(),
            plain,
        ],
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

/// Longest message one player can send others, in characters
const MAX_SPEECH_CHARS: usize = 500;

/// What a player says, as a single line: no line breaks or control
/// characters that could pass for other output
pub fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Check a message meant for others; `ask` is the reply to an empty one
fn speech(text: &str, ask: &str) -> Result<String, String> {
    if text.chars().count() > MAX_SPEECH_CHARS {
        return Err(format!(
            "That is too long: at most {} characters.",
            MAX_SPEECH_CHARS
        ));
    }
    let line = one_line(text);
    if line.is_empty() {
        return Err(ask.to_string());
    }
    Ok(line)
}

/// say <message>: heard by everyone in the room
pub async fn say(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    message: &str,
) -> ServerMessage {
    let message = match speech(message, "Say what?") {
        Ok(message) => message,
        Err(refusal) => return error(refusal),
    };
    if let Some(room_id) = state.connections.get_room_id(universe_id, player_id).await {
        let speaker = display_name(state, universe_id, player_id).await;
        let heard = output(format!("{} says: {}", speaker, message));
        state
            .connections
            .broadcast_room_except(universe_id, &room_id, Some(player_id), heard)
            .await;
    }
    output(format!("You say: {}", message))
}

/// The player called `name`: exactly, else the only one whose name differs
/// just in case. Never a longer name, as the one meant may be offline.
fn find_by_name<'a>(players: &'a [OnlinePlayer], name: &str) -> Option<&'a OnlinePlayer> {
    players.iter().find(|p| p.name == name).or_else(|| {
        let mut matches = players.iter().filter(|p| p.name.eq_ignore_ascii_case(name));
        let only = matches.next()?;
        matches.next().is_none().then_some(only)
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
    let message = match speech(message, "Tell them what?") {
        Ok(message) => message,
        Err(refusal) => return error(refusal),
    };
    let players = online_players(state, universe_id).await;
    let Some(target) = find_by_name(&players, who) else {
        return error(format!("There is no player called '{}' here now.", who));
    };
    if target.player_id == player_id {
        return output("You mutter to yourself.".to_string());
    }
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
    let action = match speech(action, "Emote what?") {
        Ok(action) => action,
        Err(refusal) => return error(refusal),
    };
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
    let message = match speech(message, "Shout what?") {
        Ok(message) => message,
        Err(refusal) => return error(refusal),
    };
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
    fn names_match_exactly_or_by_case_alone() {
        let all = players(&["Ann", "ann", "Bob"]);
        assert_eq!(found(&all, "ann"), Some("ann"));
        assert_eq!(found(&all, "ANN"), None, "two players differ by case");
        assert_eq!(found(&all, "bob"), Some("Bob"));
        assert_eq!(found(&all, "bo"), None, "a prefix is someone else");
    }

    #[test]
    fn speech_stays_on_one_line() {
        assert_eq!(
            one_line(" hi\r\n\u{1b}[2J  you\u{2028}there "),
            "hi [2J you there"
        );
        assert_eq!(one_line("\n\t"), "");
    }
}
