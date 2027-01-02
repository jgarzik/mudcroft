//! Multi-node: joining, replication, restarts, refusals

use std::time::Duration;

use crate::harness::{ClusterPlayer, TestCluster};

async fn register(cluster: &TestCluster, node: usize, username: &str) -> reqwest::StatusCode {
    cluster
        .client
        .post(format!("{}/auth/register", cluster.nodes[node].base_url()))
        .json(&serde_json::json!({"username": username, "password": "testpass123"}))
        .send()
        .await
        .unwrap_or_else(|e| panic!("register on node {}: {}\n{}", node + 1, e, cluster.logs()))
        .status()
}

fn account_count(username: &str) -> String {
    format!(
        "SELECT COUNT(*) FROM accounts WHERE username = '{}'",
        username
    )
}

/// Two empty nodes join node 1: each starts from a snapshot (node 1's
/// initial data predates the log) and then follows the log
#[tokio::test]
async fn test_cluster_join_and_replicate() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    // Node 1's mudd_init data arrived by snapshot
    for node in 1..3 {
        assert_eq!(
            cluster
                .wait_for(
                    node,
                    &account_count("cluster_admin"),
                    1,
                    Duration::from_secs(20)
                )
                .await,
            1,
            "node {} has node 1's initial data",
            node + 1
        );
    }
    // A write on the leader reaches every member
    assert!(register(&cluster, 0, "replicated_hero").await.is_success());
    for node in 1..3 {
        assert_eq!(
            cluster
                .wait_for(
                    node,
                    &account_count("replicated_hero"),
                    1,
                    Duration::from_secs(20)
                )
                .await,
            1,
            "node {} has the new account",
            node + 1
        );
    }
}

/// A member that was down catches up when it restarts (no --join needed:
/// it knows its id)
#[tokio::test]
async fn test_cluster_member_restart_catches_up() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster
        .wait_for(
            2,
            &account_count("cluster_admin"),
            1,
            Duration::from_secs(20),
        )
        .await;
    cluster.stop(2);
    assert!(register(&cluster, 0, "while_away").await.is_success());
    cluster.restart(2).await.expect("restart");
    assert_eq!(
        cluster
            .wait_for(2, &account_count("while_away"), 1, Duration::from_secs(20))
            .await,
        1
    );
}

/// A node with the wrong secret is refused and exits
#[tokio::test]
async fn test_cluster_wrong_secret_refused() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let wrong = cluster.dir.path().join("wrong-secret");
    std::fs::write(&wrong, "not-the-cluster-secret-at-all").unwrap();
    let err = cluster.add_joiner(Some(&wrong)).await.expect_err("refused");
    assert!(err.to_string().contains("authentication"), "{}", err);
}

/// Members of `mudd_admin cluster status` output: (id, voter)
fn members(status: &str) -> Vec<(u64, bool)> {
    let v: serde_json::Value = serde_json::from_str(status).expect(status);
    v["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["node_id"].as_u64().unwrap(),
                m["voter"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// mudd_admin inspects the cluster through any member and removes a node
/// (through the leader); the last voter cannot be removed; a removed node
/// refuses to start again
#[tokio::test]
async fn test_cluster_admin_status_and_remove() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let (ok, status) = cluster.admin(1, &["status"]).unwrap();
    assert!(ok, "{}", status);
    assert_eq!(
        members(&status),
        vec![(1, true), (2, true), (3, true)],
        "{}",
        status
    );

    // Asked through a follower, the removal reaches the leader
    let (ok, out) = cluster.admin(1, &["remove", "3"]).unwrap();
    assert!(ok, "{}\n{}", out, cluster.logs());
    let (_, status) = cluster.admin(0, &["status"]).unwrap();
    let ids: Vec<u64> = members(&status).iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [1, 2], "{}", status);
    let (ok, out) = cluster.admin(0, &["remove", "99"]).unwrap();
    assert!(!ok && out.contains("not a member"), "{}", out);

    // The removed node cannot come back with its old id
    cluster.stop(2);
    let restarted = cluster.restart(2).await;
    let err = match restarted {
        Ok(()) => panic!("removed node restarted\n{}", cluster.logs()),
        Err(e) => e,
    };
    assert!(err.to_string().contains("was removed"), "{}", err);

    // Down to one voter, which cannot be removed
    let (ok, out) = cluster.admin(0, &["remove", "2"]).unwrap();
    assert!(ok, "{}", out);
    let (ok, out) = cluster.admin(0, &["remove", "1"]).unwrap();
    assert!(!ok && out.contains("last voter"), "{}", out);
}

/// Only the leader runs the schedulers; when it dies, the new primary
/// rebuilds them from the tables and a call_out armed before the failover
/// fires exactly once
#[tokio::test]
async fn test_cluster_call_out_survives_failover() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster
        .wait_for(
            2,
            &account_count("cluster_admin"),
            1,
            Duration::from_secs(20),
        )
        .await;
    assert_eq!(
        cluster.primaries(),
        vec![0],
        "only node 1 is primary\n{}",
        cluster.logs()
    );

    cluster
        .add_script(
            "bell.lua",
            r#"
local h = game.store_code([[return {
  arm = function(a) game.call_out(2, "ring") return "armed" end,
  ring = function(a)
    local bell = game.get_object(a.object_id)
    game.update_object(a.object_id, {rang = (bell.metadata.rang or 0) + 1})
  end,
}]])
game.create_object("/items/bell", "item", nil, {name = "bell", code_hash = h})
return game.use_object("/items/bell", "", "arm")
"#,
        )
        .unwrap();
    let base = cluster.nodes[0].base_url();
    let login: serde_json::Value = cluster
        .client
        .post(format!("{}/auth/login", base))
        .json(&serde_json::json!({"username": "cluster_admin", "password": "testpass123"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = login["token"].as_str().unwrap().to_string();
    let created = cluster
        .client
        .post(format!("{}/universe/create", base))
        .bearer_auth(&token)
        .json(&serde_json::json!({"id": "bell-world", "name": "Bells", "owner_id": login["account_id"]}))
        .send()
        .await
        .unwrap();
    assert!(
        created.status().is_success(),
        "{}",
        created.text().await.unwrap()
    );
    let ran: serde_json::Value = cluster
        .client
        .post(format!("{}/universe/bell-world/run_script", base))
        .bearer_auth(&token)
        .json(&serde_json::json!({"script": "bell.lua"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ran["result"], "armed", "{}", ran);

    // The primary dies before the bell is due
    cluster.stop(0);
    let rang = "SELECT COALESCE(json_extract(properties, '$.rang'), 0) FROM objects
                WHERE universe_id = 'bell-world' AND id = '/items/bell'";
    for node in 1..3 {
        assert_eq!(
            cluster
                .wait_for(node, rang, 1, Duration::from_secs(20))
                .await,
            1,
            "the bell rang on the new primary\n{}",
            cluster.logs()
        );
    }
    // ... once
    tokio::time::sleep(Duration::from_secs(3)).await;
    for node in 1..3 {
        assert_eq!(
            cluster
                .wait_for(node, rang, 1, Duration::from_secs(1))
                .await,
            1
        );
    }
    let primaries = cluster.primaries();
    assert!(
        primaries.contains(&0) && primaries.len() == 2,
        "exactly one survivor took over: {:?}",
        primaries
    );
}

/// A player connected to a gateway (not the primary) plays normally: their
/// account is registered through the gateway (forwarded), their session
/// runs on the primary, and they hear and are heard by a player connected
/// to the primary itself
#[tokio::test]
async fn test_gateway_play() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "gw-world").await.expect("seed");

    let (_, gw_token) = cluster
        .register(1, "via_gateway")
        .await
        .expect("register via gateway");
    let (_, pr_token) = cluster.register(0, "on_primary").await.expect("register");
    let limit = Duration::from_secs(10);
    let mut far = ClusterPlayer::connect(&cluster.nodes[1], "gw-world", &gw_token)
        .await
        .expect("connect to gateway");
    far.wait_for("Cave Entrance", limit)
        .await
        .expect("spawned via gateway");
    let mut near = ClusterPlayer::connect(&cluster.nodes[0], "gw-world", &pr_token)
        .await
        .expect("connect to primary");
    near.wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");

    far.command("say hello from the gateway").await.unwrap();
    near.wait_for("hello from the gateway", limit)
        .await
        .expect("heard on the primary");
    near.command("say hello from the primary").await.unwrap();
    far.wait_for("hello from the primary", limit)
        .await
        .expect("heard on the gateway");
    assert_eq!(
        cluster.primaries(),
        vec![0],
        "the gateway ran nothing itself"
    );

    // Leaving through the gateway ends the session on the primary too
    drop(far);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut ended = false;
    while tokio::time::Instant::now() < deadline && !ended {
        let log = std::fs::read_to_string(&cluster.nodes[0].log_path).unwrap_or_default();
        ended = log.lines().any(|l| l.contains("WebSocket disconnected"));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        ended,
        "the primary saw the player leave\n{}",
        cluster.logs()
    );
}

/// When the primary dies, a player on a gateway is told, lands in the world
/// again on the new primary, and keeps playing
#[tokio::test]
async fn test_gateway_follows_failover() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "fo-world").await.expect("seed");
    let (_, token) = cluster.register(1, "survivor").await.expect("register");
    let limit = Duration::from_secs(10);
    // A custom verb registered before the failover
    cluster
        .add_script(
            "gong.lua",
            r#"
local h = game.store_code([[return { ring = function(a) return "Ding!" end }]])
game.create_object("/items/gong", "item", "/rooms/cave-entrance", {name = "gong", fixed = true, code_hash = h})
return tostring(game.add_action("ring", "/items/gong", "ring"))
"#,
        )
        .unwrap();
    assert_eq!(
        cluster.run_script(0, "fo-world", "gong.lua").await.unwrap(),
        "true"
    );
    let mut player = ClusterPlayer::connect(&cluster.nodes[1], "fo-world", &token)
        .await
        .expect("connect to gateway");
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");

    cluster.stop(0);
    player
        .wait_for("change hands", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("{}\n{}", e, cluster.logs()));
    player
        .wait_for("Cave Entrance", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("back in the world: {}\n{}", e, cluster.logs()));
    player.command("look").await.unwrap();
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("commands work after the failover");
    // ... including the custom verb, which the new primary loaded
    player.command("ring gong").await.unwrap();
    player
        .wait_for("Ding!", limit)
        .await
        .expect("the verb survived the failover");
}

/// A primary that steps down while still running (here: removed from the
/// cluster) hands its sessions on: a player on a gateway is moved to the
/// new primary rather than disconnected
#[tokio::test]
async fn test_gateway_follows_live_step_down() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "sd-world").await.expect("seed");
    let (_, token) = cluster.register(1, "moved_on").await.expect("register");
    let limit = Duration::from_secs(10);
    let mut player = ClusterPlayer::connect(&cluster.nodes[1], "sd-world", &token)
        .await
        .expect("connect to gateway");
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");
    let (ok, out) = cluster.admin(1, &["remove", "1"]).unwrap();
    assert!(ok, "{}", out);
    player
        .wait_for("change hands", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("{}\n{}", e, cluster.logs()));
    let (_, between) = player
        .wait_for_seen("Cave Entrance", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("back in the world: {}\n{}", e, cluster.logs()));
    let repeats = between
        .iter()
        .filter(|m| m.contains("change hands"))
        .count();
    assert_eq!(repeats, 0, "told once, not per retry: {:?}", between);
}

/// A node whose certificates come from another CA cannot join (the cluster
/// is not verified), and gives up at once rather than retrying
#[tokio::test]
async fn test_cluster_other_ca_refused() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let other = cluster.dir.path().join("other-ca");
    std::fs::create_dir(&other).unwrap();
    let certs = mudd_test_certs(&other);
    let started = std::time::Instant::now();
    let err = cluster
        .add_joiner_with(Some(&certs), Some(&cluster.certs.secret.clone()))
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("certificate"), "{}", err);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "gave up promptly"
    );
}

fn mudd_test_certs(dir: &std::path::Path) -> crate::harness::ClusterCerts {
    crate::harness::make_certs(dir, "cluster-test-secret-0123456789").expect("certs")
}

/// A gateway refuses a bad token before upgrading, like the primary (401)
#[tokio::test]
async fn test_gateway_refuses_bad_token() {
    let cluster = TestCluster::start(2).await.expect("cluster");
    cluster.seed_world(0, "tok-world").await.expect("seed");
    for (i, node) in cluster.nodes.iter().enumerate() {
        let node_no = i + 1;
        let err = ClusterPlayer::connect(node, "tok-world", "not-a-real-token")
            .await
            .err()
            .unwrap_or_else(|| panic!("node {} accepted a bad token", node_no));
        assert!(err.to_string().contains("401"), "node {}: {}", node_no, err);
    }
}

/// Node ids are never reused: after node 3 is removed, the next node to
/// join gets 4 (a returning old node 3 could otherwise pass for it)
#[tokio::test]
async fn test_cluster_node_ids_not_reused() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let voters = |cluster: &TestCluster| {
        let (_, out) = cluster.admin(0, &["status"]).unwrap();
        members(&out)
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline && voters(&cluster).len() < 3 {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (ok, out) = cluster.admin(0, &["remove", "3"]).unwrap();
    assert!(ok, "{}", out);
    cluster.stop(2);
    cluster.add_joiner(None).await.expect("join");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut ids = Vec::new();
    while tokio::time::Instant::now() < deadline {
        ids = voters(&cluster)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        if ids.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(ids, vec![1, 2, 4]);
}

/// A node that crashed after being given an id, before it had any Raft
/// state, joins again on restart instead of forming a cluster of its own
#[tokio::test]
async fn test_cluster_half_joined_node_joins_again() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    cluster
        .add_joiner_after_sql("INSERT INTO raft_meta (key, value) VALUES ('node_id', '7')")
        .await
        .expect("joins");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut status = String::new();
    while tokio::time::Instant::now() < deadline {
        status = cluster.admin(1, &["status"]).unwrap().1;
        let v: serde_json::Value = serde_json::from_str(&status).unwrap_or_default();
        if v["leader"] == 1 && v["members"].as_array().is_some_and(|m| m.len() == 2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let v: serde_json::Value = serde_json::from_str(&status).expect(&status);
    assert_eq!(v["leader"], 1, "{}", status);
    assert_eq!(v["members"].as_array().unwrap().len(), 2, "{}", status);
    assert_eq!(
        cluster.primaries(),
        vec![0],
        "no second primary\n{}",
        cluster.logs()
    );
}

/// A node that could not serve does not join: the cluster would count on it
#[tokio::test]
async fn test_cluster_node_that_cannot_serve_does_not_join() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let err = cluster.add_joiner_on_taken_port().await.expect("refused");
    assert!(err.contains("in use"), "{}", err);
    assert_eq!(members(&cluster.admin(0, &["status"]).unwrap().1).len(), 1);
}

/// Global levels in a cluster go through the leader (replicated to every
/// node); the offline tool refuses a cluster member's database, which would
/// change one copy only
#[tokio::test]
async fn test_cluster_set_level() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.register(0, "promoted").await.expect("register");
    let level = "SELECT CASE access_level WHEN 'admin' THEN 1 ELSE 0 END FROM accounts
                 WHERE username = 'promoted'";
    let (ok, out) = cluster
        .admin(1, &["set-level", "promoted", "admin"])
        .unwrap();
    assert!(ok, "{}", out);
    for node in 0..3 {
        assert_eq!(
            cluster
                .wait_for(node, level, 1, Duration::from_secs(20))
                .await,
            1,
            "node {} has the new level",
            node + 1
        );
    }
    let (ok, out) = cluster
        .admin(0, &["set-level", "nobody_here", "admin"])
        .unwrap();
    assert!(!ok && out.contains("no account"), "{}", out);

    cluster.stop(2);
    let offline = std::process::Command::new(env!("CARGO_BIN_EXE_mudd_admin"))
        .arg("--database")
        .arg(&cluster.nodes[2].db_path)
        .args(["set-level", "promoted", "none"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&offline.stderr).to_string();
    assert!(
        !offline.status.success() && text.contains("cluster"),
        "{}",
        text
    );
}

/// Kicks, bans and password resets reach players on a gateway, and the
/// gateway ends the connection instead of dialing the primary again
#[tokio::test]
async fn test_gateway_moderation() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "mod-world").await.expect("seed");
    let limit = Duration::from_secs(10);
    let http = reqwest::Client::new();
    let gateway = cluster.nodes[1].base_url();
    let login = |name: &'static str, password: &'static str| {
        let request = http
            .post(format!("{gateway}/auth/login"))
            .json(&serde_json::json!({"username": name, "password": password}));
        async move { request.send().await.expect("login") }
    };

    cluster.register(1, "gw_root").await.expect("register");
    let (ok, out) = cluster
        .admin(1, &["set-level", "gw_root", "admin"])
        .unwrap();
    assert!(ok, "{out}");
    let root: serde_json::Value = login("gw_root", "testpass123").await.json().await.unwrap();
    let root = root["token"].as_str().expect("token").to_string();
    let (rude, token) = cluster.register(1, "gw_rude").await.expect("register");

    // Each goes through the gateway, and ends a session held by it
    let account = format!("/admin/accounts/{rude}");
    let world = "/universe/mod-world";
    let steps = [
        (
            reqwest::Method::POST,
            format!("{world}/kick"),
            serde_json::json!({"account_id": rude, "reason": "cool off"}),
            "cool off",
        ),
        (
            reqwest::Method::PUT,
            format!("{account}/ban"),
            serde_json::json!({"reason": "spam"}),
            "spam",
        ),
    ];
    for (method, path, body, told) in steps {
        let mut player = ClusterPlayer::connect(&cluster.nodes[1], "mod-world", &token)
            .await
            .expect("connect to gateway");
        player.wait_for("Cave Entrance", limit).await.expect("in");
        let response = http
            .request(method, format!("{gateway}{path}"))
            .bearer_auth(&root)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{path}");
        let message = player.wait_for("kicked", limit).await.expect("told");
        assert!(message["message"].as_str().unwrap().contains(told));
        let after = player.wait_for("welcome", limit).await.unwrap_err();
        assert!(!after.to_string().contains("no message"), "{after}");
    }
    assert_eq!(login("gw_rude", "testpass123").await.status(), 403);

    // Lifted, then locked out of the old password
    let lift = http.delete(format!("{gateway}{account}/ban"));
    assert_eq!(lift.bearer_auth(&root).send().await.unwrap().status(), 204);
    let reset = http
        .post(format!("{gateway}{account}/password"))
        .json(&serde_json::json!({"new_password": "fresh-start"}));
    assert_eq!(reset.bearer_auth(&root).send().await.unwrap().status(), 204);
    assert_eq!(login("gw_rude", "testpass123").await.status(), 401);
    assert_eq!(login("gw_rude", "fresh-start").await.status(), 200);
}

/// A command in flight when the primary dies is retried on the new primary
/// by the gateway, and takes effect exactly once
#[tokio::test]
async fn test_gateway_retries_interrupted_command() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "retry-world").await.expect("seed");
    let (_, token) = cluster.register(1, "persistent").await.expect("register");
    let limit = Duration::from_secs(10);
    cluster
        .add_script(
            "abacus.lua",
            r#"
local h = game.store_code([[return { tally = function(a)
  local o = game.get_object("/items/abacus")
  game.update_object("/items/abacus", {n = (o.metadata.n or 0) + 1})
  return "Click."
end }]])
game.create_object("/items/abacus", "item", "/rooms/cave-entrance", {name = "abacus", fixed = true, code_hash = h})
return tostring(game.add_action("tally", "/items/abacus", "tally"))
"#,
        )
        .unwrap();
    assert_eq!(
        cluster
            .run_script(0, "retry-world", "abacus.lua")
            .await
            .unwrap(),
        "true"
    );
    cluster
        .add_script(
            "count.lua",
            r#"local o = game.get_object("/items/abacus") return tostring(o.metadata.n or 0)"#,
        )
        .unwrap();
    let mut player = ClusterPlayer::connect(&cluster.nodes[1], "retry-world", &token)
        .await
        .expect("connect to gateway");
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");

    // The primary dies with the command just sent (unanswered)
    player.command("tally abacus").await.unwrap();
    cluster.stop(0);
    player
        .wait_for("change hands", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("{}\n{}", e, cluster.logs()));
    player
        .wait_for("Click.", Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("the command was retried: {}\n{}", e, cluster.logs()));
    let mut count = String::new();
    for _ in 0..50 {
        if let Ok(c) = cluster.run_script(1, "retry-world", "count.lua").await {
            count = c;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(count, "1", "exactly once");
}

/// Wait until nodes `a` and `b` hold the same rows in every game table
async fn expect_same_data(cluster: &TestCluster, a: usize, b: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let ours = cluster.game_data(a).await.unwrap();
        let theirs = cluster.game_data(b).await.unwrap();
        if ours == theirs {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            for (table, rows) in &ours {
                assert_eq!(rows, &theirs[table], "{} differs", table);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Nodes that join while the world changes end up with the same data: the
/// copy they get, then every later change exactly once
#[tokio::test]
async fn test_cluster_join_while_writing() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let register_url = format!("{}/auth/register", cluster.nodes[0].base_url());
    let client = cluster.client.clone();
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let (count, counted) = tokio::sync::watch::channel(0);
    let writer = tokio::spawn(async move {
        let mut written = 0;
        while stopped.try_recv().is_err() {
            let account = serde_json::json!(
                {"username": format!("busy_{}", written), "password": "testpass123"});
            let sent = client.post(&register_url).json(&account).send().await;
            assert!(sent.unwrap().status().is_success());
            written += 1;
            count.send_replace(written);
        }
        written
    });
    for _ in 0..2 {
        let before = *counted.borrow();
        cluster.add_joiner(None).await.expect("join");
        assert!(*counted.borrow() > before, "nothing written meanwhile");
    }
    stop.send(()).unwrap();
    let written: i64 = writer.await.expect("writes went on");
    for node in [1, 2] {
        expect_same_data(&cluster, 0, node).await;
    }
    let all = "SELECT COUNT(*) FROM accounts WHERE username LIKE 'busy_%'";
    let there = cluster
        .wait_for(2, all, written, Duration::from_secs(5))
        .await;
    assert_eq!(there, written);
}

/// The ids of the voters, as node `i` sees them
fn voters(cluster: &TestCluster, i: usize) -> Vec<u64> {
    let (_, status) = cluster.admin(i, &["status"]).unwrap();
    if !status.trim_start().starts_with('{') {
        return Vec::new();
    }
    let members = members(&status).into_iter();
    members.filter(|(_, v)| *v).map(|(id, _)| id).collect()
}

/// Wait until node `i` sees exactly these voters
async fn expect_voters(cluster: &TestCluster, i: usize, want: &[u64], limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    while voters(cluster, i) != want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "voters {:?}, not {:?}\n{}",
            voters(cluster, i),
            want,
            cluster.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A voter that lost its disk has also lost its votes and log, which the
/// majority counts on. It may not go on under its old id, so it is replaced:
/// by itself, as a new node
#[tokio::test]
async fn test_cluster_wiped_voter_is_replaced() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "kept-world").await.expect("seed");
    cluster.wipe(2).expect("wipe");
    cluster.restart(2).await.expect("joins as a new node");
    expect_voters(&cluster, 0, &[1, 2, 4], Duration::from_secs(30)).await;
    expect_same_data(&cluster, 0, 2).await;
}

/// A machine given a server's address by mistake does not push that server
/// out, even while it hangs
#[tokio::test]
async fn test_cluster_address_in_use() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let why = cluster.join_with_address_of(2).await.expect("refused");
    assert!(why.contains("running at"), "{}", why);
    cluster.freeze(2).expect("freeze");
    let why = cluster.join_with_address_of(2).await.expect("refused");
    assert!(why.contains("cannot reach"), "{}", why);
    cluster.thaw(2).expect("thaw");
    expect_voters(&cluster, 0, &[1, 2, 3], Duration::from_secs(10)).await;
}

/// Of two servers one stands by: the game does not need it. (Were both
/// voters, either one's loss would stop the game.)
#[tokio::test]
async fn test_cluster_of_two_survives_the_second() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    cluster.stop(1);
    for name in ["alone", "still_alone"] {
        let status = register(&cluster, 0, name).await;
        assert!(status.is_success(), "{}\n{}", status, cluster.logs());
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    cluster.restart(1).await.expect("restart");
    expect_same_data(&cluster, 0, 1).await;
}

/// A voter that stays away loses its vote to a server that stands by, so that
/// the cluster can bear another loss; when it is back, it stands by
#[tokio::test]
async fn test_cluster_lost_voter_gets_a_stand_in() {
    let mut cluster = TestCluster::start(4).await.expect("cluster");
    assert_eq!(voters(&cluster, 0), vec![1, 2, 3]);
    cluster.stop(1);
    expect_voters(&cluster, 0, &[1, 3, 4], Duration::from_secs(40)).await;
    let log = std::fs::read_to_string(&cluster.nodes[0].log_path).unwrap();
    assert!(log.contains("server 2"), "the log says so: {}", log);

    cluster.stop(2);
    assert!(register(&cluster, 0, "two_lost").await.is_success());
    cluster.restart(1).await.expect("restart");
    expect_same_data(&cluster, 0, 1).await;
}

/// A node whose joining the leader did not live to finish gets its data and
/// its vote (the lost leader's) under the next one
#[tokio::test]
async fn test_cluster_join_finished_by_next_leader() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let joiner = cluster.join_and_exit().await.expect("joins");
    assert_eq!(voters(&cluster, 1), vec![1, 2, 3], "still a learner");
    cluster.stop(0);
    cluster.launch_joiner(joiner).await.expect("starts");
    expect_voters(&cluster, 1, &[2, 3, 5], Duration::from_secs(40)).await;
}

/// A node that is removed while it runs stops, rather than stay up as a
/// gateway to nothing
#[tokio::test]
async fn test_cluster_removed_node_stops() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let (ok, out) = cluster.admin(0, &["remove", "3"]).unwrap();
    assert!(ok, "{}", out);
    let stopped = cluster
        .exits_within(2, Duration::from_secs(30))
        .await
        .unwrap();
    assert!(stopped, "still running\n{}", cluster.logs());
}

/// A node that comes back at another address tells the others
#[tokio::test]
async fn test_cluster_node_changes_address() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.move_node(2).await.expect("starts");
    assert!(register(&cluster, 0, "after_move").await.is_success());
    let there = cluster
        .wait_for(2, &account_count("after_move"), 1, Duration::from_secs(20))
        .await;
    assert_eq!(there, 1, "{}", cluster.logs());
}

/// Every member applies the log to the same rows, whenever it does so: here
/// one that was away applies it seconds after the other
#[tokio::test]
async fn test_cluster_copies_are_identical() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "same-world").await.expect("seed");
    cluster
        .add_script(
            "same.lua",
            r#"local h = game.store_code("function tick() end")
               game.define_class("gem", { properties = { shine = { default = 0.1 } } })
               game.create_object("/same/gem", "item", nil, { name = "gem", code_hash = h })
               return "ok""#,
        )
        .unwrap();
    cluster.stop(2);
    let made = cluster.run_script(0, "same-world", "same.lua").await;
    assert_eq!(made.unwrap(), "ok");
    tokio::time::sleep(Duration::from_secs(2)).await;
    cluster.restart(2).await.expect("restart");

    expect_same_data(&cluster, 0, 2).await;
    let ours = cluster.game_data(0).await.unwrap();
    assert!(!ours["classes"].is_empty() && !ours["objects"].is_empty());
}

/// A node that is let in but never comes up does not count: the cluster (here
/// a single server) keeps working without it
#[tokio::test]
async fn test_cluster_failed_join_does_no_harm() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let joiner = cluster.join_and_exit().await.expect("let in");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let status = register(&cluster, 0, "still_here").await;
    assert!(status.is_success(), "{}\n{}", status, cluster.logs());

    // Once it does come up, it gets its data
    cluster.launch_joiner(joiner).await.expect("starts");
    let data = cluster
        .wait_for(1, &account_count("still_here"), 1, Duration::from_secs(20))
        .await;
    assert_eq!(data, 1);
}

/// A large change crosses a link on which it takes many heartbeats to send
#[tokio::test]
async fn test_cluster_large_change_over_slow_link() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    cluster.seed_world(0, "big-world").await.expect("seed");
    let slow = cluster
        .add_joiner_on_slow_link(4 * 1024 * 1024)
        .await
        .expect("join");
    // (a voter, so that the change has to reach it)
    cluster.add_joiner(None).await.expect("join");
    expect_voters(&cluster, 0, &[1, 2, 3], Duration::from_secs(30)).await;
    cluster.stop(2);
    let term = cluster.status(0).unwrap()["leader"].clone();
    cluster
        .add_script(
            "big.lua",
            r#"for i = 1, 6 do
                 local made = game.create_object("/big/b" .. i, "item",
                   nil, { name = "b", text = string.rep("x", 1000000) })
                 if made.error then return made.error end
               end
               return "made 6""#,
        )
        .unwrap();
    let made = tokio::time::timeout(
        Duration::from_secs(30),
        cluster.run_script(0, "big-world", "big.lua"),
    )
    .await;
    assert!(
        matches!(&made, Ok(Ok(result)) if result.contains("made 6")),
        "{:?}\n{}",
        made,
        cluster.logs()
    );
    let count = "SELECT COUNT(*) FROM objects WHERE id LIKE '/big/%'";
    let there = cluster
        .wait_for(slow, count, 6, Duration::from_secs(20))
        .await;
    assert_eq!(there, 6, "replicated\n{}", cluster.logs());
    assert_eq!(cluster.status(0).unwrap()["leader"], term, "no failover");
}

/// A leader that has lost its majority stops being the primary: it can save
/// nothing, so it says so at once instead of leaving callers waiting
#[tokio::test]
async fn test_cluster_primary_without_majority_stops() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.stop(1);
    cluster.stop(2);
    // Caught without a majority: answered, in the client's 5 s
    let status = register(&cluster, 0, "caught").await;
    assert!(status.is_server_error(), "{}", status);
    let asked = std::time::Instant::now();
    let status = register(&cluster, 0, "nobody_home").await;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(asked.elapsed() < Duration::from_secs(2), "answered at once");

    // With a majority again, there is a primary again
    cluster.restart(1).await.expect("restart");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !register(&cluster, 0, "back_again").await.is_success() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no primary\n{}",
            cluster.logs()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A primary told to stop hands over first: nobody waits for an election
#[tokio::test]
async fn test_cluster_clean_stop_hands_over() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.stop_cleanly(0).expect("stops");
    let new = [1, 2].map(|i| cluster.status(i).unwrap()["leader"].clone());
    assert!(
        new.iter().any(|leader| leader == 2 || leader == 3),
        "a new leader by the time the old one is gone: {:?}\n{}",
        new,
        cluster.logs()
    );
}

/// Busy scripts hold the database; the primary keeps its place regardless
#[tokio::test]
async fn test_cluster_busy_scripts_cause_no_failover() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "busy-world").await.expect("seed");
    cluster
        .add_script(
            "busy.lua",
            r#"game.create_object("/busy", "item", nil, { name = "b" })
               local n = 0
               for i = 1, 200000 do n = n + 1 end
               for i = 1, 150 do game.get_object("/busy") end
               return "ok""#,
        )
        .unwrap();
    let busy = async {
        for _ in 0..10 {
            let _ = cluster.run_script(0, "busy-world", "busy.lua").await;
        }
    };
    let writes = async {
        for i in 0..10 {
            let status = register(&cluster, 0, &format!("busy_{}", i)).await;
            assert!(status.is_success(), "{}\n{}", status, cluster.logs());
        }
    };
    tokio::join!(busy, writes);
    assert_eq!(cluster.primaries(), vec![0], "{}", cluster.logs());
}

/// A primary that hangs, or whose host loses power, closes no connection:
/// players on other nodes move to the next primary all the same. Once it
/// runs again it must not take up where it left off.
#[tokio::test]
async fn test_gateway_leaves_a_frozen_primary() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "frozen-world").await.expect("seed");
    let (_, token) = cluster.register(1, "ada").await.expect("register");
    let mut player = ClusterPlayer::connect(&cluster.nodes[1], "frozen-world", &token)
        .await
        .expect("connect to gateway");
    let limit = Duration::from_secs(15);
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");
    cluster.freeze(0).expect("freeze");
    player
        .wait_for("change hands", limit)
        .await
        .unwrap_or_else(|e| panic!("{}\n{}", e, cluster.logs()));
    player.command("say still here").await.expect("send");
    player
        .wait_for("You say: still here", limit)
        .await
        .unwrap_or_else(|e| panic!("{}\n{}", e, cluster.logs()));

    cluster.thaw(0).expect("thaw");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let log = std::fs::read_to_string(&cluster.nodes[0].log_path).unwrap();
    assert!(log.contains("node 1 stepped down"), "{}", cluster.logs());
    expect_same_data(&cluster, 0, 1).await;
}

/// A node that was cut off comes back without unseating the leader
#[tokio::test]
async fn test_cluster_returning_node_keeps_the_leader() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    let joined = cluster
        .add_joiner_on_slow_link(usize::MAX)
        .await
        .expect("join");
    expect_voters(&cluster, 0, &[1, 2, 3], Duration::from_secs(20)).await;
    let terms = |c: &TestCluster| c.logs().matches(" is the primary (term ").count();
    let before = terms(&cluster);
    cluster.set_link(joined, 0);
    tokio::time::sleep(Duration::from_secs(4)).await;
    cluster.set_link(joined, usize::MAX);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(terms(&cluster), before, "no election\n{}", cluster.logs());
    expect_same_data(&cluster, 0, joined).await;
}

/// A node upgraded by itself keeps the cluster's mudlib: a new one is loaded
/// through the primary, for every node
#[tokio::test]
async fn test_cluster_mudlib_is_the_same_everywhere() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let lib = cluster.dir.path().join("new-lib");
    std::fs::create_dir(&lib).unwrap();
    std::fs::write(lib.join("novelty.lua"), "return { new = true }").unwrap();
    cluster.stop(2);
    cluster.upgrade(2, &lib).expect("mudd_init");
    cluster.restart(2).await.expect("restart");
    expect_same_data(&cluster, 0, 2).await;

    let dir = lib.to_str().unwrap();
    let (ok, out) = cluster.admin(1, &["load-mudlib", dir]).unwrap();
    assert!(ok, "{}", out);
    let loaded = "SELECT COUNT(*) FROM core_lib_hashes WHERE name = 'novelty'";
    for i in 0..3 {
        let limit = Duration::from_secs(10);
        assert_eq!(cluster.wait_for(i, loaded, 1, limit).await, 1, "node {}", i);
    }
    expect_same_data(&cluster, 0, 2).await;

    let (ok, out) = cluster.admin(0, &["load-mudlib", "/nowhere"]).unwrap();
    assert!(!ok, "{}", out);
}

/// Raft changes the voters in two steps, and between them needs a majority of
/// the old and of the new ones. If the leader goes after the first step, the
/// next one takes the second. Nobody is thrown out by that: whether it was to
/// be a removal, the next leader cannot know.
#[tokio::test]
async fn test_cluster_half_done_removal_is_finished() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    expect_same_data(&cluster, 0, 1).await;
    expect_same_data(&cluster, 0, 2).await;
    // The first step of removing node 3, as the last entry of every log
    let half_done = "INSERT INTO raft_log (log_index, term, leader_node, entry_type, payload)
         SELECT (SELECT MAX(log_index) + 1 FROM raft_log), term, leader_node, entry_type,
                json_set(payload, '$.configs', json('[[1,2,3],[1,2]]'))
         FROM raft_log WHERE entry_type = 'membership' ORDER BY log_index DESC LIMIT 1";
    cluster
        .restart_all_after_sql(half_done)
        .await
        .expect("restart");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !cluster.logs().contains("voting: {1, 2, 3}") {
        assert!(tokio::time::Instant::now() < deadline, "{}", cluster.logs());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Any two are a majority again (in between, 1 and 2 were needed)
    cluster.stop(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !register(&cluster, 0, "settled").await.is_success() {
        assert!(tokio::time::Instant::now() < deadline, "{}", cluster.logs());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Nor does a node that was removed while it was down stay up because it
/// comes back at a new address, when nobody could tell it at its start
#[tokio::test]
async fn test_cluster_removed_node_stops_at_a_new_address() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.stop(2);
    let (ok, out) = cluster.admin(0, &["remove", "3"]).unwrap();
    assert!(ok, "{}", out);
    cluster.freeze(0).expect("freeze");
    cluster.freeze(1).expect("freeze");
    let moved = cluster.move_node(2).await;
    cluster.thaw(0).expect("thaw");
    cluster.thaw(1).expect("thaw");
    moved.unwrap_or_else(|e| panic!("starts: {}\n{}", e, cluster.logs()));
    let stopped = cluster.exits_within(2, Duration::from_secs(20)).await;
    assert!(stopped.unwrap(), "still running\n{}", cluster.logs());
}

/// A script may hold the database for seconds. Raft goes on meanwhile: a
/// login then, or the log's upkeep, does not cost the primary its place.
#[tokio::test]
async fn test_cluster_long_script_causes_no_failover() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "slow-world").await.expect("seed");
    cluster
        .add_script(
            "slow.lua",
            r#"local text, til = string.rep("a", 8000), game.time() + 3000
               game.create_object("/slow", "item", nil, { name = "s" })
               while game.time() < til do text:find(".-b") end
               return "done""#,
        )
        .unwrap();
    let script = cluster.run_script(0, "slow-world", "slow.lua");
    let login = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cluster
            .client
            .post(format!("{}/auth/register", cluster.nodes[0].base_url()))
            .json(&serde_json::json!({"username": "patient", "password": "testpass123"}))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .expect("register")
            .status()
    };
    let (result, status) = tokio::join!(script, login);
    assert_eq!(result.unwrap(), "done", "{}", cluster.logs());
    assert!(status.is_success(), "{}", status);
    assert_eq!(cluster.primaries(), vec![0], "{}", cluster.logs());
    let log = std::fs::read_to_string(&cluster.nodes[0].log_path).unwrap();
    assert!(!log.contains("stepped down"), "{}", cluster.logs());
}

/// Why node `i` does not start
async fn refusal(cluster: &mut TestCluster, i: usize) -> String {
    match cluster.restart(i).await {
        Ok(()) => panic!("node {} started\n{}", i + 1, cluster.logs()),
        Err(e) => e.to_string(),
    }
}

/// Node 1 with a lost disk and its usual arguments (no `--join`) does not
/// become a cluster of its own, at an address the others count on: they call,
/// and it joins them again
#[tokio::test]
async fn test_cluster_first_node_wiped() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "kept-world").await.expect("seed");
    cluster.start_over(0).expect("new database");
    // (and nobody who connects without a word keeps it from hearing them)
    let port = cluster.nodes[0].cluster_addr.clone();
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            held.extend(tokio::net::TcpStream::connect(&port).await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    cluster.restart(0).await.expect("joins again");
    silent.abort();
    expect_voters(&cluster, 1, &[2, 3, 4], Duration::from_secs(30)).await;
    expect_same_data(&cluster, 1, 0).await;
    let worlds = "SELECT COUNT(*) FROM universes WHERE id = 'kept-world'";
    let kept = cluster.wait_for(0, worlds, 1, Duration::from_secs(5)).await;
    assert_eq!(kept, 1);
}

/// `--join` does not turn a server with data into something else: one that
/// runs by itself stays out, and a copy never used would lose its data
#[tokio::test]
async fn test_cluster_join_refuses_a_database_with_data() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let seed = cluster.nodes[0].cluster_addr.clone();
    let stranger = cluster.add_stranger().await.expect("starts");
    cluster
        .seed_world(stranger, "own-world")
        .await
        .expect("seed");
    cluster.stop(stranger);
    cluster.add_args(stranger, &["--join", &seed]);
    let why = refusal(&mut cluster, stranger).await;
    assert!(why.contains("server of its own"), "{}", why);

    let sql = "INSERT INTO universes (id, name, owner_id) VALUES ('w', 'w', 'x');";
    cluster.start_over(stranger).expect("new database");
    let pool = cluster.writable_pool(stranger).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PRAGMA foreign_keys = OFF; {sql}"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let why = refusal(&mut cluster, stranger).await;
    assert!(why.contains("holds data"), "{}", why);
    let joined = || members(&cluster.admin(0, &["status"]).unwrap().1).len();
    assert_eq!(joined(), 1, "nobody joined");

    // What mudd_init makes may go: the container knows no other way
    cluster.start_over(stranger).expect("new database");
    cluster.restart(stranger).await.expect("joins");
    expect_same_data(&cluster, 0, stranger).await;
}

/// With most nodes gone for good, one that is left becomes a cluster of its
/// own, with all its data; those that come back after all are not let near it
#[tokio::test]
async fn test_cluster_recover_from_one_node() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "kept-world").await.expect("seed");
    let worlds = "SELECT COUNT(*) FROM universes WHERE id = 'kept-world'";
    let kept = cluster.wait_for(2, worlds, 1, Duration::from_secs(5)).await;
    assert_eq!(kept, 1);

    let (ok, out) = cluster.offline(2, &["recover"]).unwrap();
    assert!(!ok && out.contains("in use"), "{}", out);
    for i in 0..3 {
        cluster.stop(i);
    }
    let (ok, out) = cluster.offline(2, &["recover"]).unwrap();
    assert!(ok, "{}", out);
    let level = ["set-level", "cluster_admin", "owner"];
    let (ok, out) = cluster.offline(2, &level).unwrap();
    assert!(ok, "a single node again: {}", out);
    cluster.restart(2).await.expect("leads alone");
    assert_eq!(voters(&cluster, 2), vec![3]);
    cluster.register(2, "after_recovery").await.expect("writes");

    // The others still count node 3 as theirs
    cluster.start_together(&[0, 1]).await.expect("a majority");
    cluster.register(0, "elsewhere").await.ok();
    cluster.register(1, "elsewhere").await.ok();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(voters(&cluster, 2), vec![3], "{}", cluster.logs());
    let names = "SELECT COUNT(*) FROM accounts WHERE username IN ('after_recovery', 'elsewhere')";
    let own = cluster.wait_for(2, names, 1, Duration::from_secs(5)).await;
    assert_eq!(own, 1, "only its own");
    assert_eq!(cluster.status(2).unwrap()["leader"], 3);

    let log = std::fs::read_to_string(&cluster.nodes[2].log_path).unwrap();
    assert!(log.contains("another cluster"), "{}", cluster.logs());

    // It takes in new nodes
    cluster.wipe(0).expect("wipe");
    let seed = cluster.nodes[2].cluster_addr.clone();
    cluster.add_args(0, &["--join", &seed]);
    cluster.restart(0).await.expect("joins");
    expect_same_data(&cluster, 2, 0).await;
    let kept = cluster.wait_for(0, worlds, 1, Duration::from_secs(5)).await;
    assert_eq!(kept, 1);
}

/// A cluster without certificates, options to repeat or a database to make
/// on the second server and the third
#[tokio::test]
async fn test_cluster_by_invitation() {
    let mut cluster = TestCluster::start_by_invitation(3).await.expect("cluster");
    cluster.seed_world(0, "short-world").await.expect("seed");
    expect_same_data(&cluster, 0, 2).await;
    let (ok, servers) = cluster.offline(1, &["servers"]).unwrap();
    assert!(ok, "{}", servers);
    let states = ["runs the game", "ready to take over"].map(|s| servers.matches(s).count());
    assert_eq!(states, [1, 2], "{}", servers);

    // A cluster without its leader says what can be done
    cluster.stop(0);
    cluster.stop(1);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (_, servers) = cluster.offline(2, &["servers"]).unwrap();
    assert!(
        servers.contains("recover") && !servers.contains("runs the game\n"),
        "{}",
        servers
    );

    // They remember
    for i in 0..3 {
        cluster.stop(i);
        cluster.set_cluster_args(i, &[]);
    }
    cluster.start_together(&[0, 1, 2]).await.expect("restart");
    for name in ["remembered", "again"] {
        let status = register(&cluster, 0, name).await;
        assert!(status.is_success(), "{}\n{}", status, cluster.logs());
    }
    expect_same_data(&cluster, 0, 2).await;

    cluster.stop(2);
    tokio::time::sleep(Duration::from_secs(7)).await;
    let (_, servers) = cluster.offline(1, &["servers"]).unwrap();
    assert!(
        servers.contains("server 3") && servers.contains("does not answer for"),
        "{}",
        servers
    );
}

/// The first server of such a cluster has lost its disk. It makes itself a
/// new secret, so the others cannot tell it who they are, but it must not
/// open an empty game at their address. With an invitation it is back.
#[tokio::test]
async fn test_cluster_by_invitation_first_server_wiped() {
    let mut cluster = TestCluster::start_by_invitation(3).await.expect("cluster");
    cluster.seed_world(0, "kept-world").await.expect("seed");
    expect_same_data(&cluster, 0, 1).await;
    cluster.start_over(0).expect("new database");
    let why = refusal(&mut cluster, 0).await;
    assert!(why.contains("invite"), "says what to do: {}", why);

    let invitation = cluster.invitation(1).expect("invitation");
    cluster.lose_disk(0);
    cluster.add_args(0, &["--join", &invitation]);
    // (a flag from before does no harm)
    cluster.restart(0).await.expect("joins");
    expect_voters(&cluster, 1, &[2, 3, 4], Duration::from_secs(30)).await;
    expect_same_data(&cluster, 1, 0).await;
}

/// Invitations that are not to be followed
#[tokio::test]
async fn test_cluster_invitation_refused() {
    let mut cluster = TestCluster::start_by_invitation(1).await.expect("cluster");
    let other = TestCluster::start_by_invitation(1).await.expect("cluster");
    let (ours, theirs) = (cluster.invitation(0).unwrap(), other.invitation(0).unwrap());

    let damaged = cluster
        .launch_short(&["--join", &ours[..ours.len() - 2]])
        .await;
    let why = damaged.unwrap_err().to_string();
    assert!(why.contains("copy all of it"), "{}", why);

    // A server with a game of its own keeps it, and is not half joined
    cluster.seed_world(0, "own-world").await.expect("seed");
    cluster.stop(0);
    cluster.add_args(0, &["--join", &theirs]);
    let why = refusal(&mut cluster, 0).await;
    assert!(why.contains("give --database a new file"), "{}", why);
    cluster.set_cluster_args(0, &[]);
    cluster.restart(0).await.expect("its own server as before");
    assert_eq!(cluster.invitation(0).unwrap(), ours);

    // (the tool needs nothing but the database)
    let (ok, why) = cluster.offline(0, &["cluster", "remove", "1"]).unwrap();
    assert!(!ok && why.contains("last voter"), "{}", why);
}

/// A database holds password hashes, and the cluster's secret: for the eyes
/// of the server's user only, one that was made without that, too
#[cfg(unix)]
#[tokio::test]
async fn test_cluster_by_invitation_keeps_its_secret() {
    use std::os::unix::fs::PermissionsExt;
    let mut cluster = TestCluster::start_by_invitation(2).await.expect("cluster");
    let readable_by_others = |cluster: &TestCluster, i: usize| {
        let db = cluster.nodes[i].db_path.display().to_string();
        let files = ["", "-wal", "-shm"].map(|suffix| format!("{db}{suffix}"));
        let mode = |file: &String| std::fs::metadata(file).map(|m| m.permissions().mode());
        files
            .into_iter()
            .filter(|f| mode(f).is_ok_and(|m| m & 0o077 != 0))
            .collect::<Vec<_>>()
    };
    for i in 0..2 {
        assert_eq!(readable_by_others(&cluster, i), Vec::<String>::new());
    }
    cluster.stop(0);
    let open = std::fs::Permissions::from_mode(0o644);
    std::fs::set_permissions(&cluster.nodes[0].db_path, open).unwrap();
    cluster.restart(0).await.expect("restart");
    assert_eq!(readable_by_others(&cluster, 0), Vec::<String>::new());
}

/// A gateway whose machine hangs or loses power closes nothing either: the
/// primary lets its players go by itself
#[tokio::test]
async fn test_cluster_players_of_a_silent_gateway() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    cluster.seed_world(0, "silent-world").await.expect("seed");
    for i in [1, 0] {
        cluster.stop(i);
        cluster.add_args(i, &["--ping-every", "1"]);
    }
    cluster.start_together(&[0, 1]).await.expect("restart");
    let (_, token) = cluster.register(1, "ada").await.expect("register");
    let mut player = ClusterPlayer::connect(&cluster.nodes[1], "silent-world", &token)
        .await
        .expect("connect to gateway");
    let limit = Duration::from_secs(15);
    player
        .wait_for("Cave Entrance", limit)
        .await
        .expect("spawned");
    // Nothing happens, and that is fine
    let silence = player
        .wait_for("no such thing", Duration::from_secs(5))
        .await;
    assert!(silence.unwrap_err().to_string().contains("no message"));

    let lost = || cluster.logs().contains("silent for too long");
    assert!(!lost(), "{}", cluster.logs());
    cluster.freeze(1).expect("freeze");
    let deadline = tokio::time::Instant::now() + limit;
    while !lost() {
        assert!(tokio::time::Instant::now() < deadline, "{}", cluster.logs());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    cluster.thaw(1).expect("thaw");
}

/// A copy of the game's data that does not arrive is not made over and over,
/// and the log says so
#[tokio::test]
async fn test_cluster_failing_copy_is_not_hammered() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    cluster.seed_world(0, "heavy-world").await.expect("seed");
    let i = cluster
        .add_joiner_on_slow_link(usize::MAX)
        .await
        .expect("join");
    // The member starts over, and its link fails whenever a copy is on it
    cluster.break_link_after(i, 64 * 1024);
    cluster.wipe(i).expect("wipe");
    // (it serves players by way of the primary meanwhile)
    cluster.restart(i).await.expect("restart");
    tokio::time::sleep(Duration::from_secs(8)).await;
    let (_, servers) = cluster.admin(0, &["status"]).unwrap();
    let breaks = cluster.break_link_after(i, usize::MAX);
    let log = std::fs::read_to_string(&cluster.nodes[0].log_path).unwrap();
    assert!((1..=3).contains(&breaks), "{} tries\n{}", breaks, servers);
    assert!(log.contains("did not get its copy"), "{}", log);
    expect_same_data(&cluster, 0, i).await;
}

/// Who asks at `/ready` learns whether they can play through a server, and
/// the administrator reads in the log what to do if nobody can
#[tokio::test]
async fn test_cluster_ready() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    let ask = async |cluster: &TestCluster, i: usize, path: &str| {
        let url = format!("{}{}", cluster.nodes[i].base_url(), path);
        let answer = cluster.client.get(url).send().await.expect("answers");
        answer.status()
    };
    for i in 0..2 {
        assert_eq!(ask(&cluster, i, "/ready").await, reqwest::StatusCode::OK);
    }
    cluster.stop(0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let unavailable = reqwest::StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(ask(&cluster, 1, "/ready").await, unavailable);
    assert_eq!(ask(&cluster, 1, "/health").await, reqwest::StatusCode::OK);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let log = || std::fs::read_to_string(&cluster.nodes[1].log_path).unwrap();
    while !log().contains("recover") {
        assert!(tokio::time::Instant::now() < deadline, "{}", log());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    cluster.restart(0).await.expect("restart");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(ask(&cluster, 1, "/ready").await, reqwest::StatusCode::OK);
}

/// A gateway shows an image that has not reached it yet
#[tokio::test]
async fn test_cluster_image_from_primary() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    let hash = "ab".repeat(32);
    let only_there = cluster.writable_pool(0).await.expect("pool");
    sqlx::query(
        "INSERT INTO image_store (hash, data, mime_type, size_bytes) VALUES (?, X'706963', 'image/png', 3)",
    )
    .bind(&hash)
    .execute(&only_there)
    .await
    .expect("insert");
    let images = format!("{}/images", cluster.nodes[1].base_url());
    let client = cluster.client.clone();
    let get = async |name: &str| {
        let url = format!("{images}/{name}");
        client.get(url).send().await.expect("answers")
    };
    let image = get(&hash).await;
    assert_eq!(image.status(), reqwest::StatusCode::OK);
    assert_eq!(image.headers()["content-type"], "image/png");
    assert!(image.headers().contains_key("cache-control"));
    assert_eq!(image.bytes().await.unwrap(), "pic");
    let none = get(&"cd".repeat(32)).await;
    assert_eq!(none.status(), reqwest::StatusCode::NOT_FOUND);

    // Nobody to ask is not the same as no such image
    cluster.stop(0);
    let unknown = get(&"cd".repeat(32)).await;
    assert_eq!(unknown.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unknown.headers()["cache-control"], "no-store");
}

/// A server that gives another's address as its own (here by another name) is
/// not taken for that one: the leader, finding itself there, would count what
/// it has twice, and call it saved by a majority
#[tokio::test]
async fn test_cluster_address_of_another() {
    let mut cluster = TestCluster::start(3).await.expect("cluster");
    let leader = cluster.nodes[0].cluster_addr.clone();
    let alias = leader.replace("127.0.0.1", "localhost");
    cluster.stop(2);
    // (it listens where it did)
    cluster.replace_arg(2, "--advertise", &alias);
    cluster.restart(2).await.expect("restart");
    let recorded = |cluster: &TestCluster| cluster.admin(0, &["status"]).unwrap().1;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !recorded(&cluster).contains(&alias) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    cluster.stop(1);
    cluster.stop(2);
    for name in ["not_saved", "nor_this"] {
        let status = register(&cluster, 0, name).await;
        assert!(status.is_server_error(), "{}", status);
    }
}

/// Players do not hang when the cluster gets out of reach in the middle of a
/// change of its members: nothing waits for the change
#[tokio::test]
async fn test_cluster_stuck_removal_holds_nobody_up() {
    let cluster = TestCluster::start(3).await.expect("cluster");
    cluster.seed_world(0, "stuck-world").await.expect("seed");
    let (_, token) = cluster.register(0, "waiting").await.expect("register");
    let limit = Duration::from_secs(10);
    let mut player = ClusterPlayer::connect(&cluster.nodes[0], "stuck-world", &token)
        .await
        .expect("connect");
    player.wait_for("Cave Entrance", limit).await.expect("in");

    cluster.freeze(1).expect("freeze");
    cluster.freeze(2).expect("freeze");
    let mut removal = cluster.start_admin(0, &["remove", "3"]).expect("remove");
    tokio::time::sleep(Duration::from_millis(500)).await;
    player.command("north").await.unwrap();
    // Told so, or sent away to find the next primary
    let asked = std::time::Instant::now();
    let _ = player.wait_for("lost touch with the cluster", limit).await;
    let waited = asked.elapsed();
    let _ = removal.kill();
    let _ = removal.wait();
    cluster.thaw(1).expect("thaw");
    cluster.thaw(2).expect("thaw");
    assert!(waited < Duration::from_secs(8), "{:?}", waited);
}

/// A member of a cluster with certificates that is started without them says
/// so, and does not make itself a secret that nobody else has
#[tokio::test]
async fn test_cluster_certificates_forgotten() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    cluster.stop(1);
    let addr = cluster.nodes[1].cluster_addr.clone();
    let args = cluster.replace_cluster_args(1, &["--cluster", "--advertise", &addr]);
    let why = refusal(&mut cluster, 1).await;
    assert!(why.contains("certificates"), "{}", why);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    cluster.replace_cluster_args(1, &args);
    cluster.restart(1).await.expect("as before");
    expect_same_data(&cluster, 0, 1).await;
}

/// The second of two servers does not vote, and so cannot lead once the first
/// has lost its disk. It still calls in time to keep the first from founding
/// a cluster with an empty game.
#[tokio::test]
async fn test_cluster_of_two_first_wiped() {
    let mut cluster = TestCluster::start(2).await.expect("cluster");
    cluster.seed_world(0, "kept-world").await.expect("seed");
    expect_same_data(&cluster, 0, 1).await;
    cluster.start_over(0).expect("new database");
    let started = tokio::time::timeout(Duration::from_secs(20), cluster.restart(0)).await;
    assert!(!matches!(started, Ok(Ok(()))), "founded a cluster");
    let world = "SELECT COUNT(*) FROM universes WHERE id = 'kept-world'";
    assert_eq!(
        cluster.wait_for(1, world, 1, Duration::from_secs(5)).await,
        1
    );
}

/// A server that was let in, and is at another address before the data gets
/// to it, tells the cluster where it is
#[tokio::test]
async fn test_cluster_joiner_moves_before_its_data_arrives() {
    let mut cluster = TestCluster::start(1).await.expect("cluster");
    let joiner = cluster.join_and_exit().await.expect("let in");
    let started = cluster.launch_joiner_elsewhere(joiner);
    let started = tokio::time::timeout(Duration::from_secs(40), started).await;
    let i = started.expect("in time").expect("start");
    expect_same_data(&cluster, 0, i).await;
}

/// The tools on a server's machine reach that server also when the way that
/// the others take does not work from there
#[tokio::test]
async fn test_cluster_tools_need_no_way_back_in() {
    let mut cluster = TestCluster::start_by_invitation(1).await.expect("cluster");
    let port = cluster.nodes[0].cluster_addr.rsplit_once(':').unwrap().1;
    let port = port.to_string();
    cluster.stop(0);
    // (an address set aside for documentation)
    let outside = format!("192.0.2.1:{port}");
    cluster.set_cluster_args(0, &["--advertise", &outside]);
    cluster.restart(0).await.expect("restart");
    let status = register(&cluster, 0, "saved").await;
    assert!(status.is_success(), "{}", status);
    let (ok, servers) = cluster.offline(0, &["servers"]).unwrap();
    assert!(ok && servers.contains("runs the game"), "{}", servers);
}
