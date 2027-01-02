//! mudd - Mudcroft server daemon

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use clap::builder::FalseyValueParser;
use mudd::raft::ClusterFiles;
use mudd::raft::setup::FOUNDING_WAIT;
use mudd::{ClusterConfig, Config, Join, RateLimits, Server};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Mudcroft server daemon
#[derive(Parser, Debug)]
#[command(name = "mudd", version, about)]
struct Args {
    /// Address to bind to
    #[arg(short, long, default_value = "127.0.0.1:8080")]
    bind: SocketAddr,

    /// Database file path (required; made with mudd_init, or by --join)
    #[arg(short, long)]
    database: String,

    /// Let other servers join this one (once is enough: it remembers).
    /// Invite them with `mudd_admin --database <DATABASE> invite`.
    #[arg(long, env = "MUDD_CLUSTER", value_parser = FalseyValueParser::new())]
    cluster: bool,

    /// Join the cluster that this invitation is from. The database is made if
    /// there is none, and gets the cluster's data. (With the --cluster-*
    /// files: members' addresses, host:port[,...])
    #[arg(
        long,
        env = "MUDD_JOIN",
        hide_env_values = true,
        value_name = "INVITATION"
    )]
    join: Option<String>,

    /// Where the cluster's other servers reach this one, host or host:port,
    /// if the address it finds out is not the right one
    #[arg(long, env = "MUDD_ADVERTISE")]
    advertise: Option<String>,

    /// Address and port to listen on for the other servers [default: all
    /// addresses, and port 7420 or the one in --advertise]
    #[arg(long)]
    cluster_listen: Option<SocketAddr>,

    /// For a cluster with certificates of your own: this server's (PEM),
    /// signed by the cluster CA, with subjectAltName DNS:mudd-cluster
    #[arg(long, requires_all = ["cluster_key", "cluster_ca", "cluster_secret_file", "advertise"])]
    cluster_cert: Option<PathBuf>,

    /// The certificate's private key (PEM)
    #[arg(long, requires = "cluster_cert")]
    cluster_key: Option<PathBuf>,

    /// The cluster CA certificate (PEM)
    #[arg(long, requires = "cluster_cert")]
    cluster_ca: Option<PathBuf>,

    /// File holding the cluster's shared secret (at least 16 bytes)
    #[arg(long, requires = "cluster_cert")]
    cluster_secret_file: Option<PathBuf>,

    /// Seconds to listen, before founding a cluster, for one that counts on
    /// this address already
    #[arg(long, default_value_t = FOUNDING_WAIT.as_secs(), hide = true)]
    founding_wait: u64,

    /// Seconds between signs of life asked of a connection
    #[arg(long, default_value = "30", hide = true, value_parser = clap::value_parser!(u64).range(1..))]
    ping_every: u64,

    /// Failed logins a minute per username and client, and twice that many
    /// login and registration requests per client (0 turns the limits off)
    #[arg(long, default_value = "30")]
    auth_limit: u32,

    /// Commands a minute per account (0 turns the limit off)
    #[arg(long, default_value = "300")]
    command_limit: u32,

    /// Serve the built web client (e.g. client/dist) from this directory on
    /// the same origin as the API. Must contain index.html.
    #[arg(long)]
    static_dir: Option<PathBuf>,
}

impl Args {
    /// What is said about a cluster (None: nothing)
    fn cluster_config(&self) -> Result<Option<ClusterConfig>> {
        // (an environment variable may be there and empty)
        let given = |text: &Option<String>| text.clone().filter(|t| !t.trim().is_empty());
        let (join, advertise) = (given(&self.join), given(&self.advertise));
        let files = self.cluster_files();
        if !self.cluster && join.is_none() && advertise.is_none() && self.cluster_listen.is_none() {
            return Ok(None);
        }
        Ok(Some(ClusterConfig {
            listen: self.cluster_listen,
            advertise,
            join: join.as_deref().map(Join::from_str).transpose()?,
            files,
            founding_wait: Duration::from_secs(self.founding_wait),
        }))
    }

    fn cluster_files(&self) -> Option<ClusterFiles> {
        Some(ClusterFiles {
            cert: self.cluster_cert.clone()?,
            key: self.cluster_key.clone()?,
            ca: self.cluster_ca.clone()?,
            secret: self.cluster_secret_file.clone()?,
        })
    }
}

/// Stack of each worker thread. Code that runs code (a command, its hooks,
/// what they attack, the hooks of that) nests deep, and a stack overflow
/// takes the server down. Release builds need under 1 MB, unoptimized ones
/// more than tokio's default of 2 MB. Only what is used takes memory.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK_BYTES)
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mudd=info,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Parse CLI arguments
    let args = Args::parse();

    // Build config from CLI args
    let cluster = args.cluster_config()?;
    let config = Config {
        bind_addr: args.bind,
        db_path: args.database,
        static_dir: args.static_dir,
        cluster,
        limits: RateLimits {
            auth: args.auth_limit,
            commands: args.command_limit,
        },
        ping_every: Duration::from_secs(args.ping_every),
    };

    // Signals are handled from here on, startup included
    let mut stop = mudd::shutdown_on_signals();
    let server = tokio::select! {
        server = Server::new(config) => server?,
        _ = stop.wait_for(|stop| *stop) => {
            tracing::info!("stopped during startup");
            return Ok(());
        }
    };
    server.run(stop).await?;

    Ok(())
}
