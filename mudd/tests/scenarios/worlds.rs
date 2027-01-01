//! World (universe) scenario tests
//!
//! Creating a universe in one call, and deleting one.

use crate::harness::{Role, TestClient, TestServer};
use serde_json::{Value, json};

const CAVE: &str = "/rooms/cave-entrance";

async fn player(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    let role = Role::Player { username };
    server.connect_as(role).await.expect("connect")
}

async fn admin(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    let role = Role::Admin { username };
    server.connect_as(role).await.expect("connect")
}

/// The ids in the universe list, with the caller's level in each
async fn worlds(server: &TestServer, token: &str) -> Vec<(String, String)> {
    let (status, list) = server.call("GET", "/universe/list", token, json!({})).await;
    assert_eq!(status, 200, "{list}");
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let items = list.as_array().unwrap().iter();
    items
        .map(|w| (text(&w["id"]), text(&w["access_level"])))
        .collect()
}

#[tokio::test]
async fn test_create_a_world_with_its_script() {
    let server = TestServer::start().await.expect("server");
    let root = admin(&server, "cw_root").await;
    let body = json!({"id": "cw-cave", "name": "Cave",
        "script": "cave_adventure.lua", "portal": CAVE});
    let (status, made) = server
        .call("POST", "/universe/create", root.auth_token(), body)
        .await;
    assert_eq!(status, 201, "{made}");
    assert!(made["script_result"].is_string(), "{made}");

    // Ready to play, and owned by whoever made it
    let username = "cw_ann".to_string();
    let mut ann = server
        .connect_in(Role::Player { username }, "cw-cave")
        .await
        .expect("connect");
    ann.command("look").await.unwrap();
    let room = ann.expect("room").await.expect("a room");
    assert_eq!(room["name"], "Cave Entrance", "{room}");
    let owner: String = sqlx::query_scalar("SELECT owner_id FROM universes WHERE id = 'cw-cave'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(owner, root.account_id());
}

/// A script or portal that fails leaves no half-made world
#[tokio::test]
async fn test_create_is_all_or_nothing() {
    let server = TestServer::start().await.expect("server");
    let root = admin(&server, "an_root").await;
    let attempts = [
        (json!({"script": "no-such.lua"}), "Script not found"),
        (json!({"script": "../Cargo.toml"}), "Invalid script path"),
        (
            json!({"script": "cave_adventure.lua", "portal": "/rooms/nowhere"}),
            "Room not found",
        ),
    ];
    for (extra, why) in attempts {
        let mut body = json!({"id": "an-world", "name": "W"});
        let fields = body.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        let (status, body) = server
            .call("POST", "/universe/create", root.auth_token(), body)
            .await;
        assert_eq!(status, 400, "{body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM universes WHERE id = 'an-world')
                  + (SELECT COUNT(*) FROM objects WHERE universe_id = 'an-world')",
        )
        .fetch_one(server.pool())
        .await
        .unwrap();
        assert_eq!(left, 0, "{why}");
    }
    // The name is still free
    let body = json!({"id": "an-world", "name": "W"});
    let (status, body) = server
        .call("POST", "/universe/create", root.auth_token(), body)
        .await;
    assert_eq!(status, 201, "{body}");
}

/// Ids that are also routes under /universe could never be deleted
#[tokio::test]
async fn test_route_names_are_no_world_ids() {
    let server = TestServer::start().await.expect("server");
    let root = admin(&server, "rn_root").await;
    for id in ["list", "create", "Upload"] {
        let body = json!({"id": id, "name": "Trap"});
        let (status, said) = server
            .call("POST", "/universe/create", root.auth_token(), body)
            .await;
        assert_eq!(status, 400, "{id}: {said}");
    }
}

#[tokio::test]
async fn test_delete_a_world() {
    let server = TestServer::start().await.expect("server");
    let owner = player(&server, "dw_owner").await;
    let aide = player(&server, "dw_aide").await;
    let root = admin(&server, "dw_root").await;
    server
        .create_universe("dw-world", owner.account_id())
        .await
        .unwrap();
    sqlx::query("INSERT INTO universe_members VALUES ('dw-world', ?, 'admin')")
        .bind(aide.account_id())
        .execute(server.pool())
        .await
        .unwrap();
    let script = json!({"script": "cave_adventure.lua"});
    let path = "/universe/dw-world/run_script";
    let (status, body) = server.call("POST", path, root.auth_token(), script).await;
    assert_eq!(status, 200, "{body}");
    let username = "dw_guest".to_string();
    let mut guest = server
        .connect_in(Role::Player { username }, "dw-world")
        .await
        .expect("connect");

    let list = worlds(&server, owner.auth_token()).await;
    assert!(list.contains(&("dw-world".into(), "owner".into())));
    let delete = |who: &TestClient, id: &'static str| {
        let token = who.auth_token().to_string();
        let server = &server;
        async move {
            let body = json!({"id": id});
            server
                .call("DELETE", "/universe/dw-world", &token, body)
                .await
                .0
        }
    };
    // Not for guests or its admins, and not without naming it
    assert_eq!(delete(&guest, "dw-world").await, 403);
    assert_eq!(delete(&aide, "dw-world").await, 403);
    assert_eq!(delete(&owner, "dw").await, 400);
    guest.command("say still here").await.unwrap();
    guest.expect_output_containing("still here").await.unwrap();

    assert_eq!(delete(&owner, "dw-world").await, 204);
    let kicked = guest.expect("kicked").await.expect("told");
    assert!(kicked["message"].as_str().unwrap().contains("deleted"));
    let list = worlds(&server, owner.auth_token()).await;
    assert!(!list.iter().any(|(id, _)| id == "dw-world"), "{list:?}");
    assert_eq!(delete(&root, "dw-world").await, 404);

    // The id can be used again, and nothing of the old world shows: its
    // owner and admin are nobody in the new one
    let body = json!({"id": "dw-world", "name": "Another"});
    let (status, body) = server
        .call("POST", "/universe/create", root.auth_token(), body)
        .await;
    assert_eq!(status, 201, "{body}");
    for token in [owner.auth_token(), aide.auth_token()] {
        let list = worlds(&server, token).await;
        assert!(list.contains(&("dw-world".into(), "player".into())));
    }
}
