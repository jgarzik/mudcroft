//! Account scenario tests
//!
//! Changing one's password, and what that ends.

use crate::harness::{Role, TestClient, TestServer};
use serde_json::json;

async fn player(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    let role = Role::Player { username };
    let mut c = server.connect_as(role).await.expect("connect");
    c.drain().await;
    c
}

fn change(current: &str, new: &str) -> serde_json::Value {
    json!({"current_password": current, "new_password": new})
}

async fn login_status(server: &TestServer, username: &str, password: &str) -> u16 {
    let body = json!({"username": username, "password": password});
    let response = server.post("/auth/login", &body).await.expect("login");
    response.status().as_u16()
}

#[tokio::test]
async fn test_change_password_ends_other_logins() {
    let server = TestServer::start().await.expect("server");
    let mut ann = player(&server, "pw_ann").await;
    let mut bob = player(&server, "pw_bob").await;
    let old = ann.auth_token().to_string();

    let change = change(Role::password(), "a-new-password");
    let (status, body) = server.call("POST", "/auth/password", &old, change).await;
    assert_eq!(status, 200, "{body}");
    let new = body["token"].as_str().expect("a new token");
    assert_ne!(new, old);

    // The open session ends and says why; nobody else's does
    let kicked = ann.expect("kicked").await.expect("told");
    assert!(kicked["message"].as_str().unwrap().contains("password"));
    assert!(ann.expect_any().await.is_err(), "the session goes on");
    bob.command("say still here").await.unwrap();
    bob.expect_output_containing("still here").await.unwrap();

    // Only the new token and the new password work
    let list = |token: String| {
        let server = &server;
        async move {
            server
                .call("GET", "/universe/list", &token, json!({}))
                .await
                .0
        }
    };
    assert_eq!(list(old).await, 401);
    assert_eq!(list(new.to_string()).await, 200);
    assert_eq!(login_status(&server, "pw_ann", Role::password()).await, 401);
    assert_eq!(login_status(&server, "pw_ann", "a-new-password").await, 200);
}

#[tokio::test]
async fn test_change_password_refusals() {
    let server = TestServer::start_with_args(true, &["--auth-limit", "6"])
        .await
        .expect("server");
    let mut ann = player(&server, "pw_careful").await;
    let token = ann.auth_token().to_string();
    let call = |token: String, body| {
        let server = &server;
        async move { server.call("POST", "/auth/password", &token, body).await }
    };

    let (status, _) = call("nonsense".into(), change(Role::password(), "long-enough")).await;
    assert_eq!(status, 401);
    let (status, body) = call(token.clone(), change(Role::password(), "tiny")).await;
    assert_eq!(status, 400, "{body}");

    // Wrong guesses run out, so a stolen token does not give the password
    for _ in 0..6 {
        let (status, body) = call(token.clone(), change("a-guess", "long-enough")).await;
        assert_eq!(status, 403, "{body}");
    }
    let (status, _) = call(token.clone(), change("a-guess", "long-enough")).await;
    assert_eq!(status, 429);

    // Nothing happened to the account
    ann.command("say fine").await.unwrap();
    ann.expect_output_containing("fine").await.unwrap();
}

/// "Ann" cannot register beside "ann" and pass for them
#[tokio::test]
async fn test_names_differ_by_more_than_case() {
    let server = TestServer::start().await.expect("server");
    let register = |name: &'static str| {
        let server = &server;
        async move {
            let body = json!({"username": name, "password": "test123"});
            let response = server.post("/auth/register", &body).await.expect("sent");
            response.status().as_u16()
        }
    };
    assert_eq!(register("case_ann").await, 201);
    assert_eq!(register("Case_Ann").await, 409);
}

async fn admin(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    let role = Role::Admin { username };
    server.connect_as(role).await.expect("connect")
}

/// The token goes in a header (a URL could end up in a proxy's log); the
/// query parameter still works
#[tokio::test]
async fn test_validate_reads_the_header() {
    let server = TestServer::start().await.expect("server");
    let username = "val_ann".to_string();
    let ann = server
        .connect_as(Role::Player { username })
        .await
        .expect("connect");
    let query = format!("/auth/validate?token={}", ann.auth_token());
    for (path, token, valid) in [
        ("/auth/validate", ann.auth_token(), true),
        ("/auth/validate", "wrong", false),
        ("/auth/validate", "", false),
    ] {
        let (status, said) = server.call("GET", path, token, json!({})).await;
        assert_eq!((status, &said["valid"]), (200, &json!(valid)), "{path}");
    }
    let said = server.get(&query).await.unwrap().text().await.unwrap();
    assert!(said.contains("val_ann"), "{said}");
}

#[tokio::test]
async fn test_registration_can_be_closed() {
    let mut server = TestServer::start().await.expect("server");
    let root = admin(&server, "reg_admin").await.auth_token().to_string();
    let ann = player(&server, "reg_ann").await.auth_token().to_string();
    let newcomer = json!({"username": "reg_new", "password": "test123"});
    let closed = json!({"registration": "closed"});

    // Only for admins
    for token in [ann.as_str(), "nonsense"] {
        let call = server.call("PUT", "/admin/settings", token, closed.clone());
        assert!([401, 403].contains(&call.await.0), "{token}");
        let call = server.call("GET", "/admin/settings", token, json!({}));
        assert!([401, 403].contains(&call.await.0), "{token}");
    }

    let call = server.call("PUT", "/admin/settings", &root, closed.clone());
    assert_eq!(call.await, (200, closed.clone()));
    let register = server.post("/auth/register", &newcomer).await.unwrap();
    assert_eq!(register.status(), 403);
    assert_eq!(
        login_status(&server, "reg_ann", Role::password()).await,
        200
    );

    // It outlives a restart, and anyone can ask
    server.restart().await.expect("restart");
    let asked = server.get("/auth/registration").await.unwrap();
    assert_eq!(asked.json::<serde_json::Value>().await.unwrap(), closed);

    let open = json!({"registration": "open"});
    let call = server.call("PUT", "/admin/settings", &root, open);
    assert_eq!(call.await.0, 200);
    let register = server.post("/auth/register", &newcomer).await.unwrap();
    assert_eq!(register.status(), 201);
}
