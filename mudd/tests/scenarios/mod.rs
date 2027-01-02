//! Scenario Tests for Mudcroft
//!
//! Modular play test scenarios covering:
//! - Accounts: changing passwords, ended sessions
//! - Movement: Room navigation via cardinal directions
//! - Inventory: Item pickup, drop, and listing
//! - Combat: NPC attacks and damage
//! - Credits: payers, object budgets, refusals
//! - Chat: Say command and messaging
//! - Messaging: Lua send/broadcast delivery, single action reports
//! - Moderation: kicks, bans, password resets, who may do them
//! - Multiuser: Builder permissions, path grants, multi-user interactions
//! - Player commands: look at things, score, tell, emote, shout
//! - Player lifecycle: Persistent objects, safe zones, disconnect, reconnect
//! - Sample world: the cave adventure's quest from start to end
//! - Security: Access-level enforcement in privileged Lua functions
//! - Scripting: Object code, hooks, custom verbs, timers
//! - Static files: Serving the web client with --static-dir
//! - Worlds: creating a universe in one call, deleting one
//! - Robustness: Input handling and state consistency

pub mod accounts;
pub mod chat;
pub mod cluster;
pub mod combat;
pub mod credits;
pub mod database_files;
pub mod inventory;
pub mod messaging;
pub mod moderation;
pub mod movement;
pub mod multiuser;
pub mod player_commands;
pub mod player_lifecycle;
pub mod robustness;
pub mod sample_world;
pub mod scripting;
pub mod security;
pub mod static_files;
pub mod worlds;
