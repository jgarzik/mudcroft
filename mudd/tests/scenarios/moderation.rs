//! Moderation scenario tests
//!
//! Kicks, bans and password resets, and who may do them to whom.

use crate::harness::{Role, TestClient, TestServer};
use serde_json::{Value, json};

async fn join(server: &TestServer, role: Role) -> TestClient {
    let mut c = server.connect_as(role).await.expect("connect");
    c.drain().await;
    c
}

async fn player(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    join(server, Role::Player { username }).await
}

async fn admin(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    join(server, Role::Admin { username }).await
}

/// Connect again with the login the client already has; the first message
async fn first_message(server: &TestServer, universe: &str, token: &str) -> Value {
    use futures_util::StreamExt;
    let base = server.base_url().replace("http://", "ws://");
    let url = format!("{base}/ws?universe={universe}&token={token}");
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.expect("ws");
    let message = ws.next().await.expect("a message").expect("readable");
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn login(server: &TestServer, name: &str, password: &str) -> (u16, Value) {
    let body = json!({"username": name, "password": password});
    let response = server.post("/auth/login", &body).await.expect("login");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

#[tokio::test]
async fn test_kick_ends_the_session_only() {
    let server = TestServer::start().await.expect("server");
    let mut boss = admin(&server, "kick_boss").await;
    let mut rude = player(&server, "kick_rude").await;
    let world = server.universe_id().to_string();

    boss.command("kick kick_rude mind your language")
        .await
        .unwrap();
    let kicked = rude.expect("kicked").await.expect("told");
    let told = kicked["message"].as_str().unwrap();
    assert!(told.contains("mind your language"), "{told}");
    boss.expect_output_containing("You removed kick_rude")
        .await
        .unwrap();

    let back = first_message(&server, &world, rude.auth_token()).await;
    assert_eq!(back["type"], "welcome", "a kick is not a ban");
}

/// Not reading what the server sends does not put off a kick
#[tokio::test]
async fn test_kick_a_client_that_stopped_reading() {
    let server = TestServer::start().await.expect("server");
    let mut boss = admin(&server, "stall_boss").await;
    let stuck = player(&server, "stall_stuck").await;
    let world = server.universe_id().to_string();

    // More than the connection's buffers hold
    let flood = format!(
        "eval local s = string.rep('x', 400000) \
         for i = 1, 200 do game.send('{}', s) end return 'sent'",
        stuck.player_id().unwrap()
    );
    boss.command(&flood).await.unwrap();
    boss.expect_output_containing("sent").await.unwrap();
    boss.command("kick stall_stuck").await.unwrap();
    boss.expect_output_containing("You removed").await.unwrap();

    let path = format!("/universe/{world}/players");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (_, playing) = server
            .call("GET", &path, boss.auth_token(), json!({}))
            .await;
        if !playing.to_string().contains("stall_stuck") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still playing: {playing}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn test_world_ban() {
    let server = TestServer::start().await.expect("server");
    let mut boss = admin(&server, "wb_boss").await;
    let mut rude = player(&server, "wb_rude").await;
    let world = server.universe_id().to_string();
    let token = rude.auth_token().to_string();
    server
        .create_universe("elsewhere", boss.account_id())
        .await
        .unwrap();

    boss.command("ban WB_rude spam").await.unwrap();
    rude.expect("kicked").await.expect("told");
    boss.expect_output_containing("wb_rude is banned")
        .await
        .unwrap();

    // Told why over the connection; the rest of the server is open to them
    let refused = first_message(&server, &world, &token).await;
    assert_eq!(refused["type"], "kicked");
    assert!(refused["message"].as_str().unwrap().contains("spam"));
    let other = first_message(&server, "elsewhere", &token).await;
    assert_eq!(other["type"], "welcome");

    let path = format!("/universe/{world}/bans");
    let (status, bans) = server
        .call("GET", &path, boss.auth_token(), json!({}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(bans[0]["username"], "wb_rude");
    assert_eq!(bans[0]["reason"], "spam");

    boss.command("unban wb_rude").await.unwrap();
    boss.expect_output_containing("may come back")
        .await
        .unwrap();
    let back = first_message(&server, &world, &token).await;
    assert_eq!(back["type"], "welcome");
}

/// A world's owner runs it, and nothing else; its admins cannot touch each
/// other, nor get around the owner's ban over HTTP
#[tokio::test]
async fn test_moderators_stay_in_their_place() {
    let server = TestServer::start().await.expect("server");
    let owner = player(&server, "mp_owner").await;
    let aide = player(&server, "mp_aide").await;
    let peer = player(&server, "mp_peer").await;
    let guest = player(&server, "mp_guest").await;
    let root = admin(&server, "mp_root").await;
    server
        .create_universe("mp-world", owner.account_id())
        .await
        .unwrap();
    for name in [&aide, &peer] {
        sqlx::query("INSERT INTO universe_members VALUES ('mp-world', ?, 'admin')")
            .bind(name.account_id())
            .execute(server.pool())
            .await
            .unwrap();
    }
    let ban = |by: &TestClient, whom: &TestClient, method: &'static str| {
        let path = format!("/universe/mp-world/bans/{}", whom.account_id());
        let token = by.auth_token().to_string();
        let server = &server;
        async move { server.call(method, &path, &token, json!({})).await.0 }
    };

    // Not by a guest, not a peer, not a superior, not oneself
    assert_eq!(ban(&guest, &aide, "PUT").await, 403);
    assert_eq!(ban(&aide, &peer, "PUT").await, 403);
    assert_eq!(ban(&aide, &owner, "PUT").await, 403);
    assert_eq!(ban(&aide, &aide, "PUT").await, 403);
    assert_eq!(ban(&owner, &root, "PUT").await, 403);
    assert_eq!(ban(&aide, &guest, "PUT").await, 204);

    // The owner's word is final: no way back in through the API
    assert_eq!(ban(&owner, &aide, "PUT").await, 204);
    assert_eq!(ban(&aide, &aide, "DELETE").await, 403);
    assert_eq!(ban(&aide, &guest, "DELETE").await, 403);
    assert_eq!(ban(&peer, &aide, "DELETE").await, 403, "a peer's favor");
    assert_eq!(ban(&owner, &aide, "DELETE").await, 204);
    assert_eq!(ban(&owner, &aide, "DELETE").await, 404);

    // Owning a world gives nothing on the server or in other worlds
    let guest_id = guest.account_id();
    let elsewhere = format!("/universe/{}/bans/{guest_id}", server.universe_id());
    for (method, path) in [
        ("PUT", elsewhere),
        ("PUT", format!("/admin/accounts/{guest_id}/ban")),
        ("DELETE", format!("/admin/accounts/{guest_id}/ban")),
        ("POST", format!("/admin/accounts/{guest_id}/password")),
        ("GET", "/admin/accounts".to_string()),
    ] {
        let body = json!({"new_password": "stolen-account"});
        let (status, _) = server.call(method, &path, owner.auth_token(), body).await;
        assert_eq!(status, 403, "{method} {path}");
    }
}

/// For players these are no commands at all (a world may have its own `kick`)
#[tokio::test]
async fn test_moderation_commands_are_for_admins() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "mc_ann").await;
    let mut bob = player(&server, "mc_bob").await;
    for verb in ["kick", "ban", "unban"] {
        ann.command(&format!("{verb} mc_bob")).await.unwrap();
        ann.expect_output_containing("Unknown command")
            .await
            .expect("refused");
    }
    bob.command("say still here").await.unwrap();
    bob.expect_output_containing("still here").await.unwrap();
}

#[tokio::test]
async fn test_server_ban() {
    let server = TestServer::start().await.expect("server");
    let root = admin(&server, "sb_root").await;
    let peer = admin(&server, "sb_peer").await;
    let mut rude = player(&server, "sb_rude").await;
    let path = format!("/admin/accounts/{}/ban", rude.account_id());
    let why = json!({"reason": "cheating"});

    let (status, body) = server
        .call("PUT", &path, root.auth_token(), why.clone())
        .await;
    assert_eq!(status, 204, "{body}");
    rude.expect("kicked").await.expect("told");

    // The old login is dead, and only the right password learns why
    let (status, _) = server
        .call("GET", "/universe/list", rude.auth_token(), json!({}))
        .await;
    assert_eq!(status, 401);
    let (status, body) = login(&server, "sb_rude", Role::password()).await;
    assert_eq!(status, 403);
    assert!(body["error"].as_str().unwrap().contains("cheating"));
    let (status, body) = login(&server, "sb_rude", "a-guess").await;
    assert_eq!(status, 401);
    assert!(!body["error"].as_str().unwrap().contains("ban"));

    // Seen in the account list; names match in any case
    let (_, page) = server
        .call(
            "GET",
            "/admin/accounts?query=SB_RU",
            root.auth_token(),
            json!({}),
        )
        .await;
    assert_eq!(page["accounts"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["accounts"][0]["banned"], "cheating");
    assert_eq!(page["more"], false);

    // Admins cannot ban each other
    let other = format!("/admin/accounts/{}/ban", peer.account_id());
    let (status, _) = server.call("PUT", &other, root.auth_token(), why).await;
    assert_eq!(status, 403);

    let (status, _) = server
        .call("DELETE", &path, root.auth_token(), json!({}))
        .await;
    assert_eq!(status, 204);
    assert_eq!(login(&server, "sb_rude", Role::password()).await.0, 200);
}

#[tokio::test]
async fn test_admin_resets_a_password() {
    let server = TestServer::start().await.expect("server");
    let root = admin(&server, "rp_root").await;
    let mut lost = player(&server, "rp_lost").await;
    let path = format!("/admin/accounts/{}/password", lost.account_id());
    let reset = |password: &str| {
        let body = json!({"new_password": password});
        server.call("POST", &path, root.auth_token(), body)
    };

    assert_eq!(reset("tiny").await.0, 400);
    assert_eq!(reset("found-again").await.0, 204);
    lost.expect("kicked").await.expect("told");
    assert_eq!(login(&server, "rp_lost", Role::password()).await.0, 401);
    assert_eq!(login(&server, "rp_lost", "found-again").await.0, 200);

    let own = format!("/admin/accounts/{}/password", root.account_id());
    let body = json!({"new_password": "not-this-way"});
    let (status, _) = server.call("POST", &own, root.auth_token(), body).await;
    assert_eq!(status, 403, "changing your own needs the current one");
}
