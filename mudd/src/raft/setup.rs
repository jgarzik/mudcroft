//! How a server takes part in a cluster: from its command line, or as it
//! remembers it.
//!
//! What a server was told once, or worked out, it keeps in its database
//! (`raft_meta`, which is its own and never copied to others), so that it is
//! started without cluster arguments from then on.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::db::files;

use super::invitation::{ClusterSecret, Invitation};
use super::storage;
use super::transport::{ClusterFiles, ClusterSecurity, PeerClient};
use super::writer::ClusterSetup;

/// The port servers reach each other at, unless told otherwise
pub const DEFAULT_PORT: u16 = 7420;

/// See [`ClusterConfig::founding_wait`]
pub const FOUNDING_WAIT: Duration = Duration::from_secs(5);

/// How long to wait for the network that leads to the other servers, and for
/// any if there are none
const NETWORK_WAIT: Duration = Duration::from_secs(60);
const NETWORK_WAIT_ALONE: Duration = Duration::from_secs(10);

/// How long the server on this machine may take to answer a tool
const LOCAL_LIMIT: Duration = Duration::from_secs(3);

/// How long a name may take to look up
const LOOKUP_LIMIT: Duration = Duration::from_secs(2);

/// What the command line says about the cluster
#[derive(Debug, Clone)]
pub struct ClusterConfig {
    /// Address the cluster port listens on (None: every one of this
    /// machine's, and the port of `advertise`)
    pub listen: Option<SocketAddr>,
    /// Where the other servers reach this one: `host` or `host:port` (None:
    /// found out)
    pub advertise: Option<String>,
    /// The cluster to join, for a new server (ignored once it has joined)
    pub join: Option<Join>,
    /// The operator's own certificates and secret (None: the cluster has made
    /// its own)
    pub files: Option<ClusterFiles>,
    /// How long the first node of a new cluster listens for one that has a
    /// node at its address already: time enough for the others of that
    /// cluster to miss their leader, elect another, and have it call
    pub founding_wait: Duration,
}

/// How a new server finds its cluster
#[derive(Debug, Clone)]
pub enum Join {
    Invitation(Invitation),
    /// Cluster ports of members (with the operator's own certificates)
    Members(Vec<String>),
}

impl std::str::FromStr for Join {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if Invitation::looks_like(text) {
            return Ok(Self::Invitation(text.parse().map_err(anyhow::Error::msg)?));
        }
        let members = text.split(',').map(|m| m.trim().to_string());
        Ok(Self::Members(members.filter(|m| !m.is_empty()).collect()))
    }
}

/// What a server remembers of its cluster
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Remembered {
    pub secret: ClusterSecret,
    /// As told (None: it finds out its address at every start)
    pub advertise: Option<String>,
    pub listen: Option<SocketAddr>,
    /// Where it is joining, until it has
    pub members: Vec<String>,
}

const KEY: &str = "cluster_setup";

impl Remembered {
    pub async fn read(pool: &SqlitePool) -> Result<Option<Self>> {
        let json = storage::read_meta(pool, KEY).await?;
        Ok(json.as_deref().map(serde_json::from_str).transpose()?)
    }

    async fn write(&self, pool: &SqlitePool) -> Result<()> {
        let mut conn = pool.acquire().await?;
        Ok(storage::write_meta(&mut conn, KEY, self).await?)
    }
}

/// How to take part in the cluster
pub struct Setup {
    pub security: Arc<ClusterSecurity>,
    pub listen: SocketAddr,
    pub advertise: String,
    /// Members to join through
    pub join: Vec<String>,
    pub founding_wait: Duration,
}

impl Setup {
    /// Claim the cluster port
    pub(crate) async fn listen(self) -> Result<ClusterSetup> {
        let listener = TcpListener::bind(self.listen).await;
        let listener = listener.with_context(|| format!("cluster port {}", self.listen))?;
        info!("cluster port listening on {}", self.listen);
        Ok(ClusterSetup {
            security: self.security,
            listener,
            advertise: self.advertise,
            join: self.join,
            founding_wait: self.founding_wait,
        })
    }
}

/// Whether this server's data has yet to arrive from its cluster
pub(crate) async fn awaits_data(setup: Option<&Setup>, pool: &SqlitePool) -> Result<bool> {
    let joining = setup.is_some_and(|s| !s.join.is_empty());
    let let_in = setup.is_some() && storage::has_raft_state(pool).await?;
    Ok((joining || let_in) && !storage::has_applied(pool).await?)
}

/// What to do about a cluster, by the command line and by what this server
/// remembers (None: it is not in one)
///
/// # Errors
/// The command line contradicts itself, or what the database holds.
pub async fn resolve(
    config: Option<&ClusterConfig>,
    pool: &SqlitePool,
    db_path: &str,
) -> Result<Option<Setup>> {
    if let Some(config) = config
        && let Some(files) = &config.files
    {
        return with_files(config, files).map(Some);
    }
    let remembered = Remembered::read(pool).await?;
    if config.is_none() && remembered.is_none() {
        return refuse_to_forget(pool).await.map(|()| None);
    }
    let invitation = match config.and_then(|c| c.join.as_ref()) {
        None => None,
        Some(Join::Invitation(invitation)) => accept(invitation, remembered.as_ref(), pool).await?,
        Some(Join::Members(_)) => bail!(
            "--join takes an invitation: run `mudd_admin --database <its database> invite` on a \
             server of the cluster (or give addresses together with the --cluster-* files)"
        ),
    };
    if remembered.is_none() && invitation.is_none() {
        refuse_to_forget(pool).await?;
    }
    let mut remembered = merge(config, invitation, remembered);
    if storage::read_membership(pool).await?.is_some() {
        // It has joined, and has the data that names the members
        remembered.members.clear();
    }
    // (the secret lets its holder do anything)
    if let Err(e) = files::make_private(Path::new(db_path)) {
        warn!("other users may be able to read {db_path}, with the cluster's secret in it: {e}");
    }
    remembered.write(pool).await?;

    let (advertise, listen) = addresses(&remembered, pool).await?;
    let security =
        ClusterSecurity::from_secret(&remembered.secret, Some(crate::db::SCHEMA_VERSION))?;
    Ok(Some(Setup {
        security: Arc::new(security),
        listen,
        advertise,
        join: remembered.members,
        founding_wait: config.map_or(FOUNDING_WAIT, |c| c.founding_wait),
    }))
}

/// Without its cluster settings, a member of a cluster would only wait for a
/// majority that cannot reach it
async fn refuse_to_forget(pool: &SqlitePool) -> Result<()> {
    let members = storage::read_membership(pool).await?;
    if members.is_some_and(|m| m.nodes().count() > 1) {
        bail!(
            "this server is in a cluster with certificates of its operator's: start it with the \
             same --advertise and --cluster-* arguments as before"
        );
    }
    Ok(())
}

/// The invitation, if it still is to be followed (None: this server has
/// joined that cluster)
async fn accept<'a>(
    invitation: &'a Invitation,
    remembered: Option<&Remembered>,
    pool: &SqlitePool,
) -> Result<Option<&'a Invitation>> {
    let in_cluster = storage::has_raft_state(pool).await?;
    match remembered {
        Some(r) if in_cluster && r.secret == invitation.secret => return Ok(None),
        _ if in_cluster => bail!(
            "--join: this database belongs to another cluster, or is a server of its own: to join \
             give --database a new file, which mudd creates; to go on with this one leave out \
             --join"
        ),
        _ => {}
    }
    super::writer::refuse_to_leave_data(pool, true).await?;
    Ok(Some(invitation))
}

fn merge(
    config: Option<&ClusterConfig>,
    invitation: Option<&Invitation>,
    remembered: Option<Remembered>,
) -> Remembered {
    let mut merged = remembered.unwrap_or_else(|| Remembered {
        secret: ClusterSecret::random(),
        advertise: None,
        listen: None,
        members: Vec::new(),
    });
    if let Some(invitation) = invitation {
        merged.secret = invitation.secret.clone();
        merged.members = invitation.addresses.clone();
    }
    if let Some(config) = config {
        merged.advertise = config.advertise.clone().or(merged.advertise);
        merged.listen = config.listen.or(merged.listen);
    }
    merged
}

/// Where the others reach this server, and where it listens
async fn addresses(remembered: &Remembered, pool: &SqlitePool) -> Result<(String, SocketAddr)> {
    let port = remembered.listen.map_or(DEFAULT_PORT, |l| l.port());
    let only = remembered.listen.filter(|l| !l.ip().is_unspecified());
    let advertise = match (&remembered.advertise, only) {
        (Some(told), _) => with_port(told, port),
        (None, Some(listen)) => listen.to_string(),
        (None, None) => {
            let ip = own_address_soon(&others(remembered, pool).await?).await?;
            let found = SocketAddr::new(ip, port).to_string();
            info!("cluster: the other servers reach this one at {found} (if not: --advertise)");
            found
        }
    };
    refuse_everywhere(&advertise)?;
    let listen = match remembered.listen {
        Some(listen) => listen,
        None => everywhere(&advertise)?,
    };
    Ok((advertise, listen))
}

/// The addresses of other servers, as far as this one knows
async fn others(remembered: &Remembered, pool: &SqlitePool) -> Result<Vec<String>> {
    let own = storage::read_node_id(pool).await?;
    let members = storage::read_membership(pool).await?;
    let members = members.iter().flat_map(|m| m.nodes());
    let others = members.filter(|(id, _)| Some(**id) != own);
    let known = others.map(|(_, node)| node.addr.clone());
    Ok(remembered.members.iter().cloned().chain(known).collect())
}

/// Peers cannot reach a server at "every address"
fn refuse_everywhere(advertise: &str) -> Result<()> {
    let ip = advertise.parse().map(|a: SocketAddr| a.ip());
    if ip.is_ok_and(|ip| ip.is_unspecified()) {
        bail!("--advertise must be an address the other servers can reach, not {advertise}");
    }
    Ok(())
}

fn with_files(config: &ClusterConfig, files: &ClusterFiles) -> Result<Setup> {
    let Some(told) = &config.advertise else {
        bail!("the --cluster-* files need --advertise too");
    };
    let join = match &config.join {
        None => Vec::new(),
        Some(Join::Members(members)) => members.clone(),
        Some(Join::Invitation(_)) => {
            bail!("an invitation is for a cluster without --cluster-* files: leave them out")
        }
    };
    let port = config.listen.map_or(DEFAULT_PORT, |l| l.port());
    let advertise = with_port(told, port);
    refuse_everywhere(&advertise)?;
    Ok(Setup {
        security: Arc::new(ClusterSecurity::load(files)?),
        listen: match config.listen {
            Some(listen) => listen,
            None => everywhere(&advertise)?,
        },
        advertise,
        join,
        founding_wait: config.founding_wait,
    })
}

/// `host:port` for a `host` that may have its port already
fn with_port(host: &str, port: u16) -> String {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return SocketAddr::new(ip, port).to_string();
    }
    match host.rsplit_once(':') {
        Some((_, given)) if given.parse::<u16>().is_ok() => host.to_string(),
        _ => format!("{host}:{port}"),
    }
}

/// Every address of this machine, at the advertised port
fn everywhere(advertise: &str) -> Result<SocketAddr> {
    let port = advertise.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
    let port: u16 = port.with_context(|| format!("no port in {advertise}"))?;
    let v6 = advertise.parse().is_ok_and(|a: SocketAddr| a.is_ipv6());
    Ok((unspecified(v6), port).into())
}

fn unspecified(v6: bool) -> IpAddr {
    match v6 {
        true => Ipv6Addr::UNSPECIFIED.into(),
        false => Ipv4Addr::UNSPECIFIED.into(),
    }
}

/// This machine's address on the way to the other servers, or else to the
/// internet. Nothing is sent: the system only picks the way.
async fn own_address(members: &[String]) -> Option<IpAddr> {
    // (an address set aside for documentation)
    let anywhere = "192.0.2.1:9".to_string();
    for target in members.iter().chain([&anywhere]) {
        let on_the_way = async {
            let target = tokio::net::lookup_host(target).await?.next();
            let target = target.ok_or(std::io::ErrorKind::NotFound)?;
            let socket = tokio::net::UdpSocket::bind((unspecified(target.is_ipv6()), 0)).await?;
            socket.connect(target).await?;
            Ok::<_, std::io::Error>(socket.local_addr()?.ip())
        };
        if let Ok(Ok(ip)) = tokio::time::timeout(LOOKUP_LIMIT, on_the_way).await {
            return Some(ip);
        }
    }
    None
}

/// [`own_address`], once there is a network: a machine that starts may start
/// this server first. One that is alone can do without.
async fn own_address_soon(others: &[String]) -> Result<IpAddr> {
    let limit = match others.is_empty() {
        true => NETWORK_WAIT_ALONE,
        false => NETWORK_WAIT,
    };
    let deadline = Instant::now() + limit;
    let mut told = false;
    loop {
        if let Some(ip) = own_address(others).await {
            return Ok(ip);
        }
        if Instant::now() >= deadline {
            break;
        }
        if !told {
            info!("cluster: waiting for this machine's network");
            told = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if others.is_empty() {
        warn!("cluster: no network: other servers cannot join until this one is restarted");
        return Ok(Ipv4Addr::LOCALHOST.into());
    }
    bail!("this machine has no network, or no way to the other servers of the cluster")
}

/// An invitation to the cluster of the server whose database this is
///
/// # Errors
/// The server has not been started with `--cluster`, or the cluster uses the
/// operator's own certificates.
pub async fn invitation(pool: &SqlitePool) -> Result<Invitation> {
    let (secret, members) = own_cluster(pool).await?;
    Ok(Invitation {
        secret,
        addresses: members.into_iter().map(|(_, addr)| addr).collect(),
    })
}

/// How a tool on a server's machine reaches that server: its address and the
/// cluster's keys, from its database
///
/// # Errors
/// As [`invitation`].
pub async fn own_access(pool: &SqlitePool) -> Result<(String, Arc<ClusterSecurity>)> {
    let (secret, members) = own_cluster(pool).await?;
    let own = storage::read_node_id(pool).await?;
    let here = members.into_iter().find(|(id, _)| Some(*id) == own);
    let (id, advertised) = here.context("this server was removed from its cluster")?;
    let security = Arc::new(ClusterSecurity::from_secret(&secret, None)?);

    // The way that the others take may not work from here (a router that
    // does not lead back in)
    let listen = Remembered::read(pool).await?.and_then(|r| r.listen);
    let local = on_this_machine(match listen {
        Some(listen) => listen,
        None => everywhere(&advertised)?,
    });
    let server = PeerClient::for_node(id, local.to_string(), security.clone());
    let answers = tokio::time::timeout(LOCAL_LIMIT, server.status()).await;
    let addr = match answers {
        Ok(Ok(_)) => local.to_string(),
        _ => advertised,
    };
    Ok((addr, security))
}

/// Where a server that listens there is reached without leaving the machine
fn on_this_machine(listen: SocketAddr) -> SocketAddr {
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, listen.port())
}

async fn own_cluster(pool: &SqlitePool) -> Result<(ClusterSecret, Vec<(u64, String)>)> {
    const FIRST: &str = "start this server with --cluster first (once: it remembers)";
    let remembered = Remembered::read(pool).await?.context(FIRST)?;
    let members = storage::read_membership(pool).await?.context(FIRST)?;
    let members: Vec<(u64, String)> = members
        .nodes()
        .filter(|(_, node)| !node.addr.is_empty())
        .map(|(id, node)| (*id, node.addr.clone()))
        .collect();
    if members.is_empty() {
        bail!(FIRST);
    }
    Ok((remembered.secret, members))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_with_port() {
        for (told, full) in [
            ("10.0.0.1", "10.0.0.1:7420"),
            ("10.0.0.1:99", "10.0.0.1:99"),
            ("mud.example.org", "mud.example.org:7420"),
            ("mud.example.org:99", "mud.example.org:99"),
            ("fe80::1", "[fe80::1]:7420"),
            ("[fe80::1]:99", "[fe80::1]:99"),
        ] {
            assert_eq!(with_port(told, 7420), full);
        }
    }

    /// Told to listen at one address, a server is reached at that one
    #[tokio::test]
    async fn test_listens_where_it_says() {
        let (_dir, pool) = empty_database().await;
        let remembered = Remembered {
            secret: ClusterSecret::random(),
            advertise: None,
            listen: Some("10.0.0.5:7420".parse().unwrap()),
            members: Vec::new(),
        };
        let (advertise, listen) = addresses(&remembered, &pool).await.unwrap();
        assert_eq!(advertise, "10.0.0.5:7420");
        assert_eq!(listen.to_string(), advertise);
    }

    /// A server that was let in, but has no data yet to say by whom, does
    /// not forget whom it asked
    #[tokio::test]
    async fn test_remembers_members_until_it_has_data() {
        let (_dir, pool) = empty_database().await;
        let remembered = Remembered {
            secret: ClusterSecret::random(),
            advertise: Some("10.0.0.5".to_string()),
            listen: None,
            members: vec!["10.0.0.1:7420".to_string()],
        };
        remembered.write(&pool).await.unwrap();
        sqlx::query("INSERT INTO raft_vote (id, term) VALUES (1, 1)")
            .execute(&pool)
            .await
            .unwrap();
        let setup = resolve(None, &pool, "").await.unwrap().unwrap();
        assert_eq!(setup.join, remembered.members);
    }

    async fn empty_database() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db").to_string_lossy().to_string();
        crate::init::create_empty(Path::new(&path)).await.unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        (dir, SqlitePool::connect_with(options).await.unwrap())
    }

    /// What a server was told stays, until it is told something else
    #[test]
    fn test_merge() {
        let config = |advertise: Option<&str>| ClusterConfig {
            listen: None,
            advertise: advertise.map(str::to_string),
            join: None,
            files: None,
            founding_wait: FOUNDING_WAIT,
        };
        let invitation = Invitation {
            secret: ClusterSecret::random(),
            addresses: vec!["a:1".to_string()],
        };
        let first = merge(Some(&config(Some("x"))), Some(&invitation), None);
        assert_eq!(first.secret, invitation.secret);
        let again = merge(None, None, Some(first.clone()));
        assert_eq!(again.advertise.as_deref(), Some("x"));
        assert_eq!(again.members, ["a:1"]);
        let moved = merge(Some(&config(Some("y"))), None, Some(first));
        assert_eq!(moved.advertise.as_deref(), Some("y"));
        assert_eq!(moved.secret, invitation.secret);
    }
}
