//! The sample world (scripts/cave_adventure.lua), played from start to end

use crate::harness::{Role, TestClient, TestServer};
use serde_json::json;
use std::time::Duration;

const WORLD: &str = "sample";

async fn sample_world() -> (TestServer, TestClient) {
    let server = TestServer::start().await.expect("server");
    let username = "sample_root".to_string();
    let root = server
        .connect_as(Role::Admin { username })
        .await
        .expect("connect");
    let world = json!({"id": WORLD, "name": "Sample",
        "config": {"combat_round_ms": 1000},
        "script": "cave_adventure.lua", "portal": "/rooms/cave-entrance"});
    let (status, body) = server
        .call("POST", "/universe/create", root.auth_token(), world)
        .await;
    assert_eq!(status, 201, "{body}");
    let username = "sample_root".to_string();
    let root = server
        .connect_in(Role::Admin { username }, WORLD)
        .await
        .expect("connect");
    (server, root)
}

async fn visitor(server: &TestServer, name: &str) -> TestClient {
    let username = name.to_string();
    let mut c = server
        .connect_in(Role::Player { username }, WORLD)
        .await
        .expect("connect");
    c.drain().await;
    c
}

/// Do something and return everything heard until it was done
async fn act(c: &mut TestClient, command: &str) -> String {
    c.command(command).await.unwrap();
    let heard = c.drain().await;
    serde_json::to_string(&heard).unwrap()
}

/// Do it, and check what is heard
async fn expect(c: &mut TestClient, command: &str, needle: &str) {
    let heard = act(c, command).await;
    assert!(heard.contains(needle), "{command}: {heard}");
}

async fn go(c: &mut TestClient, path: &[&str]) {
    for direction in path {
        let heard = act(c, direction).await;
        assert!(!heard.contains("can't go"), "{direction}: {heard}");
    }
}

/// Kill the troll (weakened first, so that the dice decide nothing) and
/// take its crown
async fn win_the_crown(root: &mut TestClient, hero: &mut TestClient) {
    let weaken = format!(
        "eval game.update_object('/npcs/cave-troll', {{hp = 1, armor_class = 1}}) \
         game.update_object('{}', {{hp = 1000, max_hp = 1000}}) return 'weak'",
        hero.player_id().unwrap()
    );
    expect(root, &weaken, "weak").await;
    go(hero, &["north", "north"]).await;
    hero.command("attack troll").await.unwrap();
    let slain = hero.expect_output_containing("Cave Troll dies");
    tokio::time::timeout(Duration::from_secs(20), slain)
        .await
        .expect("the troll dies")
        .expect("heard");
    hero.drain().await;
    expect(hero, "get crown from corpse", "You take Ancient Gold Crown").await;
}

#[tokio::test]
async fn test_the_quest() {
    let (server, mut root) = sample_world().await;
    let mut hero = visitor(&server, "sample_hero").await;

    // The elder asks; the shop trades
    go(&mut hero, &["south", "west"]).await;
    expect(
        &mut hero,
        "talk to elder",
        "troll in the cave took our crown",
    )
    .await;
    go(&mut hero, &["east", "north", "north", "east"]).await;
    for _ in 0..3 {
        expect(&mut hero, "take mushroom", "You take Glowing Mushroom").await;
    }
    go(&mut hero, &["west", "south", "south", "east"]).await;
    expect(&mut hero, "list", "buy slayer - 30 credits").await;
    expect(&mut hero, "sell crown", "Not my kind of thing").await;
    expect(&mut hero, "sell necklace", "You have no Sapphire Necklace").await;
    for _ in 0..3 {
        expect(&mut hero, "sell mushroom", "for 10 credits").await;
    }
    expect(&mut hero, "sell mushroom", "You have no Glowing Mushroom").await;
    expect(
        &mut hero,
        "buy slayer",
        "Pay 30 credits for the Troll Slayer",
    )
    .await;
    expect(&mut hero, "yes", "hands you the Troll Slayer Sword").await;
    expect(&mut hero, "buy potion", "Pay 10 credits").await;
    expect(&mut hero, "yes", "credits").await;
    expect(&mut hero, "inventory", "Troll Slayer Sword").await;
    expect(&mut hero, "wield slayer", "Troll Slayer Sword").await;

    go(&mut hero, &["west", "north"]).await;
    win_the_crown(&mut root, &mut hero).await;
    expect(&mut hero, "score", "50").await;

    // Anything else comes back; the crown is what the elder wants
    go(&mut hero, &["south", "south"]).await;
    expect(&mut hero, "take rusty", "You take Rusty Short Sword").await;
    go(&mut hero, &["south", "west"]).await;
    expect(&mut hero, "talk elder", "give crown to elder").await;
    expect(&mut hero, "give rusty to elder", "hands it back").await;
    expect(&mut hero, "give crown to elder", "Quest complete").await;
    let score = act(&mut hero, "score").await;
    assert!(score.contains("150") && score.contains("100"), "{score}");
    expect(&mut hero, "talk elder", "The crown is safe again").await;
    let bag = act(&mut hero, "inventory").await;
    assert!(bag.contains("Rusty") && !bag.contains("Crown"), "{bag}");

    // Once per player: a second crown brings no second reward
    let again = format!(
        "eval local p = game.get_object('{}') \
         game.create_object('/items/crown-again', 'item', p.id, \
         {{name = 'Ancient Gold Crown'}}) return 'made'",
        hero.player_id().unwrap()
    );
    expect(&mut root, &again, "made").await;
    expect(&mut hero, "give crown to elder", "Another one?").await;
    let after = act(&mut hero, "score").await;
    assert!(after.contains("150"), "{after}");
}

/// What one player takes is there again for the next
#[tokio::test]
async fn test_the_world_restocks() {
    let (server, mut root) = sample_world().await;
    let mut hero = visitor(&server, "sample_first").await;
    win_the_crown(&mut root, &mut hero).await;
    expect(&mut hero, "take necklace", "You take Sapphire Necklace").await;

    // The troll comes back with its crown; the rest waits for its reset
    let now_due = async |root: &mut TestClient, kind: &str| {
        sqlx::query("UPDATE deadlines SET due_at = 0 WHERE kind = ?")
            .bind(kind)
            .execute(server.pool())
            .await
            .unwrap();
        // (the scheduler looks again when a change is saved)
        let touch = "eval game.update_object('/npcs/elder', {seen = game.time()})";
        act(root, touch).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
    };
    let count = "SELECT COUNT(*) FROM objects
        WHERE universe_id = 'sample' AND parent_id = ? AND properties LIKE ?";
    let found = async |place: &str, name: &str| -> i64 {
        sqlx::query_scalar(count)
            .bind(place)
            .bind(name)
            .fetch_one(server.pool())
            .await
            .unwrap()
    };
    now_due(&mut root, "respawn").await;
    let crowns = found("/npcs/cave-troll", "%Ancient Gold Crown%").await;
    assert_eq!(crowns, 1, "back with its crown");
    // (a thing without a name does not get in the way)
    let junk = "eval game.create_object('/items/junk', 'item', \
                '/rooms/treasure-chamber', {})";
    act(&mut root, junk).await;
    now_due(&mut root, "reset").await;
    for (place, name, want) in [
        ("/npcs/cave-troll", "%Ancient Gold Crown%", 1),
        ("/rooms/treasure-chamber", "%Sapphire Necklace%", 1),
        ("/rooms/treasure-chamber", "%\"name\":\"Cave Troll\"%", 1),
        ("/rooms/underground-pool", "%Glowing Mushroom%", 3),
        ("/rooms/cave-entrance", "%Rusty Short Sword%", 1),
    ] {
        let found = found(place, name).await;
        assert_eq!(found, want, "{name} in {place}");
    }
}

/// The potion heals whoever holds it, once; villagers are safe
#[tokio::test]
async fn test_potions_and_villagers() {
    let (server, mut root) = sample_world().await;
    let mut hurt = visitor(&server, "sample_hurt").await;
    let setup = format!(
        "eval game.update_object('{0}', {{hp = 10}}) \
         return game.admin_grant_credits('{1}', 10)",
        hurt.player_id().unwrap(),
        hurt.account_id()
    );
    expect(&mut root, &setup, "true").await;
    go(&mut hurt, &["south", "east"]).await;
    expect(&mut hurt, "attack shopkeeper", "can't be attacked").await;
    expect(&mut hurt, "buy potion", "Pay 10 credits").await;
    expect(&mut hurt, "yes", "hands you the Healing Potion").await;
    expect(&mut hurt, "use potion", "You drink the potion").await;
    expect(&mut hurt, "use potion", "You don't have that").await;
    let hp: i64 = sqlx::query_scalar(
        "SELECT json_extract(properties, '$.hp') FROM objects WHERE id = ? AND universe_id = ?",
    )
    .bind(hurt.player_id().unwrap())
    .bind(WORLD)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!((26..=56).contains(&hp), "{hp}");
}
