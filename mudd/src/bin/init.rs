//! mudd_init - Database initialization and upgrade tool
//!
//! Creates a new database or upgrades an existing one (idempotent).
//! Admin credentials required only for new database creation.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Mudcroft database initialization and upgrade tool
#[derive(Parser, Debug)]
#[command(
    name = "mudd_init",
    version,
    about = "Initialize or upgrade a Mudcroft database"
)]
struct Args {
    /// Path to SQLite database file (creates new or upgrades existing)
    #[arg(short, long)]
    database: PathBuf,

    /// Replace an existing database by a new one
    #[arg(long, short)]
    force: bool,

    /// Core mudlib directory containing *.lua files (default: lib/)
    #[arg(long = "lib-dir")]
    lib_dir: Option<PathBuf>,

    /// Additional Lua library files to store (can be specified multiple times)
    #[arg(long = "lib")]
    libs: Vec<PathBuf>,

    /// Create an empty database for a node that will join a cluster
    /// (`mudd --join`): the schema only, no admin account and no mudlib;
    /// everything arrives from the cluster
    #[arg(long, conflicts_with_all = ["lib_dir", "libs", "force"])]
    empty: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mudd=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Parse CLI arguments
    let args = Args::parse();

    if args.empty {
        mudd::init::init_empty_database(&args.database).await?;
        println!(
            "Created empty database {} (join a cluster with mudd --join)",
            args.database.display()
        );
        return Ok(());
    }

    // Only needed for a new database
    let admin_username = std::env::var("MUDD_ADMIN_USERNAME").ok();
    let admin_password = std::env::var("MUDD_ADMIN_PASSWORD").ok();

    // Load additional Lua library files
    let mut libs = HashMap::new();
    for lib_path in &args.libs {
        if !lib_path.exists() {
            bail!("Library file not found: {}", lib_path.display());
        }

        let name = lib_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid library filename: {}", lib_path.display()))?
            .to_string();

        let source = std::fs::read_to_string(lib_path)
            .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", lib_path.display(), e))?;

        libs.insert(name, source);
    }

    let (username, password) = (admin_username.as_deref(), admin_password.as_deref());
    let lib_dir = args.lib_dir.as_deref();
    if args.force {
        mudd::init::replace_database(&args.database, username, password, libs, lib_dir).await
    } else {
        mudd::init::init_database(&args.database, username, password, libs, lib_dir).await
    }
}
