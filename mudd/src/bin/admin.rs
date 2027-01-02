//! mudd_admin - administration tool
//!
//! `set-level` sets global access levels and `reset-password` sets a lost
//! password: run them while mudd is stopped (they write the database directly,
//! outside Raft and the server's caches).
//! `cluster` inspects and changes a running cluster over its cluster port.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use mudd::admin::{
    GlobalLevel, invite, own_access, recover, reset_password, servers, set_global_level,
};
use mudd::raft::ClusterSecurity;
use mudd::raft::transport::{LeaderReply, PeerClient};

/// Mudcroft offline administration
#[derive(Parser, Debug)]
#[command(name = "mudd_admin", version, about = "Mudcroft administration")]
struct Args {
    /// This server's database file
    #[arg(short, long)]
    database: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Set an account's global level: admin, owner, or none
    SetLevel {
        /// Account username
        username: String,
        /// admin, owner or none
        level: GlobalLevel,
    },
    /// Set an account's password (asks for it, or reads the
    /// MUDD_NEW_PASSWORD environment variable)
    ResetPassword {
        /// Account username
        username: String,
    },
    /// Make a stopped cluster node a cluster of its own, with its data: when
    /// most of the nodes are gone for good, or to use a node's backup. Never
    /// while the others may still run.
    Recover,
    /// Print an invitation to this server's cluster: start another server
    /// with `mudd --join <INVITATION>`. Who has it can read and change
    /// everything, so keep it like a password.
    Invite,
    /// Show the cluster's servers and how they are
    Servers,
    /// Inspect or change a running cluster, through the server whose
    /// --database is given, or through any member with the three options
    Cluster {
        /// A member's cluster port (host:port)
        #[arg(long, requires_all = ["cluster_ca", "cluster_secret_file"])]
        node: Option<String>,
        /// The cluster CA certificate (PEM)
        #[arg(long, requires = "node")]
        cluster_ca: Option<PathBuf>,
        /// File holding the cluster's shared secret
        #[arg(long, requires = "node")]
        cluster_secret_file: Option<PathBuf>,
        #[command(subcommand)]
        action: ClusterAction,
    },
}

#[derive(Subcommand, Debug)]
enum ClusterAction {
    /// Members, roles, leader, log and apply positions (JSON)
    Status,
    /// Remove a node (it is demoted first if a voter; the last voter cannot
    /// be removed). The removed node refuses to start again.
    Remove {
        /// The node's id (see status)
        node_id: u64,
    },
    /// Set an account's global level (admin, owner or none) through the
    /// leader, so every node gets it
    SetLevel {
        /// Account username
        username: String,
        /// admin, owner or none
        level: GlobalLevel,
    },
    /// Load the core mudlib (the .lua files in a directory) on every node,
    /// for worlds created from now on: after an upgrade, as mudd_init does
    /// not touch a cluster member's
    LoadMudlib {
        /// Directory with the .lua files
        dir: PathBuf,
    },
}

/// Have the leader carry out a request: `ask` any member, then the one it
/// names
async fn through_leader(
    node: String,
    security: Arc<ClusterSecurity>,
    ask: impl AsyncFn(PeerClient) -> Result<LeaderReply, String>,
) -> Result<()> {
    let mut target = node;
    for _ in 0..5 {
        let peer = PeerClient::new(target, security.clone());
        target = match ask(peer).await.map_err(|e| anyhow::anyhow!(e))? {
            LeaderReply::Done => return Ok(()),
            LeaderReply::NotLeader {
                leader: Some(leader),
            } => leader,
            LeaderReply::NotLeader { leader: None } => {
                anyhow::bail!("the cluster has no leader right now; try again")
            }
            LeaderReply::Refused(why) => anyhow::bail!("refused: {}", why),
        };
    }
    anyhow::bail!("could not reach the leader")
}

/// The new password: from the environment, or typed twice unseen. Never an
/// argument, which other users of the machine could read.
fn new_password() -> Result<String> {
    if let Ok(password) = std::env::var("MUDD_NEW_PASSWORD") {
        return Ok(password);
    }
    let password = rpassword::prompt_password("New password: ")?;
    if rpassword::prompt_password("Again: ")? != password {
        anyhow::bail!("the two passwords differ; nothing was changed");
    }
    Ok(password)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Command::ResetPassword { username } => {
            let Some(database) = args.database else {
                anyhow::bail!("reset-password needs --database");
            };
            let password = new_password()?;
            reset_password(&database, &username, &password).await?;
            println!("{}: password changed; any login was ended", username);
        }
        Command::Recover => {
            let Some(database) = args.database else {
                anyhow::bail!("recover needs --database");
            };
            let node = recover(&database).await?;
            println!("node {node} is now the only member of a new cluster; start it");
        }
        Command::Invite => {
            let Some(database) = args.database else {
                anyhow::bail!("invite needs --database");
            };
            println!("{}", invite(&database).await?);
        }
        Command::Servers => {
            let Some(database) = args.database else {
                anyhow::bail!("servers needs --database");
            };
            print!("{}", servers(&database).await?);
        }
        Command::SetLevel { username, level } => {
            let Some(database) = args.database else {
                anyhow::bail!("set-level needs --database");
            };
            set_global_level(&database, &username, level).await?;
            println!("{}: global level set to {:?}", username, level);
        }
        Command::Cluster {
            node,
            cluster_ca,
            cluster_secret_file,
            action,
        } => {
            let (node, security) = match (node, cluster_ca, cluster_secret_file) {
                (Some(node), Some(ca), Some(secret)) => {
                    (node, ClusterSecurity::client_only(&ca, &secret)?)
                }
                _ => {
                    let Some(database) = args.database else {
                        anyhow::bail!(
                            "cluster needs --database, or --node with --cluster-ca and \
                             --cluster-secret-file"
                        );
                    };
                    own_access(&database).await?
                }
            };
            let security = Arc::new(security);
            match action {
                ClusterAction::Status => {
                    let status = PeerClient::new(node, security)
                        .status()
                        .await
                        .map_err(|e| anyhow::anyhow!(e))?;
                    println!("{}", serde_json::to_string_pretty(&status)?);
                }
                ClusterAction::SetLevel { username, level } => {
                    let level = match level {
                        GlobalLevel::Admin => "admin",
                        GlobalLevel::Owner => "owner",
                        GlobalLevel::None => "none",
                    };
                    through_leader(node, security, async |peer| {
                        peer.set_level(&username, level).await
                    })
                    .await?;
                    println!("{}: global level set to {}", username, level);
                }
                ClusterAction::LoadMudlib { dir } => {
                    let files = mudd::init::read_mudlib(&dir)
                        .with_context(|| format!("reading {}", dir.display()))?;
                    if files.is_empty() {
                        anyhow::bail!("no .lua files in {}", dir.display());
                    }
                    through_leader(node, security, async |peer| peer.load_mudlib(&files).await)
                        .await?;
                    println!("{} mudlib files loaded", files.len());
                }
                ClusterAction::Remove { node_id } => {
                    through_leader(node, security, async |peer| peer.remove(node_id).await).await?;
                    println!("node {} removed", node_id);
                }
            }
        }
    }
    Ok(())
}
