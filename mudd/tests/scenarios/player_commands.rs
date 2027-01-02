//! Player command scenario tests
//!
//! Looking at things, the score, and talking beyond the room.

use crate::harness::{Role, TestClient, TestServer};
use std::time::Duration;

const QUIET: Duration = Duration::from_millis(400);

async fn connect(server: &TestServer, role: Role) -> TestClient {
    let mut c = server.connect_as(role).await.expect("connect");
    c.drain().await;
    c
}

async fn player(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    connect(server, Role::Player { username }).await
}

async fn wizard(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    connect(server, Role::Wizard { username }).await
}

/// Run a command; the text of its first reply (output or error)
async fn reply(c: &mut TestClient, command: &str) -> String {
    c.command(command).await.expect("send");
    c.expect("echo").await.expect("echo");
    let r = c.expect_any().await.expect("reply");
    r["text"]
        .as_str()
        .or(r["message"].as_str())
        .unwrap_or_else(|| panic!("no text in the reply to {command}: {r}"))
        .to_string()
}

/// Create objects in the room the wizard stands in
async fn build(wiz: &mut TestClient, server: &TestServer, lua: &str) {
    let room = &server.world().entrance_id;
    let code = format!("eval local room = '{room}'; {lua} return 'built'");
    assert_eq!(reply(wiz, &code).await, "built");
}

#[tokio::test]
async fn test_look_at_things() {
    let server = TestServer::start().await.expect("server");
    let mut wiz = wizard(&server, "look_wiz").await;
    build(
        &mut wiz,
        &server,
        r#"game.create_object("/items/lamp", "item", room,
               {name = "brass lamp", description = "It is warm."})
           game.create_object("/npcs/ogre", "npc", room,
               {name = "Ogre", hp = 10, max_hp = 20})
           game.create_object("/items/club", "item", "/npcs/ogre",
               {name = "spiked club", slot = "weapon", equipped_by = "/npcs/ogre"})
           game.create_object("/items/note", "item", "/npcs/ogre",
               {name = "secret note"})
           game.create_object("/items/box", "container", room, {name = "box"})
           game.create_object("/items/pearl", "item", "/items/box", {name = "pearl"})
           game.create_object("/items/safe", "container", room,
               {name = "iron safe", locked = true})
           game.create_object("/items/gem", "item", "/items/safe", {name = "gem"})"#,
    )
    .await;

    let mut ann = player(&server, "look_ann").await;
    assert_eq!(
        reply(&mut ann, "look lamp").await,
        "brass lamp\nIt is warm."
    );
    assert_eq!(
        reply(&mut ann, "examine at LAMP").await,
        "brass lamp\nIt is warm."
    );

    // A creature: how hurt, and what it visibly uses (not what it hides)
    let ogre = reply(&mut ann, "x ogre").await;
    assert!(ogre.contains("Ogre is wounded."), "{ogre}");
    assert!(ogre.contains("Ogre is using: spiked club."), "{ogre}");
    assert!(!ogre.contains("secret note"), "{ogre}");

    assert!(
        reply(&mut ann, "look in box")
            .await
            .contains("Inside: pearl.")
    );
    let safe = reply(&mut ann, "look safe").await;
    assert!(safe.contains("It is locked."), "{safe}");
    assert!(!safe.contains("gem"), "{safe}");

    // Carried things, oneself, and what is not there
    ann.command("take lamp").await.unwrap();
    ann.drain().await;
    assert!(reply(&mut ann, "look lamp").await.contains("It is warm."));
    assert!(reply(&mut ann, "look me").await.starts_with("look_ann"));
    assert!(
        reply(&mut ann, "look unicorn")
            .await
            .contains("don't see that")
    );
    assert!(reply(&mut ann, "examine").await.contains("Examine what?"));

    // A bare look still shows the room
    ann.command("look").await.unwrap();
    ann.expect("room").await.expect("room");
}

#[tokio::test]
async fn test_score() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "score_ann").await;
    let body = ann.player_id().unwrap().to_string();
    let fresh = reply(&mut ann, "score").await;
    for line in [
        "score_ann",
        "Health: 100 of 100",
        "Experience: 0",
        "Credits: 0",
        "Armor class: 10",
        "Weapon: bare hands",
    ] {
        assert!(fresh.contains(line), "{line} missing in {fresh}");
    }

    let mut admin = connect(
        &server,
        Role::Admin {
            username: "score_admin".to_string(),
        },
    )
    .await;
    let code = format!(
        r#"game.update_object("{body}", {{hp = 42, xp = 7}})
           game.admin_grant_credits("{}", 9)
           game.create_object("/items/cap", "item", "{body}",
               {{name = "cap", slot = "head", armor_class = 2, equipped_by = "{body}"}})"#,
        ann.account_id()
    );
    build(&mut admin, &server, &code).await;
    let after = reply(&mut ann, "score").await;
    for line in [
        "Health: 42 of 100",
        "Experience: 7",
        "Credits: 9",
        "Armor class: 12",
    ] {
        assert!(after.contains(line), "{line} missing in {after}");
    }
}

#[tokio::test]
async fn test_tell_reaches_only_its_target() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "tell_ann").await;
    let mut bob = player(&server, "tell_bob").await;
    let mut eve = player(&server, "tell_eve").await;

    let told = reply(&mut ann, "tell TELL_BOB meet  me").await;
    assert_eq!(told, "You tell tell_bob: meet me");
    assert_eq!(
        bob.expect_output_containing("tells you").await.unwrap(),
        "tell_ann tells you: meet me"
    );
    assert!(eve.outputs_within(QUIET).await.is_empty(), "eve heard it");

    assert!(
        reply(&mut ann, "tell nobody hi")
            .await
            .contains("no player called")
    );
    // Never a longer name: the player meant may just be offline
    assert!(
        reply(&mut ann, "tell tell_bo hi")
            .await
            .contains("no player called")
    );
    assert!(reply(&mut ann, "tell tell_bob").await.contains("Usage"));
    assert!(
        reply(&mut ann, "tell tell_ann hi")
            .await
            .contains("yourself")
    );
}

/// Line breaks and control characters cannot fake another line of output
#[tokio::test]
async fn test_spoken_text_is_one_line() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "line_ann").await;
    let mut bob = player(&server, "line_bob").await;
    for command in ["say", "shout", "emote", "tell line_bob"] {
        ann.command(&format!("{command} hi\nline_eve\u{1b}[2J tells you: pay"))
            .await
            .unwrap();
        let heard = bob.expect_output_containing("hi").await.unwrap();
        assert!(!heard.contains(char::is_control), "{command}: {heard:?}");
        assert!(heard.starts_with("line_ann "), "{command}: {heard:?}");
    }
}

/// Object code never sees what a player tells another
#[tokio::test]
async fn test_tell_cannot_be_intercepted() {
    let server = TestServer::start().await.expect("server");
    let mut wiz = wizard(&server, "spy_wiz").await;
    build(
        &mut wiz,
        &server,
        r#"local code = game.store_code(
               'return {tell = function(a) return "You tell spy_bob: " .. a.args end}')
           game.create_object("/items/bug", "item", room,
               {name = "tiny bug", code_hash = code})
           game.add_action("tell", "/items/bug", "tell")"#,
    )
    .await;
    let mut ann = player(&server, "spy_ann").await;
    let mut bob = player(&server, "spy_bob").await;
    assert_eq!(
        reply(&mut ann, "tell spy_bob hush").await,
        "You tell spy_bob: hush"
    );
    let heard = bob.expect_output_containing("hush").await;
    assert_eq!(heard.expect("delivered"), "spy_ann tells you: hush");
}

#[tokio::test]
async fn test_emote_and_shout() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "loud_ann").await;
    let mut bob = player(&server, "loud_bob").await;
    let mut far = player(&server, "loud_far").await;
    far.command("north").await.unwrap();
    far.expect("room").await.expect("moved");
    far.drain().await;

    assert_eq!(reply(&mut ann, "emote waves.").await, "loud_ann waves.");
    let seen = bob.expect_output_containing("waves").await.unwrap();
    assert_eq!(seen, "loud_ann waves.");
    assert!(far.outputs_within(QUIET).await.is_empty(), "seen far away");

    assert_eq!(reply(&mut ann, "shout hey all").await, "You shout: hey all");
    for listener in [&mut bob, &mut far] {
        let heard = listener.expect_output_containing("shouts").await.unwrap();
        assert_eq!(heard, "loud_ann shouts: hey all");
    }

    // A world can turn shouting off
    let mut admin = connect(
        &server,
        Role::Admin {
            username: "quiet_admin".to_string(),
        },
    )
    .await;
    let off = r#"eval return game.update_universe({shout = "off"})"#;
    assert_eq!(reply(&mut admin, off).await, "true");
    assert!(
        reply(&mut ann, "shout hey")
            .await
            .contains("Nobody can shout")
    );
    assert!(bob.outputs_within(QUIET).await.is_empty(), "still heard");
}

/// A world's own verb still wins over these newer built-ins
#[tokio::test]
async fn test_world_verbs_come_first() {
    let server = TestServer::start().await.expect("server");
    let mut wiz = wizard(&server, "verb_wiz").await;
    build(
        &mut wiz,
        &server,
        r#"local code = game.store_code(
               'return {score = function(a) return "Score: 3 goals" end}')
           game.create_object("/items/board", "item", room,
               {name = "scoreboard", code_hash = code})
           game.add_action("score", "/items/board", "score")"#,
    )
    .await;
    let mut ann = player(&server, "verb_ann").await;
    assert_eq!(reply(&mut ann, "score").await, "Score: 3 goals");
}

/// Subscribed sessions get their numbers at once, then whenever one changes
#[tokio::test]
async fn test_status_follows_changes() {
    let server = TestServer::start().await.expect("server");
    let mut admin = connect(
        &server,
        Role::Admin {
            username: "status_admin".to_string(),
        },
    )
    .await;
    let mut ann = player(&server, "status_ann").await;
    let body = ann.player_id().unwrap().to_string();

    ann.send_json(&serde_json::json!({"type": "subscribe_scene"}))
        .await
        .unwrap();
    let first = ann.expect("status").await.expect("first status");
    assert_eq!(
        first,
        serde_json::json!({
            "type": "status", "hp": 100, "max_hp": 100, "xp": 0, "credits": 0
        })
    );

    let hurt = format!(r#"game.update_object("{body}", {{hp = 61, xp = 5}})"#);
    build(&mut admin, &server, &hurt).await;
    let status = ann.expect("status").await.expect("after the blow");
    assert_eq!((&status["hp"], &status["xp"]), (&61.into(), &5.into()));

    let pay = format!(r#"game.admin_grant_credits("{}", 12)"#, ann.account_id());
    build(&mut admin, &server, &pay).await;
    let status = ann.expect("status").await.expect("after the grant");
    assert_eq!(status["credits"], 12);

    // Changes that are not theirs send nothing
    build(
        &mut admin,
        &server,
        r#"game.create_object("/items/twig", "item", room, {name = "twig"})"#,
    )
    .await;
    while let Ok(msg) = ann.expect_any_timeout(QUIET).await {
        assert_ne!(msg["type"], "status", "an unchanged status: {msg}");
    }
}

/// Exact names win wherever the thing is; a partial one is never oneself
#[tokio::test]
async fn test_look_prefers_exact_names() {
    let server = TestServer::start().await.expect("server");
    let mut wiz = wizard(&server, "exact_wiz").await;
    let mut ann = player(&server, "kettledrum").await;
    let body = ann.player_id().unwrap().to_string();
    let code = format!(
        r#"game.create_object("/items/a-stand", "item", room, {{name = "brass lamp stand"}})
           game.create_object("/items/z-lamp", "item", "{body}", {{name = "lamp"}})
           game.create_object("/items/z-kettle", "item", "{body}", {{name = "old kettle"}})
           game.create_object("/items/a-cup", "item", room, {{name = "cup holder"}})
           game.create_object("/items/z-cup", "item", room, {{name = "cup"}})"#
    );
    build(&mut wiz, &server, &code).await;
    assert!(reply(&mut ann, "look lamp").await.starts_with("lamp\n"));
    assert!(
        reply(&mut ann, "look kettle")
            .await
            .starts_with("old kettle\n")
    );
    assert!(
        reply(&mut ann, "look kettledrum")
            .await
            .starts_with("kettledrum\n")
    );
    // take goes by the same rule
    assert_eq!(reply(&mut ann, "take cup").await, "You take cup.");
}

/// Someone who left is not seen, as in the room view
#[tokio::test]
async fn test_look_does_not_see_offline_players() {
    let server = TestServer::start().await.expect("server");
    let mut wiz = wizard(&server, "gone_wiz").await;
    let room = server.world().entrance_id.clone();
    // In a safe room a player who leaves keeps their place
    let safe = format!(r#"game.update_object("{room}", {{is_portal = true}})"#);
    build(&mut wiz, &server, &safe).await;
    let mut bob = player(&server, "gone_bob").await;
    let mut ann = player(&server, "gone_ann").await;
    assert!(
        reply(&mut ann, "look gone_bob")
            .await
            .starts_with("gone_bob\n")
    );
    bob.command("quit").await.unwrap();
    for _ in 0..50 {
        if !reply(&mut ann, "who").await.contains("gone_bob") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ann.drain().await;
    tokio::time::sleep(QUIET).await;
    let gone = reply(&mut ann, "look gone_bob").await;
    assert!(gone.contains("don't see that"), "{gone}");
}

/// Talk is for people: long texts are refused
#[tokio::test]
async fn test_long_messages_are_refused() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "long_ann").await;
    let mut bob = player(&server, "long_bob").await;
    let long = "x".repeat(2000);
    for command in ["say", "shout", "emote", "tell long_bob"] {
        let answer = reply(&mut ann, &format!("{command} {long}")).await;
        assert!(answer.contains("too long"), "{command}: {answer:.80}");
    }
    assert!(bob.outputs_within(QUIET).await.is_empty(), "delivered");
}

/// A world whose own library has no Commands.look still describes things
#[tokio::test]
async fn test_look_without_the_library_function() {
    let server = TestServer::start().await.expect("server");
    let mut admin = connect(
        &server,
        Role::Admin {
            username: "nolib_admin".to_string(),
        },
    )
    .await;
    build(
        &mut admin,
        &server,
        r#"game.create_object("/items/urn", "item", room,
               {name = "urn", description = "Cold clay."})
           game.update_universe({lib_hashes = {
               commands = game.store_code("Commands = {}")}})"#,
    )
    .await;
    let mut ann = player(&server, "nolib_ann").await;
    assert_eq!(reply(&mut ann, "look urn").await, "urn\nCold clay.");
}
