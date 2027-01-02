//! TestCluster: several real mudd processes forming one Raft cluster
//!
//! Certificates are made with the `openssl` CLI, as an operator would (one
//! CA; one node certificate with subjectAltName DNS:mudd-cluster, shared by
//! the nodes), plus a shared secret file. Node 1 starts from a normal
//! `mudd_init`; every other node from `mudd_init --empty`, joining node 1.

use std::collections::BTreeMap;
use std::fs::File;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use reqwest::Client;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::server::{ChildGuard, die_with_parent, find_binary_path, log_tail, spawn_mudd};

/// A player's game connection to one node
pub struct ClusterPlayer {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl ClusterPlayer {
    pub async fn connect(node: &ClusterNode, universe: &str, token: &str) -> Result<Self> {
        let url = format!(
            "ws://{}/ws?universe={}&token={}",
            node.http, universe, token
        );
        let (ws, _) = tokio_tungstenite::connect_async(url).await?;
        Ok(Self { ws })
    }

    pub async fn command(&mut self, text: &str) -> Result<()> {
        use futures_util::SinkExt;
        let msg = serde_json::json!({"type": "command", "text": text}).to_string();
        self.ws
            .send(tokio_tungstenite::tungstenite::Message::Text(msg.into()))
            .await?;
        Ok(())
    }

    /// Read messages until one mentions `needle` (anywhere in its JSON);
    /// that message
    pub async fn wait_for(&mut self, needle: &str, limit: Duration) -> Result<serde_json::Value> {
        Ok(self.wait_for_seen(needle, limit).await?.0)
    }

    /// As `wait_for`, also returning the messages read before it
    pub async fn wait_for_seen(
        &mut self,
        needle: &str,
        limit: Duration,
    ) -> Result<(serde_json::Value, Vec<String>)> {
        use futures_util::StreamExt;
        let deadline = tokio::time::Instant::now() + limit;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let next = tokio::time::timeout(left, self.ws.next()).await;
            match next {
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) => {
                    if text.contains(needle) {
                        return Ok((serde_json::from_str(&text)?, seen));
                    }
                    seen.push(text.to_string());
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(e))) => anyhow::bail!("connection error: {} (seen: {:?})", e, seen),
                Ok(None) => anyhow::bail!("connection closed (seen: {:?})", seen),
                Err(_) => anyhow::bail!(
                    "no message with {:?} within {:?} (seen: {:?})",
                    needle,
                    limit,
                    seen
                ),
            }
        }
    }
}

/// One cluster member
pub struct ClusterNode {
    pub http: SocketAddr,
    pub cluster_addr: String,
    pub db_path: PathBuf,
    pub log_path: PathBuf,
    args: Vec<String>,
    child: ChildGuard,
}

impl ClusterNode {
    pub fn base_url(&self) -> String {
        format!("http://{}", self.http)
    }
}

/// Cluster files made with openssl
pub struct ClusterCerts {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub ca: PathBuf,
    pub secret: PathBuf,
}

/// A node that the cluster let in, not running
pub struct Joiner {
    name: String,
    args: Vec<String>,
    cluster_addr: String,
    link: Link,
}

/// A cluster of mudd processes in one temp dir
pub struct TestCluster {
    pub dir: TempDir,
    pub certs: ClusterCerts,
    pub nodes: Vec<ClusterNode>,
    pub client: Client,
    mudd: PathBuf,
    /// By node index: what its peers reach it over, where not directly
    links: BTreeMap<usize, Link>,
    /// Made with `--cluster` and invitations, not with `certs`
    by_invitation: bool,
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// A port that passes connections on to another
struct Link {
    addr: SocketAddr,
    /// Bytes per second it carries towards the other port (0: none)
    rate: Arc<AtomicUsize>,
    breaks: Arc<Breaks>,
}

/// When a link breaks a connection off
struct Breaks {
    /// After this many bytes of it
    after: AtomicUsize,
    /// How many it has
    count: AtomicUsize,
}

impl Link {
    async fn to(port: u16, bytes_per_second: usize) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let rate = Arc::new(AtomicUsize::new(bytes_per_second));
        let breaks = Arc::new(Breaks {
            after: AtomicUsize::new(usize::MAX),
            count: AtomicUsize::new(0),
        });
        let link = Self {
            addr,
            rate: rate.clone(),
            breaks: breaks.clone(),
        };
        tokio::spawn(async move {
            while let Ok((from, _)) = listener.accept().await {
                tokio::spawn(carry(from, port, rate.clone(), breaks.clone()));
            }
        });
        Ok(link)
    }
}

/// Pass one connection on, at `rate` towards `port`
async fn carry(
    from: TcpStream,
    port: u16,
    rate: Arc<AtomicUsize>,
    breaks: Arc<Breaks>,
) -> std::io::Result<()> {
    let to = TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut from_read, mut from_write) = from.into_split();
    let (mut to_read, mut to_write) = to.into_split();
    let towards = async {
        let mut buf = vec![0u8; 64 * 1024];
        // When the link is done with what it took so far. Sleeps last longer
        // than asked, and there are many short ones: what one overran is
        // taken off the next.
        const OVERRUN: Duration = Duration::from_millis(50);
        let mut free = tokio::time::Instant::now();
        let mut carried = 0;
        loop {
            let n = from_read.read(&mut buf).await?;
            if n == 0 {
                return to_write.shutdown().await;
            }
            while rate.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            carried += n;
            if carried > breaks.after.load(Ordering::Relaxed) {
                breaks.count.fetch_add(1, Ordering::Relaxed);
                return Err(std::io::ErrorKind::ConnectionReset.into());
            }
            to_write.write_all(&buf[..n]).await?;
            let taken = n as f64 / rate.load(Ordering::Relaxed) as f64;
            free = free.max(tokio::time::Instant::now() - OVERRUN) + Duration::from_secs_f64(taken);
            tokio::time::sleep_until(free).await;
        }
    };
    let back = tokio::io::copy(&mut to_read, &mut from_write);
    tokio::pin!(back);
    tokio::select! {
        sent = towards => sent?,
        _ = &mut back => return Ok(()),
    }
    back.await.map(drop)
}

fn remove_database(db: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", db.display(), suffix));
    }
}

fn openssl(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        anyhow::bail!(
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// A CA and a node certificate for DNS:mudd-cluster, and a secret
pub fn make_certs(dir: &Path, secret: &str) -> Result<ClusterCerts> {
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    let mut ca = vec!["req", "-x509"];
    ca.extend_from_slice(&ec);
    ca.extend_from_slice(&[
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "2",
        "-subj",
        "/CN=mudd-test-ca",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    openssl(dir, &ca)?;
    let mut csr = vec!["req"];
    csr.extend_from_slice(&ec);
    csr.extend_from_slice(&[
        "-keyout",
        "node.key",
        "-out",
        "node.csr",
        "-subj",
        "/CN=mudd-cluster",
    ]);
    openssl(dir, &csr)?;
    std::fs::write(
        dir.join("node.ext"),
        "subjectAltName=DNS:mudd-cluster\nbasicConstraints=CA:FALSE\n\
         keyUsage=digitalSignature\nextendedKeyUsage=serverAuth,clientAuth\n",
    )?;
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "node.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "node.pem",
            "-days",
            "2",
            "-extfile",
            "node.ext",
        ],
    )?;
    std::fs::write(dir.join("secret"), format!("{}\n", secret))?;
    Ok(ClusterCerts {
        cert: dir.join("node.pem"),
        key: dir.join("node.key"),
        ca: dir.join("ca.pem"),
        secret: dir.join("secret"),
    })
}

/// Only a node that starts over needs to listen for its old cluster
const FOUND_AT_ONCE: &str = "--founding-wait=0";

impl TestCluster {
    fn new() -> Result<Self> {
        let dir = TempDir::new()?;
        let certs = make_certs(dir.path(), "cluster-test-secret-0123456789")?;
        Ok(Self {
            client: Client::builder().timeout(Duration::from_secs(5)).build()?,
            mudd: find_binary_path("mudd")?,
            certs,
            dir,
            nodes: Vec::new(),
            links: BTreeMap::new(),
            by_invitation: false,
        })
    }

    /// Start `n` nodes the short way, without certificates: node 1 with
    /// `--cluster`, each other with an invitation and no database
    pub async fn start_by_invitation(n: usize) -> Result<Self> {
        let mut cluster = Self::new()?;
        cluster.by_invitation = true;
        cluster.run_init(&cluster.dir.path().join("node1.db"), false)?;
        cluster.launch_short(&["--cluster", FOUND_AT_ONCE]).await?;
        for _ in 1..n {
            let invitation = cluster.invitation(0)?;
            cluster.launch_short(&["--join", &invitation]).await?;
        }
        cluster.wait_for_voters(n).await?;
        Ok(cluster)
    }

    /// Start the next node with `args`. (The address is what a server finds
    /// out by itself, were there not several on this machine.)
    pub async fn launch_short(&mut self, args: &[&str]) -> Result<()> {
        let name = format!("node{}", self.nodes.len() + 1);
        let addr = format!("127.0.0.1:{}", free_port()?);
        let limits = ["--auth-limit", "0", "--command-limit", "0"];
        let advertise = ["--advertise", &addr];
        let args = advertise.iter().chain(args).chain(&limits);
        let args = args.map(|a| a.to_string()).collect();
        self.launch(&name, args, addr).await
    }

    /// An invitation from node `i`, which may be running
    pub fn invitation(&self, i: usize) -> Result<String> {
        match self.offline(i, &["invite"])? {
            (true, text) => Ok(text.trim().to_string()),
            (false, why) => anyhow::bail!(why),
        }
    }

    /// From its next start on, node `i` has only these arguments about the
    /// cluster
    pub fn set_cluster_args(&mut self, i: usize, args: &[&str]) {
        let limits = ["--auth-limit", "0", "--command-limit", "0"];
        let args = args.iter().chain(&limits);
        self.nodes[i].args = args.map(|a| a.to_string()).collect();
    }

    /// As [`Self::set_cluster_args`]; returns the arguments it had
    pub fn replace_cluster_args(&mut self, i: usize, args: &[&str]) -> Vec<String> {
        let before = std::mem::take(&mut self.nodes[i].args);
        self.nodes[i].args = args.iter().map(|a| a.to_string()).collect();
        before
    }

    /// From its next start on, node `i` has another value for this option
    pub fn replace_arg(&mut self, i: usize, option: &str, value: &str) {
        let args = &mut self.nodes[i].args;
        let at = args.iter().position(|a| a == option).expect("option");
        args[at + 1] = value.to_string();
    }

    /// Delete node `i`'s database: a new disk
    pub fn lose_disk(&mut self, i: usize) {
        self.stop(i);
        remove_database(&self.nodes[i].db_path);
    }

    /// Start `n` nodes: node 1, then each other node joining it
    pub async fn start(n: usize) -> Result<Self> {
        let mut cluster = Self::new()?;
        cluster.add_first().await?;
        for _ in 1..n {
            cluster.add_joiner(None).await?;
        }
        cluster.wait_for_voters(n).await?;
        Ok(cluster)
    }

    /// Wait until as many of the `n` nodes vote as will, and all know it:
    /// until then the others may not have a majority without the primary
    async fn wait_for_voters(&self, n: usize) -> Result<()> {
        // (an odd number, at most 5; one left over stands by)
        let voters = [1, 1, 3, 3, 5][n.min(5) - 1];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !self.all_see(n, voters)? {
            if tokio::time::Instant::now() > deadline {
                anyhow::bail!("not {voters} voters of {n} everywhere\n{}", self.logs());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// Whether every node reports `n` members, `voters` of them voting
    fn all_see(&self, n: usize, voters: usize) -> Result<bool> {
        for i in 0..self.nodes.len() {
            let status = self.status(i)?;
            let members = status["members"].as_array().map_or(&[][..], |m| m);
            let voting = members.iter().filter(|m| m["voter"] == true).count();
            if (members.len(), voting) != (n, voters) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn cluster_args(&self, cluster_port: u16, secret: Option<&Path>) -> Vec<String> {
        self.cluster_args_with(cluster_port, &self.certs, secret)
    }

    fn cluster_args_with(
        &self,
        cluster_port: u16,
        certs: &ClusterCerts,
        secret: Option<&Path>,
    ) -> Vec<String> {
        let addr = format!("127.0.0.1:{}", cluster_port);
        vec![
            "--advertise".into(),
            addr.clone(),
            "--cluster-listen".into(),
            addr,
            "--cluster-cert".into(),
            certs.cert.display().to_string(),
            "--cluster-key".into(),
            certs.key.display().to_string(),
            "--cluster-ca".into(),
            certs.ca.display().to_string(),
            "--cluster-secret-file".into(),
            secret.unwrap_or(&certs.secret).display().to_string(),
            "--auth-limit".into(),
            "0".into(),
            "--command-limit".into(),
            "0".into(),
        ]
    }

    fn run_init(&self, db: &Path, empty: bool) -> Result<()> {
        let init = find_binary_path("mudd_init")?;
        let log = self.dir.path().join(format!(
            "{}.init.log",
            db.file_stem().unwrap().to_string_lossy()
        ));
        let out = File::create(&log)?;
        let mut cmd = Command::new(&init);
        die_with_parent(&mut cmd)
            .arg("--database")
            .arg(db)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out.try_clone()?))
            .stderr(Stdio::from(out));
        if empty {
            cmd.arg("--empty");
        } else {
            cmd.arg("--lib-dir")
                .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("lib"))
                .env("MUDD_ADMIN_USERNAME", "cluster_admin")
                .env("MUDD_ADMIN_PASSWORD", "testpass123");
        }
        let status = ChildGuard::new(cmd.spawn()?).wait()?;
        if !status.success() {
            anyhow::bail!("mudd_init failed:\n{}", log_tail(&log, 30));
        }
        Ok(())
    }

    async fn launch(
        &mut self,
        name: &str,
        mut args: Vec<String>,
        mut cluster_addr: String,
    ) -> Result<()> {
        let db_path = self.dir.path().join(format!("{}.db", name));
        let log_path = self.dir.path().join(format!("{}.log", name));
        // Ports are picked by bind-and-release, so another test's process
        // can take one first: then try again. If the cluster port was the
        // one taken, the node never got as far as joining, so it retries
        // with a new one; if the HTTP port was, it keeps its cluster port
        // (peers know that address) and only the HTTP port changes.
        let mut attempt = 0;
        let (http, child) = loop {
            attempt += 1;
            let http: SocketAddr = format!("127.0.0.1:{}", free_port()?).parse()?;
            // The log is appended to: look only at what this attempt wrote
            let log_start = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0) as usize;
            match spawn_mudd(
                &self.client,
                &self.mudd,
                http,
                &db_path,
                &args,
                &log_path,
                self.dir.path(),
            )
            .await
            {
                Ok(child) => break (http, child),
                Err(e) if attempt < 4 && e.to_string().contains("Address already in use") => {
                    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                    let this_attempt = log.get(log_start..).unwrap_or_default();
                    if !this_attempt.contains("cluster port listening") {
                        let port = free_port()?;
                        let new_addr = format!("127.0.0.1:{}", port);
                        for arg in args.iter_mut() {
                            if *arg == cluster_addr {
                                *arg = new_addr.clone();
                            }
                        }
                        cluster_addr = new_addr;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
        };
        self.nodes.push(ClusterNode {
            http,
            cluster_addr,
            db_path,
            log_path,
            args,
            child,
        });
        Ok(())
    }

    async fn add_first(&mut self) -> Result<()> {
        self.run_init(&self.dir.path().join("node1.db"), false)?;
        let port = free_port()?;
        let mut args = self.cluster_args(port, None);
        args.push(FOUND_AT_ONCE.to_string());
        self.launch("node1", args, format!("127.0.0.1:{}", port))
            .await
    }

    /// Start a new empty node joining node 1 (with another secret file, if
    /// given); its index in `nodes`
    pub async fn add_joiner(&mut self, secret: Option<&Path>) -> Result<usize> {
        self.add_joiner_with(None, secret).await
    }

    /// Start a new empty node joining node 1 with its own certificates
    /// (e.g. from another CA)
    pub async fn add_joiner_with(
        &mut self,
        certs: Option<&ClusterCerts>,
        secret: Option<&Path>,
    ) -> Result<usize> {
        self.add_joiner_full(certs, secret, None).await
    }

    /// Start a new empty node joining node 1, running `sql` on its database
    /// first (to simulate a node that crashed part way through joining)
    pub async fn add_joiner_after_sql(&mut self, sql: &str) -> Result<usize> {
        self.add_joiner_full(None, None, Some(sql)).await
    }

    async fn add_joiner_full(
        &mut self,
        certs: Option<&ClusterCerts>,
        secret: Option<&Path>,
        sql: Option<&str>,
    ) -> Result<usize> {
        let name = format!("node{}", self.nodes.len() + 1);
        let db = self.dir.path().join(format!("{}.db", name));
        self.run_init(&db, true)?;
        if let Some(sql) = sql {
            let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", db.display())).await?;
            sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await?;
            pool.close().await;
        }
        let port = free_port()?;
        let mut args = self.cluster_args_with(port, certs.unwrap_or(&self.certs), secret);
        args.push("--join".into());
        args.push(self.nodes[0].cluster_addr.clone());
        self.launch(&name, args, format!("127.0.0.1:{}", port))
            .await?;
        Ok(self.nodes.len() - 1)
    }

    /// Let a node in that stops before any data reaches it; start it with
    /// [`Self::launch_joiner`]
    pub async fn join_and_exit(&mut self) -> Result<Joiner> {
        // (enough for it to be called back, not for the data)
        let (joiner, db) = self.joiner_behind_link(20_000).await?;
        let log = self.dir.path().join(format!("{}.first.log", joiner.name));
        let http = format!("127.0.0.1:{}", free_port()?).parse()?;
        let advertised = joiner.link.addr.to_string();
        let start = spawn_mudd(
            &self.client,
            &self.mudd,
            http,
            &db,
            &joiner.args,
            &log,
            self.dir.path(),
        );
        let let_in = async {
            while !self.admin(0, &["status"])?.1.contains(&advertised) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::Ok(())
        };
        // (giving up on `start` kills the process)
        tokio::select! {
            started = start => {
                started?;
                anyhow::bail!("started without any data")
            }
            let_in = let_in => let_in?,
        }
        Ok(joiner)
    }

    /// Like [`Self::launch_joiner`], but at another address than the cluster
    /// let it in at, and after it has voted
    pub async fn launch_joiner_elsewhere(&mut self, mut joiner: Joiner) -> Result<usize> {
        let new = format!("127.0.0.1:{}", free_port()?);
        // (--advertise and --cluster-listen)
        joiner.args[1] = new.clone();
        joiner.args[3] = new.clone();
        joiner.cluster_addr = new;
        let db = self.dir.path().join(format!("{}.db", joiner.name));
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(db);
        let pool = sqlx::SqlitePool::connect_with(options).await?;
        sqlx::query("INSERT OR IGNORE INTO raft_vote (id, term, node_id) VALUES (1, 1, 1)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO raft_meta (key, value) VALUES ('node_id', '2')")
            .execute(&pool)
            .await?;
        pool.close().await;
        self.launch_joiner(joiner).await
    }

    /// Start a node that [`Self::join_and_exit`] let in; its index in `nodes`
    pub async fn launch_joiner(&mut self, joiner: Joiner) -> Result<usize> {
        joiner.link.rate.store(usize::MAX, Ordering::Relaxed);
        self.launch(&joiner.name, joiner.args, joiner.cluster_addr)
            .await?;
        Ok(self.nodes.len() - 1)
    }

    /// Start a new node whose peers reach it over a link that carries
    /// `bytes_per_second`; its index in `nodes`
    pub async fn add_joiner_on_slow_link(&mut self, bytes_per_second: usize) -> Result<usize> {
        let (joiner, _) = self.joiner_behind_link(bytes_per_second).await?;
        self.launch(&joiner.name, joiner.args, joiner.cluster_addr)
            .await?;
        let i = self.nodes.len() - 1;
        self.links.insert(i, joiner.link);
        Ok(i)
    }

    /// Stop every node, run `sql` on each database, and start them all
    pub async fn restart_all_after_sql(&mut self, sql: &str) -> Result<()> {
        for i in 0..self.nodes.len() {
            self.stop(i);
        }
        for node in &self.nodes {
            let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&node.db_path);
            let pool = sqlx::SqlitePool::connect_with(options).await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await?;
            pool.close().await;
        }
        let all: Vec<usize> = (0..self.nodes.len()).collect();
        self.start_together(&all).await
    }

    /// Start stopped nodes at once (one alone has no leader to wait for)
    pub async fn start_together(&mut self, which: &[usize]) -> Result<()> {
        let starts = which.iter().map(|&i| self.respawn(i));
        let children = futures_util::future::try_join_all(starts).await?;
        for (&i, child) in which.iter().zip(children) {
            self.nodes[i].child = child;
        }
        Ok(())
    }

    /// Node `i`'s database, to prepare it while the node is stopped
    pub async fn writable_pool(&self, i: usize) -> Result<sqlx::SqlitePool> {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&self.nodes[i].db_path);
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1);
        Ok(pool.connect_with(options).await?)
    }

    /// Run `mudd_init` on node `i`'s database (stopped) with this mudlib, as
    /// an upgrade does
    pub fn upgrade(&self, i: usize, lib_dir: &Path) -> Result<()> {
        let out = Command::new(find_binary_path("mudd_init")?)
            .arg("--database")
            .arg(&self.nodes[i].db_path)
            .arg("--lib-dir")
            .arg(lib_dir)
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            anyhow::bail!("mudd_init: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(())
    }

    /// Change what the link to node `i` carries (0: nothing)
    pub fn set_link(&self, i: usize, bytes_per_second: usize) {
        self.links[&i]
            .rate
            .store(bytes_per_second, Ordering::Relaxed);
    }

    /// Have the link to node `i` break connections off after this many bytes;
    /// returns how many it has broken off so far
    pub fn break_link_after(&self, i: usize, bytes: usize) -> usize {
        let breaks = &self.links[&i].breaks;
        breaks.after.store(bytes, Ordering::Relaxed);
        breaks.count.load(Ordering::Relaxed)
    }

    /// Stop node `i` where it is, its connections open
    pub fn freeze(&self, i: usize) -> Result<()> {
        Ok(self.nodes[i].child.freeze()?)
    }

    /// Let node `i` run on
    pub fn thaw(&self, i: usize) -> Result<()> {
        Ok(self.nodes[i].child.thaw()?)
    }

    /// A new empty node, and its database, that peers reach over a link
    async fn joiner_behind_link(&self, bytes_per_second: usize) -> Result<(Joiner, PathBuf)> {
        let name = format!("node{}", self.nodes.len() + 1);
        let db = self.dir.path().join(format!("{}.db", name));
        self.run_init(&db, true)?;
        let port = free_port()?;
        let link = Link::to(port, bytes_per_second).await?;
        let mut args = self.cluster_args(port, None);
        args[1] = link.addr.to_string();
        args.push("--join".into());
        let members = self.nodes.iter().map(|n| n.cluster_addr.as_str());
        args.push(members.collect::<Vec<_>>().join(","));
        let joiner = Joiner {
            name,
            args,
            cluster_addr: format!("127.0.0.1:{}", port),
            link,
        };
        Ok((joiner, db))
    }

    /// Start a new node on an HTTP port that is taken: why it failed
    pub async fn add_joiner_on_taken_port(&mut self) -> Result<String> {
        let (joiner, db) = self.joiner_behind_link(usize::MAX).await?;
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let log = self.dir.path().join(format!("{}.taken.log", joiner.name));
        let started = spawn_mudd(
            &self.client,
            &self.mudd,
            taken.local_addr()?,
            &db,
            &joiner.args,
            &log,
            self.dir.path(),
        )
        .await;
        match started {
            Ok(_) => anyhow::bail!("started on a port that was taken"),
            Err(e) => Ok(e.to_string()),
        }
    }

    /// Start a new node with node `i`'s cluster address (and a port of its
    /// own behind it): why it failed
    pub async fn join_with_address_of(&mut self, i: usize) -> Result<String> {
        let (mut joiner, db) = self.joiner_behind_link(usize::MAX).await?;
        joiner.args[1] = self.nodes[i].cluster_addr.clone();
        let log = self.dir.path().join(format!("{}.log", joiner.name));
        let http = format!("127.0.0.1:{}", free_port()?).parse()?;
        let dir = self.dir.path();
        let start = spawn_mudd(&self.client, &self.mudd, http, &db, &joiner.args, &log, dir);
        let started = start.await;
        // (a second try starts from nothing, too)
        let _ = std::fs::remove_file(&log);
        remove_database(&db);
        match started {
            Ok(_) => anyhow::bail!("started with another node's address"),
            Err(e) => Ok(e.to_string()),
        }
    }

    /// Stop node `i` and give it a new, empty database, as if its disk had
    /// been replaced; it is not started
    pub fn wipe(&mut self, i: usize) -> Result<()> {
        self.new_database(i, true)
    }

    /// Like [`Self::wipe`], but the database is a new server's (as the
    /// container makes one when it finds none)
    pub fn start_over(&mut self, i: usize) -> Result<()> {
        let args = &mut self.nodes[i].args;
        args.retain(|a| a != FOUND_AT_ONCE);
        self.new_database(i, false)
    }

    fn new_database(&mut self, i: usize, empty: bool) -> Result<()> {
        self.stop(i);
        let db = self.nodes[i].db_path.clone();
        remove_database(&db);
        self.run_init(&db, empty)
    }

    /// Give node `i` further arguments from its next start on
    pub fn add_args(&mut self, i: usize, args: &[&str]) {
        let args = args.iter().map(|a| a.to_string());
        self.nodes[i].args.extend(args);
    }

    /// Run `mudd_admin` on node `i`'s database: (success, output)
    pub fn offline(&self, i: usize, args: &[&str]) -> Result<(bool, String)> {
        let out = Command::new(find_binary_path("mudd_admin")?)
            .arg("--database")
            .arg(&self.nodes[i].db_path)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text).into_owned();
        Ok((out.status.success(), text))
    }

    /// Start a server of its own, no part of this cluster but with its
    /// certificates and secret; its index in `nodes`
    pub async fn add_stranger(&mut self) -> Result<usize> {
        let name = format!("node{}", self.nodes.len() + 1);
        self.run_init(&self.dir.path().join(format!("{}.db", name)), false)?;
        let port = free_port()?;
        let mut args = self.cluster_args(port, None);
        args.push(FOUND_AT_ONCE.to_string());
        self.launch(&name, args, format!("127.0.0.1:{}", port))
            .await?;
        Ok(self.nodes.len() - 1)
    }

    /// Stop node `i` and start it again at another cluster address
    pub async fn move_node(&mut self, i: usize) -> Result<()> {
        self.stop(i);
        let old = self.nodes[i].cluster_addr.clone();
        let new = format!("127.0.0.1:{}", free_port()?);
        let node = &mut self.nodes[i];
        for arg in node.args.iter_mut().filter(|a| **a == old) {
            *arg = new.clone();
        }
        node.cluster_addr = new;
        self.restart(i).await
    }

    /// Ask node `i` to stop (SIGTERM) and wait for it to exit cleanly
    pub fn stop_cleanly(&mut self, i: usize) -> Result<()> {
        match self.nodes[i].child.terminate(Duration::from_secs(20))? {
            Some(status) if status.success() => Ok(()),
            other => anyhow::bail!("node {} did not stop cleanly: {:?}", i + 1, other),
        }
    }

    /// Whether node `i` exits by itself within `limit`
    pub async fn exits_within(&mut self, i: usize, limit: Duration) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if self.nodes[i].child.try_wait()?.is_some() {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(false)
    }

    /// Node `i`'s view of the cluster (Null if it does not answer)
    pub fn status(&self, i: usize) -> Result<serde_json::Value> {
        let (_, out) = self.admin(i, &["status"])?;
        Ok(serde_json::from_str(&out).unwrap_or_default())
    }

    /// Every row of every game table on node `i`, as text: what all members
    /// must agree on once they have applied the same log
    pub async fn game_data(&self, i: usize) -> Result<BTreeMap<String, Vec<String>>> {
        let pool = self.pool(i).await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table'
             AND name NOT LIKE 'raft_%' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&pool)
        .await?;
        let mut data = BTreeMap::new();
        for table in tables {
            let columns: Vec<String> =
                sqlx::query_scalar("SELECT 'quote(' || name || ')' FROM pragma_table_info(?)")
                    .bind(&table)
                    .fetch_all(&pool)
                    .await?;
            let rows = format!(
                "SELECT {} AS line FROM {} ORDER BY line",
                columns.join(" || ',' || "),
                table
            );
            let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(rows))
                .fetch_all(&pool)
                .await?;
            data.insert(table, rows);
        }
        pool.close().await;
        Ok(data)
    }

    /// Run `mudd_admin cluster --node <node i> ... <args>`, or on node `i`'s
    /// database: (success, stdout and stderr)
    pub fn admin(&self, i: usize, args: &[&str]) -> Result<(bool, String)> {
        if self.by_invitation {
            return self.offline(i, &[&["cluster"], args].concat());
        }
        let out = self.admin_command(i, args)?.output()?;
        Ok((
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        ))
    }

    /// Like [`Self::admin`], without waiting for it
    pub fn start_admin(&self, i: usize, args: &[&str]) -> Result<std::process::Child> {
        let mut command = self.admin_command(i, args)?;
        Ok(command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?)
    }

    fn admin_command(&self, i: usize, args: &[&str]) -> Result<Command> {
        let mut command = Command::new(find_binary_path("mudd_admin")?);
        command
            .arg("cluster")
            .arg("--node")
            .arg(&self.nodes[i].cluster_addr)
            .arg("--cluster-ca")
            .arg(&self.certs.ca)
            .arg("--cluster-secret-file")
            .arg(&self.certs.secret)
            .args(args)
            .stdin(Stdio::null());
        Ok(command)
    }

    /// Put a Lua script where run_script finds it (`scripts/<name>` under
    /// the nodes' working directory)
    pub fn add_script(&self, name: &str, source: &str) -> Result<()> {
        let dir = self.dir.path().join("scripts");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(name), source)?;
        Ok(())
    }

    /// Register an account through node `i`: (account id, token)
    pub async fn register(&self, i: usize, username: &str) -> Result<(String, String)> {
        let resp = self
            .client
            .post(format!("{}/auth/register", self.nodes[i].base_url()))
            .json(&serde_json::json!({"username": username, "password": "testpass123"}))
            .send()
            .await?;
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("register via node {}: {} {}", i + 1, status, body);
        }
        Ok((
            body["account_id"].as_str().unwrap_or_default().to_string(),
            body["token"].as_str().unwrap_or_default().to_string(),
        ))
    }

    /// Create universe `id` through node `i` with the cave adventure loaded
    /// and the portal set (as the cluster admin)
    pub async fn seed_world(&self, i: usize, id: &str) -> Result<()> {
        let cave = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/cave_adventure.lua"),
        )?;
        self.add_script("cave.lua", &cave)?;
        let base = self.nodes[i].base_url();
        let login: serde_json::Value = self
            .client
            .post(format!("{}/auth/login", base))
            .json(&serde_json::json!({"username": "cluster_admin", "password": "testpass123"}))
            .send()
            .await?
            .json()
            .await?;
        let token = login["token"].as_str().unwrap_or_default().to_string();
        let world = serde_json::json!({"id": id, "name": id,
            "script": "cave.lua", "portal": "/rooms/cave-entrance"});
        let resp = self
            .client
            .post(format!("{}/universe/create", base))
            .bearer_auth(&token)
            .json(&world)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("create: {} {}", resp.status(), resp.text().await?);
        }
        Ok(())
    }

    /// Run a script (put there with add_script) in `universe` through node
    /// `i`, as the cluster admin; its result
    pub async fn run_script(&self, i: usize, universe: &str, script: &str) -> Result<String> {
        let base = self.nodes[i].base_url();
        let login: serde_json::Value = self
            .client
            .post(format!("{}/auth/login", base))
            .json(&serde_json::json!({"username": "cluster_admin", "password": "testpass123"}))
            .send()
            .await?
            .json()
            .await?;
        let token = login["token"].as_str().unwrap_or_default().to_string();
        let resp: serde_json::Value = self
            .client
            .post(format!("{}/universe/{}/run_script", base, universe))
            // (the test decides how long is too long)
            .timeout(Duration::from_secs(60))
            .bearer_auth(&token)
            .json(&serde_json::json!({"script": script}))
            .send()
            .await?
            .json()
            .await?;
        let result = resp["result"].as_str();
        // (or what went wrong)
        Ok(result.map_or_else(|| resp.to_string(), str::to_string))
    }

    /// The nodes whose log says they became primary
    pub fn primaries(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                std::fs::read_to_string(&n.log_path)
                    .map(|log| log.contains("is the primary"))
                    .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The last lines of every node's log (for failure messages)
    pub fn logs(&self) -> String {
        self.nodes
            .iter()
            .enumerate()
            .map(|(i, n)| format!("---- node {} ----\n{}", i + 1, log_tail(&n.log_path, 25)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Stop node `i` (its database stays)
    pub fn stop(&mut self, i: usize) {
        self.nodes[i].child.kill();
    }

    /// Node `i`'s process again. While it was down, another test's may have
    /// taken one of its ports: wait for that one to be done with it.
    async fn respawn(&self, i: usize) -> Result<ChildGuard> {
        let node = &self.nodes[i];
        let mut attempt = 0;
        loop {
            attempt += 1;
            let started = spawn_mudd(
                &self.client,
                &self.mudd,
                node.http,
                &node.db_path,
                &node.args,
                &node.log_path,
                self.dir.path(),
            )
            .await;
            match started {
                Err(e) if attempt < 20 && e.to_string().contains("Address already in use") => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                done => return done,
            }
        }
    }

    /// Start node `i` again with the same arguments and database
    pub async fn restart(&mut self, i: usize) -> Result<()> {
        let child = self.respawn(i).await?;
        self.nodes[i].child = child;
        Ok(())
    }

    /// A read connection to node `i`'s database
    pub async fn pool(&self, i: usize) -> Result<sqlx::SqlitePool> {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        let options = SqliteConnectOptions::new()
            .filename(&self.nodes[i].db_path)
            .read_only(true);
        Ok(SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?)
    }

    /// Poll `query` (a single-value SELECT) on node `i` until it returns
    /// `want` or `limit` passes; the last value seen
    pub async fn wait_for(&self, i: usize, query: &str, want: i64, limit: Duration) -> i64 {
        let deadline = tokio::time::Instant::now() + limit;
        let mut last = -1;
        while tokio::time::Instant::now() < deadline {
            if let Ok(pool) = self.pool(i).await {
                if let Ok(v) = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query))
                    .fetch_one(&pool)
                    .await
                {
                    last = v;
                }
                pool.close().await;
                if last == want {
                    return last;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        last
    }
}
