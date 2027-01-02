//! Player lifecycle scenario tests
//!
//! Tests for persistent player objects, safe zones, disconnect handling,
//! and reconnect grace period.

use crate::harness::{Role, TestServer};
use std::time::Duration;

/// Test: Player object is created on first connect
#[tokio::test]
async fn test_player_object_created() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "lifecycle_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    // Drain initial room messages
    wizard.drain().await;

    // Player should have a player_id starting with /players/p-
    let player_id = wizard.player_id().expect("should have player_id");
    assert!(
        player_id.starts_with("/players/p-"),
        "Player ID should be persistent path: {}",
        player_id
    );

    // Verify player object exists via eval
    wizard
        .command(&format!(
            r#"eval local p = game.get_object("{}"); return p and p.class or "nil""#,
            player_id
        ))
        .await
        .expect("eval failed");

    // Use expect("output") to skip echo messages
    let msg = wizard.expect("output").await.expect("no output response");
    let text = msg["text"].as_str().unwrap_or("");
    assert_eq!(
        text, "player",
        "Player object should exist with class 'player'"
    );

    wizard.close().await.ok();
}

/// Test: Same account reconnects to same player object
#[tokio::test]
async fn test_player_object_persistence() {
    let server = TestServer::start().await.expect("Failed to start server");

    // First connection
    let mut wizard1 = server
        .connect_as(Role::Wizard {
            username: "persist_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    let player_id_1 = wizard1
        .player_id()
        .expect("should have player_id")
        .to_string();
    wizard1.close().await.ok();

    // Wait a moment then reconnect
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Second connection with same username
    let mut wizard2 = server
        .connect_as(Role::Wizard {
            username: "persist_wiz".to_string(),
        })
        .await
        .expect("Failed to reconnect as wizard");

    let player_id_2 = wizard2
        .player_id()
        .expect("should have player_id")
        .to_string();

    assert_eq!(
        player_id_1, player_id_2,
        "Same account should get same player object"
    );

    wizard2.close().await.ok();
}

/// Test: Disconnect in portal room (safe zone) preserves inventory
#[tokio::test]
async fn test_disconnect_in_portal_preserves_inventory() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "portal_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    // Drain welcome and room messages
    wizard.drain().await;

    // Pick up sword (entrance is the universe portal = safe zone)
    wizard.command("take sword").await.expect("take failed");
    let msg = wizard.expect("output").await.expect("no take response");

    let take_text = msg["text"].as_str().unwrap_or("").to_lowercase();
    if msg["type"].as_str() == Some("error") || take_text.contains("player not found") {
        panic!("take command failed: {}", take_text);
    }

    // Verify sword in inventory
    wizard.command("inventory").await.expect("inventory failed");
    let inv_msg = wizard.expect("output").await.expect("no inv response");
    let inv_text = inv_msg["text"].as_str().unwrap_or("").to_lowercase();

    if !inv_text.contains("sword") && !inv_text.contains("rusty") {
        panic!("Sword not in inventory after take: {}", inv_text);
    }

    // Disconnect
    wizard.close().await.ok();

    // Wait for grace period to expire (5 seconds + buffer)
    tokio::time::sleep(Duration::from_secs(6)).await;

    // Reconnect
    let mut wizard2 = server
        .connect_as(Role::Wizard {
            username: "portal_wiz".to_string(),
        })
        .await
        .expect("Failed to reconnect");

    wizard2.drain().await;

    // Check inventory - should still have sword (was in safe zone)
    wizard2
        .command("inventory")
        .await
        .expect("inventory failed");
    let inv_msg2 = wizard2.expect("output").await.expect("no inv response");
    let inv_text2 = inv_msg2["text"].as_str().unwrap_or("").to_lowercase();

    assert!(
        inv_text2.contains("sword") || inv_text2.contains("rusty"),
        "Should still have sword after disconnect in portal: {}",
        inv_text2
    );

    wizard2.close().await.ok();
}

/// Test: Disconnect outside safe zone drops inventory
#[tokio::test]
async fn test_disconnect_outside_safezone_drops_inventory() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "unsafe_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    wizard.drain().await;

    // Pick up sword at entrance
    wizard.command("take sword").await.expect("take failed");
    let msg = wizard.expect("output").await.expect("no take response");

    let take_text = msg["text"].as_str().unwrap_or("").to_lowercase();
    if msg["type"].as_str() == Some("error") || take_text.contains("player not found") {
        panic!("take command failed: {}", take_text);
    }

    // Move to narrow passage (not a portal, not a workroom)
    wizard.command("north").await.expect("north failed");
    let _room = wizard.expect("room").await.expect("no room");

    // Disconnect
    wizard.close().await.ok();

    // Wait for grace period to expire
    tokio::time::sleep(Duration::from_secs(6)).await;

    // Reconnect
    let mut wizard2 = server
        .connect_as(Role::Wizard {
            username: "unsafe_wiz".to_string(),
        })
        .await
        .expect("Failed to reconnect");

    wizard2.drain().await;

    // Check inventory - should be empty (was outside safe zone)
    wizard2
        .command("inventory")
        .await
        .expect("inventory failed");
    let inv_msg = wizard2.expect("output").await.expect("no inv response");
    let inv_text = inv_msg["text"].as_str().unwrap_or("").to_lowercase();

    assert!(
        !inv_text.contains("sword") && !inv_text.contains("rusty"),
        "Should NOT have sword after disconnect outside safe zone: {}",
        inv_text
    );

    // Sword should be in the narrow passage now
    wizard2
        .command("goto /rooms/narrow-passage")
        .await
        .expect("goto failed");
    let room_msg = wizard2.expect("room").await.expect("no room");
    let contents = room_msg["contents"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
        .to_lowercase();

    assert!(
        contents.contains("sword") || contents.contains("rusty"),
        "Sword should be dropped in narrow passage: {}",
        contents
    );

    wizard2.close().await.ok();
}

/// Test: Reconnect within grace period cancels inventory drop
#[tokio::test]
async fn test_reconnect_grace_period() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "grace_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    wizard.drain().await;

    // Pick up sword
    wizard.command("take sword").await.expect("take failed");
    let msg = wizard.expect("output").await.expect("no take response");

    let take_text = msg["text"].as_str().unwrap_or("").to_lowercase();
    if msg["type"].as_str() == Some("error") || take_text.contains("player not found") {
        panic!("take command failed: {}", take_text);
    }

    // Move to unsafe zone
    wizard.command("north").await.expect("north failed");
    let _room = wizard.expect("room").await.expect("no room");

    // Disconnect
    wizard.close().await.ok();

    // Reconnect WITHIN grace period (less than 5 seconds)
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut wizard2 = server
        .connect_as(Role::Wizard {
            username: "grace_wiz".to_string(),
        })
        .await
        .expect("Failed to reconnect");

    wizard2.drain().await;

    // Check inventory - should still have sword (reconnected in time)
    wizard2
        .command("inventory")
        .await
        .expect("inventory failed");
    let inv_msg = wizard2.expect("output").await.expect("no inv response");
    let inv_text = inv_msg["text"].as_str().unwrap_or("").to_lowercase();

    assert!(
        inv_text.contains("sword") || inv_text.contains("rusty"),
        "Should still have sword after quick reconnect: {}",
        inv_text
    );

    wizard2.close().await.ok();
}

/// Test: Workroom is a safe zone
#[tokio::test]
async fn test_workroom_is_safe_zone() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "workroom_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    let player_id = wizard
        .player_id()
        .expect("should have player_id")
        .to_string();
    wizard.drain().await;

    // Create a workroom
    wizard
        .command(r#"create room /d/workrooms/wiz-room "Wizard's Workroom""#)
        .await
        .expect("create failed");
    let _create_msg = wizard.expect("output").await.expect("no create response");

    // Set workroom_id on player
    wizard
        .command(&format!(
            r#"eval return game.update_object("{}", {{workroom_id = "/d/workrooms/wiz-room"}})"#,
            player_id
        ))
        .await
        .expect("set workroom failed");
    let _update_msg = wizard.expect("output").await.expect("no update response");

    // Pick up sword
    wizard.command("take sword").await.expect("take failed");
    let msg = wizard.expect("output").await.expect("no take response");

    let take_text = msg["text"].as_str().unwrap_or("").to_lowercase();
    if msg["type"].as_str() == Some("error") || take_text.contains("player not found") {
        panic!("take command failed: {}", take_text);
    }

    // Go to workroom
    wizard
        .command("goto /d/workrooms/wiz-room")
        .await
        .expect("goto failed");
    let _room = wizard.expect("room").await.expect("no room");

    // Disconnect
    wizard.close().await.ok();

    // Wait for grace period
    tokio::time::sleep(Duration::from_secs(6)).await;

    // Reconnect
    let mut wizard2 = server
        .connect_as(Role::Wizard {
            username: "workroom_wiz".to_string(),
        })
        .await
        .expect("Failed to reconnect");

    wizard2.drain().await;

    // Check inventory - should still have sword (workroom is safe)
    wizard2
        .command("inventory")
        .await
        .expect("inventory failed");
    let inv_msg = wizard2.expect("output").await.expect("no inv response");
    let inv_text = inv_msg["text"].as_str().unwrap_or("").to_lowercase();

    assert!(
        inv_text.contains("sword") || inv_text.contains("rusty"),
        "Should still have sword after disconnect in workroom: {}",
        inv_text
    );

    wizard2.close().await.ok();
}

/// Test: Safe zone tracking updates last_safe_location
#[tokio::test]
async fn test_safe_zone_tracking() {
    let server = TestServer::start().await.expect("Failed to start server");

    let mut wizard = server
        .connect_as(Role::Wizard {
            username: "tracking_wiz".to_string(),
        })
        .await
        .expect("Failed to connect as wizard");

    let player_id = wizard
        .player_id()
        .expect("should have player_id")
        .to_string();
    wizard.drain().await;

    // Set last_safe_location manually via eval
    wizard
        .command(&format!(
            r#"eval return game.update_object("{}", {{last_safe_location = "/rooms/cave-entrance"}})"#,
            player_id
        ))
        .await
        .expect("set location failed");
    wizard.expect("output").await.expect("no set response");

    // Check last_safe_location is set to entrance (which is the universe portal)
    // Note: properties go into p.metadata, not root level
    wizard
        .command(&format!(
            r#"eval local p = game.get_object("{}"); return (p.metadata and p.metadata.last_safe_location) or "none""#,
            player_id
        ))
        .await
        .expect("eval failed");

    let msg = wizard.expect("output").await.expect("no output response");
    let last_safe = msg["text"].as_str().unwrap_or("");

    assert_eq!(
        last_safe, "/rooms/cave-entrance",
        "last_safe_location should be entrance: {}",
        last_safe
    );

    wizard.close().await.ok();
}

/// Who is online is recorded, so a player whose server died (a crash, or a
/// primary that stepped down) is still handled as disconnected once the
/// next primary has given them time to come back
#[tokio::test]
async fn test_disconnect_handled_after_crash() {
    let mut server = TestServer::start().await.expect("server");
    let pl = server
        .connect_as(Role::Player {
            username: "crash_victim".into(),
        })
        .await
        .unwrap();
    let player_id = pl.player_id().unwrap().to_string();
    let pool = server.pool().clone();
    let universe = server.universe_id().to_string();
    let online = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM online_players WHERE universe_id = ? AND player_id = ?",
        )
        .bind(&universe)
        .bind(&player_id)
        .fetch_one(&pool)
        .await
        .unwrap_or(-1)
    };
    assert_eq!(online().await, 1, "recorded as online");

    server.stop(); // SIGKILL: no disconnect handling
    drop(pl);
    server.start_again().await.expect("restart");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    while tokio::time::Instant::now() < deadline && online().await != 0 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(
        online().await,
        0,
        "handled as disconnected after the restart"
    );
    let log = std::fs::read_to_string(&server.log_path).unwrap();
    assert!(log.contains("disconnected"), "{}", log);
}

/// A restart costs nobody their things: players have time to come back,
/// whose clients wait longer between tries the longer the server is away
#[tokio::test]
async fn test_restart_keeps_what_players_carry() {
    let mut server = TestServer::start().await.expect("server");
    let role = Role::Wizard {
        username: "carrier".to_string(),
    };
    let mut player = server.connect_as(role.clone()).await.expect("connect");
    let player_id = player.player_id().expect("player id").to_string();
    player.drain().await;
    player.command("take sword").await.expect("take");
    player.expect("output").await.expect("taken");
    // (the spawn room is safe anyway)
    player.command("north").await.expect("north");
    player.expect("room").await.expect("another room");
    let carried = "SELECT COUNT(*) FROM objects WHERE universe_id = ? AND parent_id = ?";
    let pool = server.pool().clone();
    let universe = server.universe_id().to_string();
    let things = || async {
        let count = sqlx::query_scalar::<_, i64>(carried);
        let count = count.bind(&universe).bind(&player_id);
        count.fetch_one(&pool).await.expect("count")
    };
    assert_eq!(things().await, 1);

    server.stop();
    drop(player);
    server.start_again().await.expect("restart");
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(things().await, 1, "still there when they reconnect");
}

/// A player whose machine lost its power or its network closes nothing. They
/// do not stand in the world for good; one who only says nothing does.
#[tokio::test]
async fn test_silent_connection_is_dropped() {
    let server = TestServer::start_with_args(true, &["--ping-every", "1"]);
    let server = server.await.expect("server");
    let connect = async |name: &str| {
        let username = name.to_string();
        let player = server.connect_as(Role::Player { username });
        player.await.expect("connect")
    };
    let gone = connect("gone").await; // (does not even answer pings)
    let mut quiet = connect("quiet").await;
    let online = async |player: &str| {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM online_players WHERE universe_id = ? AND player_id = ?",
        );
        let count = count.bind(server.universe_id()).bind(player);
        count.fetch_one(server.pool()).await.expect("count")
    };
    let gone_id = gone.player_id().expect("player id");
    assert_eq!(online(gone_id).await, 1);

    quiet.outputs_within(Duration::from_secs(11)).await;
    assert_eq!(online(gone_id).await, 0, "the silent one is gone");
    let quiet_id = quiet.player_id().expect("player id").to_string();
    assert_eq!(online(&quiet_id).await, 1, "the quiet one is not");
    quiet.command("look").await.expect("still connected");
    quiet.expect("echo").await.expect("still connected");
}
