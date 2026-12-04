use serde::Deserialize;
use std::{
    collections::{hash_map::RandomState, HashSet},
    env,
    error::Error,
    fs,
    hash::{BuildHasher, Hash, Hasher},
    io::{self, Write},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{self as aio, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{lookup_host, TcpListener, TcpStream},
    sync::{mpsc, oneshot, Semaphore},
    task::JoinSet,
    time::{sleep, timeout},
};

const V6: usize = 0;
const V4: usize = 1;
const SHARDS: usize = 64;
const SLOTS: usize = 256;
const EARLY_FAILURE_WINDOW: Duration = Duration::from_secs(5);
const RETRY_V4_TTL: Duration = Duration::from_secs(30);

struct Entry {
    key: Box<[u8]>,
    route: usize,
    expiry: Instant,
    provenance: Provenance,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provenance {
    Response,
    EarlyV6Failure,
    RecoveredV4,
}

// Fixed size, single-slot lookup. Collisions only cause misses, never a wrong hit.
struct Cache {
    hash: RandomState,
    shards: Vec<Mutex<Vec<Option<Entry>>>>,
    ttl: Duration,
}
impl Cache {
    fn new(ttl: Duration) -> Self {
        Self {
            hash: RandomState::new(),
            shards: (0..SHARDS)
                .map(|_| Mutex::new((0..SLOTS).map(|_| None).collect()))
                .collect(),
            ttl,
        }
    }
    fn index(&self, key: &[u8]) -> (usize, usize) {
        let mut h = self.hash.build_hasher();
        key.hash(&mut h);
        let i = h.finish() as usize;
        (i % SHARDS, (i / SHARDS) % SLOTS)
    }
    fn get(&self, key: &[u8]) -> Option<(usize, bool)> {
        if self.ttl.is_zero() {
            return None;
        }
        let (shard, slot) = self.index(key);
        let guard = self.shards[shard].lock().unwrap();
        guard[slot]
            .as_ref()
            .filter(|e| e.key.as_ref() == key && Instant::now() < e.expiry)
            .map(|e| (e.route, e.provenance != Provenance::Response))
    }
    fn put(&self, key: &[u8], route: usize) {
        if self.ttl.is_zero() {
            return;
        }
        let (shard, slot) = self.index(key);
        let mut guard = self.shards[shard].lock().unwrap();
        let now = Instant::now();
        let mut provenance = Provenance::Response;
        if let Some(e) = &guard[slot] {
            if e.route == route && e.key.as_ref() == key && now < e.expiry {
                if e.provenance != Provenance::EarlyV6Failure {
                    return;
                }
                provenance = Provenance::RecoveredV4;
            }
        }
        guard[slot] = Some(Entry {
            key: key.into(),
            route,
            expiry: now + self.ttl,
            provenance,
        });
    }

    fn note_v6_failure(&self, key: &[u8]) {
        if self.ttl.is_zero() {
            return;
        }
        let (shard, slot) = self.index(key);
        let mut guard = self.shards[shard].lock().unwrap();
        let now = Instant::now();
        if let Some(e) = &mut guard[slot] {
            if e.route == V4 && e.key.as_ref() == key && now < e.expiry {
                // Preserve any existing deadline. A confirmed v4 route
                // should not be preempted by another optimistic v6 reply.
                if e.provenance == Provenance::Response {
                    e.provenance = Provenance::RecoveredV4;
                }
                return;
            }
        }
        guard[slot] = Some(Entry {
            key: key.into(),
            route: V4,
            expiry: now + self.ttl.min(RETRY_V4_TTL),
            provenance: Provenance::EarlyV6Failure,
        });
    }
}

enum Endpoint {
    Ip(SocketAddr),
    Dns {
        host: String,
        port: u16,
        cache: Mutex<Resolved>,
    },
}

#[derive(Default)]
struct Resolved {
    addresses: Arc<[SocketAddr]>,
    preferred: Option<SocketAddr>,
}

impl Resolved {
    fn refresh(&mut self, addresses: Vec<SocketAddr>) {
        if addresses.is_empty() {
            return;
        }
        self.preferred = self.preferred.filter(|a| addresses.contains(a));
        self.addresses = addresses.into();
    }
}

fn same_endpoint(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && a.ip().to_canonical() == b.ip().to_canonical()
}

fn valid_hostname(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl Endpoint {
    fn parse(addr: &str, label: &str) -> Result<Self, AnyError> {
        let invalid = || -> AnyError {
            format!(
                "[{label}].address must be hostname:port, IPv4:port or [IPv6]:port (port 1–65535)"
            )
            .into()
        };
        if let Ok(ip) = addr.parse::<SocketAddr>() {
            if ip.port() == 0 || ip.ip().is_unspecified() {
                return Err(invalid());
            }
            return Ok(Self::Ip(ip));
        }
        let (host, port) = addr.rsplit_once(':').ok_or_else(invalid)?;
        let labels = host.strip_suffix('.').unwrap_or(host);
        if !valid_hostname(labels) {
            return Err(invalid());
        }
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|&port| port != 0)
            .ok_or_else(invalid)?;
        Ok(Self::Dns {
            host: host.to_owned(),
            port,
            cache: Mutex::new(Resolved::default()),
        })
    }

    async fn refresh_loop(
        &self,
        listen: SocketAddr,
        refresh: Duration,
        label: &str,
        first: oneshot::Sender<()>,
    ) {
        let Self::Dns { host, port, cache } = self else {
            return;
        };
        let mut first = Some(first);
        let mut failed_before = false;
        loop {
            let mut addresses = Vec::new();
            if let Ok(results) = lookup_host((host.as_str(), *port)).await {
                for addr in results {
                    if !addr.ip().is_unspecified()
                        && !same_endpoint(addr, listen)
                        && !addresses.contains(&addr)
                    {
                        addresses.push(addr);
                        if addresses.len() == 8 {
                            break;
                        }
                    }
                }
            }
            let failed = addresses.is_empty();
            if failed {
                if !failed_before {
                    eprintln!("{label}: upstream DNS returned no usable address; retrying");
                }
            } else {
                cache.lock().unwrap().refresh(addresses);
                if failed_before {
                    eprintln!("{label}: upstream DNS recovered");
                }
            }
            failed_before = failed;
            if let Some(first) = first.take() {
                let _ = first.send(());
            }
            sleep(if failed {
                refresh.min(Duration::from_secs(5))
            } else {
                refresh
            })
            .await;
        }
    }

    async fn connect(&self) -> io::Result<TcpStream> {
        let Self::Dns { cache, .. } = self else {
            let Self::Ip(addr) = self else { unreachable!() };
            return TcpStream::connect(*addr).await;
        };
        let (addresses, preferred) = {
            let cache = cache.lock().unwrap();
            (cache.addresses.clone(), cache.preferred)
        };
        let mut candidates = preferred
            .into_iter()
            .chain(
                addresses
                    .iter()
                    .copied()
                    .filter(|addr| Some(*addr) != preferred),
            )
            .peekable();
        let first = candidates
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no cached upstream address"))?;
        if candidates.peek().is_none() {
            return TcpStream::connect(first).await;
        }
        // Race only TCP dials, not SOCKS requests. A slow first address can
        // still win, while an unreachable address cannot block the other family.
        let mut pending = JoinSet::new();
        pending.spawn(async move { (first, TcpStream::connect(first).await) });
        let mut delay = Duration::from_millis(if preferred.is_some() { 150 } else { 50 });
        let mut error = io::Error::new(io::ErrorKind::NotConnected, "upstream dial failed");
        loop {
            if pending.is_empty() {
                let Some(addr) = candidates.next() else {
                    return Err(error);
                };
                pending.spawn(async move { (addr, TcpStream::connect(addr).await) });
            }
            let completed = if candidates.peek().is_some() {
                match timeout(delay, pending.join_next()).await {
                    Ok(result) => result,
                    Err(_) => {
                        let addr = candidates.next().expect("peek found an address");
                        pending.spawn(async move { (addr, TcpStream::connect(addr).await) });
                        delay = Duration::from_millis(50);
                        continue;
                    }
                }
            } else {
                pending.join_next().await
            };
            match completed {
                Some(Ok((addr, Ok(socket)))) => {
                    if preferred != Some(addr) {
                        let mut cache = cache.lock().unwrap();
                        if cache.addresses.contains(&addr) {
                            cache.preferred = Some(addr);
                        }
                    }
                    return Ok(socket);
                }
                Some(Ok((_, Err(e)))) => {
                    error = e;
                    if let Some(addr) = candidates.next() {
                        pending.spawn(async move { (addr, TcpStream::connect(addr).await) });
                    }
                }
                Some(Err(_)) | None => {}
            }
        }
    }
}

struct Upstream {
    endpoint: Endpoint,
    auth: Option<Vec<u8>>,
    connect_grace: Duration,
}
type AnyError = Box<dyn Error + Send + Sync>;
impl Upstream {
    fn new(addr: &str, prefix: &str) -> Result<Self, AnyError> {
        fn read(name: &str) -> Result<Option<String>, AnyError> {
            match env::var(name) {
                Ok(s) => Ok(Some(s)),
                Err(env::VarError::NotPresent) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        Self::configured(
            addr,
            read(&format!("{prefix}_USER"))?,
            read(&format!("{prefix}_PASS"))?,
            prefix,
            value(&format!("{prefix}_CONNECT_GRACE_MS"), 0, 0, 10_000)?,
        )
    }

    fn configured(
        addr: &str,
        user: Option<String>,
        pass: Option<String>,
        label: &str,
        connect_grace_ms: u64,
    ) -> Result<Self, AnyError> {
        let auth = match (user, pass) {
            (None, None) => None,
            (Some(u), Some(p)) if (1..=255).contains(&u.len()) && (1..=255).contains(&p.len()) => {
                let mut msg = vec![1, u.len() as u8];
                msg.extend(u.as_bytes());
                msg.push(p.len() as u8);
                msg.extend(p.as_bytes());
                Some(msg)
            }
            _ => {
                return Err(format!(
                    "{label}: username and password must both be 1–255 UTF-8 bytes"
                )
                .into())
            }
        };
        Ok(Self {
            endpoint: Endpoint::parse(addr, label)?,
            auth,
            connect_grace: Duration::from_millis(check(
                connect_grace_ms,
                0,
                10_000,
                &format!("[{label}].connect_grace_ms"),
            )?),
        })
    }
}
struct AccessRecord {
    time: jiff::Timestamp,
    target: String,
    port: u16,
    route: &'static str,
    peer: Option<SocketAddr>,
}

struct AccessLog {
    sender: mpsc::Sender<AccessRecord>,
    dropped: Arc<AtomicUsize>,
}

impl AccessLog {
    fn start(enabled: bool) -> io::Result<Option<Self>> {
        if !enabled {
            return Ok(None);
        }
        let (sender, mut receiver) = mpsc::channel::<AccessRecord>(1024);
        let dropped = Arc::new(AtomicUsize::new(0));
        let worker_dropped = Arc::clone(&dropped);
        thread::Builder::new()
            .name("socks-route-access-log".to_string())
            .spawn(move || {
                let stderr = io::stderr();
                while let Some(entry) = receiver.blocking_recv() {
                    let mut out = stderr.lock();
                    let skipped = worker_dropped.swap(0, Ordering::Relaxed);
                    if skipped != 0 {
                        let _ = writeln!(out, "socks-route access-log: dropped={skipped}");
                    }
                    let peer = entry
                        .peer
                        .map_or_else(|| "-".to_owned(), |addr| addr.to_string());
                    if writeln!(
                        out,
                        "{} access target={:?} port={} route={} upstream={}",
                        entry.time, entry.target, entry.port, entry.route, peer,
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Some(Self { sender, dropped }))
    }

    fn record(&self, req: &[u8], route: usize, peer: Option<SocketAddr>) {
        let port = u16::from_be_bytes([req[req.len() - 2], req[req.len() - 1]]);
        let target = match req[3] {
            1 => Ipv4Addr::new(req[4], req[5], req[6], req[7]).to_string(),
            3 => String::from_utf8_lossy(&req[5..req.len() - 2]).into_owned(),
            4 => {
                let addr: [u8; 16] = req[4..20].try_into().expect("validated IPv6 request");
                Ipv6Addr::from(addr).to_string()
            }
            _ => return,
        };
        let record = AccessRecord {
            time: jiff::Timestamp::now(),
            target,
            port,
            route: if route == V6 { "v6" } else { "v4" },
            peer,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.sender.try_send(record) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Config {
    listen: SocketAddr,
    access_log: Option<AccessLog>,
    routes: [Upstream; 2],
    primary: Duration,
    backup: Duration,
    fallback_delay: Duration,
    client_timeout: Duration,
    dns_refresh: Duration,
    cache: Cache,
    force_v4_domains: HashSet<Box<[u8]>>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid SOCKS5 frame")
}

async fn read_addr(s: &mut TcpStream, buf: &mut [u8; 262]) -> io::Result<usize> {
    let size = match buf[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => {
            s.read_exact(&mut buf[4..5]).await?;
            if buf[4] == 0 {
                return Err(invalid());
            }
            let end = 5 + buf[4] as usize + 2;
            s.read_exact(&mut buf[5..end]).await?;
            return Ok(end);
        }
        _ => return Err(invalid()),
    };
    s.read_exact(&mut buf[4..4 + size]).await?;
    Ok(4 + size)
}

async fn send_failure(s: &mut TcpStream, rep: u8) -> io::Result<()> {
    s.write_all(&[5, rep, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    s.shutdown().await
}

async fn client_request(s: &mut TcpStream, req: &mut [u8; 262]) -> io::Result<usize> {
    let mut hello = [0; 2];
    s.read_exact(&mut hello).await?;
    if hello[0] != 5 || hello[1] == 0 {
        return Err(invalid());
    }
    let mut methods = [0; 255];
    let offered = &mut methods[..hello[1] as usize];
    s.read_exact(offered).await?;
    if !offered.contains(&0) {
        s.write_all(&[5, 255]).await?;
        return Err(invalid());
    }
    s.write_all(&[5, 0]).await?;
    s.read_exact(&mut req[..4]).await?;
    if req[0] != 5 || req[2] != 0 {
        return Err(invalid());
    }
    if !matches!(req[3], 1 | 3 | 4) {
        send_failure(s, 8).await?;
        return Err(invalid());
    }
    // Drain the complete request before refusing an unsupported command.
    // Closing with unread input can reset the connection before the reply is read.
    let len = read_addr(s, req).await?;
    if req[1] != 1 {
        send_failure(s, 7).await?;
        return Err(invalid());
    }
    Ok(len)
}

struct Connected {
    socket: TcpStream,
    reply: [u8; 262],
    reply_len: usize,
}
enum AttemptError {
    Io,
    Rejected(u8),
}
impl From<io::Error> for AttemptError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}
async fn dial(up: &Upstream, req: &[u8]) -> Result<Connected, AttemptError> {
    let mut socket = up.endpoint.connect().await?;
    socket.set_nodelay(true)?;
    let method = if up.auth.is_some() { 2 } else { 0 };
    socket.write_all(&[5, 1, method]).await?;
    let mut selection = [0; 2];
    socket.read_exact(&mut selection).await?;
    if selection != [5, method] {
        return Err(AttemptError::Io);
    }
    if let Some(auth) = &up.auth {
        socket.write_all(auth).await?;
        socket.read_exact(&mut selection).await?;
        if selection != [1, 0] {
            return Err(AttemptError::Io);
        }
    }
    socket.write_all(req).await?;
    let mut reply = [0; 262];
    socket.read_exact(&mut reply[..4]).await?;
    if reply[0] != 5 || reply[2] != 0 {
        return Err(AttemptError::Io);
    }
    if reply[1] != 0 {
        return Err(AttemptError::Rejected(reply[1]));
    }
    let reply_len = read_addr(&mut socket, &mut reply).await?;
    Ok(Connected {
        socket,
        reply,
        reply_len,
    })
}

struct ReadyRoute {
    index: usize,
    connected: Connected,
}

async fn try_route(
    cfg: &Config,
    index: usize,
    budget: Duration,
    req: &[u8],
) -> Result<ReadyRoute, AttemptError> {
    let up = &cfg.routes[index];
    let connected = timeout(budget, dial(up, req))
        .await
        .map_err(|_| AttemptError::Io)??;
    // A quiet socket cannot prove reachability, but it may be a valid
    // client-first protocol. Let it compete only after the opt-in window.
    if !up.connect_grace.is_zero() {
        let mut byte = [0; 1];
        if matches!(
            timeout(up.connect_grace, connected.socket.peek(&mut byte)).await,
            Ok(Ok(0) | Err(_))
        ) {
            return Err(AttemptError::Io);
        }
    }
    Ok(ReadyRoute { index, connected })
}

fn reject_code(err: AttemptError) -> Option<u8> {
    match err {
        AttemptError::Rejected(code) => Some(code),
        AttemptError::Io => None,
    }
}

fn both_failed(first: AttemptError, second: AttemptError) -> u8 {
    reject_code(second)
        .or_else(|| reject_code(first))
        .unwrap_or(1)
}

async fn select_route(
    cfg: &Config,
    first: usize,
    has_backup: bool,
    retry_v4: bool,
    req: &[u8],
) -> Result<ReadyRoute, u8> {
    if !has_backup {
        return try_route(cfg, first, cfg.backup, req)
            .await
            .map_err(|err| reject_code(err).unwrap_or(1));
    }

    let preferred = try_route(
        cfg,
        first,
        if retry_v4 { cfg.backup } else { cfg.primary },
        req,
    );
    tokio::pin!(preferred);
    let initial = if retry_v4 || cfg.fallback_delay.is_zero() {
        Ok(preferred.as_mut().await)
    } else {
        timeout(cfg.fallback_delay, preferred.as_mut()).await
    };
    match initial {
        Ok(Ok(route)) => return Ok(route),
        Ok(Err(error)) => {
            return try_route(cfg, first ^ 1, cfg.backup, req)
                .await
                .map_err(|backup| both_failed(error, backup))
        }
        Err(_) => {}
    }

    // Race handshakes, not client traffic. Dropping either future closes
    // its connection. A failure does not cancel the other route.
    let alternate = try_route(cfg, first ^ 1, cfg.backup, req);
    tokio::pin!(alternate);
    tokio::select! {
        biased;
        result = &mut preferred => match result {
            Ok(route) => Ok(route),
            Err(error) => alternate.await.map_err(|backup| both_failed(error, backup)),
        },
        result = &mut alternate => match result {
            Ok(route) => Ok(route),
            Err(error) => preferred.await.map_err(|primary| both_failed(primary, error)),
        },
    }
}

fn parse_forced_v4(names: Vec<String>) -> Result<HashSet<Box<[u8]>>, AnyError> {
    names
        .into_iter()
        .map(|name| {
            let name = name.strip_suffix('.').unwrap_or(&name);
            if !valid_hostname(name) {
                return Err(
                    "force_v4_domains must contain exact DNS names without ports or wildcards"
                        .into(),
                );
            }
            Ok(name.to_ascii_lowercase().into_bytes().into_boxed_slice())
        })
        .collect()
}

// Observe only the beginning of the selected stream. This never restarts the
// stream or writes any client payload a second time.
struct RouteFeedback<'a> {
    socket: &'a mut TcpStream,
    watch: Option<(&'a Cache, &'a [u8])>,
    route: usize,
    started: Instant,
    sent_payload: bool,
    client_shutdown: bool,
}

impl RouteFeedback<'_> {
    fn failed(&mut self) {
        if let Some((cache, key)) = self.watch.take() {
            if self.route == V6
                && self.started.elapsed() <= EARLY_FAILURE_WINDOW
                && (!self.client_shutdown || self.sent_payload)
            {
                cache.note_v6_failure(key);
            }
        }
    }
}

impl AsyncRead for RouteFeedback<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let can_read = buf.remaining() != 0;
        let poll = Pin::new(&mut *self.socket).poll_read(cx, buf);
        if self.watch.is_some() {
            match &poll {
                Poll::Ready(Ok(())) if buf.filled().len() > before => {
                    if let Some((cache, key)) = self.watch.take() {
                        cache.put(key, self.route);
                    }
                }
                Poll::Ready(Ok(())) if can_read => self.failed(),
                Poll::Ready(Err(_)) => self.failed(),
                _ => {}
            }
        }
        poll
    }
}

impl AsyncWrite for RouteFeedback<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut *self.socket).poll_write(cx, buf);
        if self.watch.is_some() {
            match &poll {
                Poll::Ready(Ok(n)) if *n != 0 => self.sent_payload = true,
                Poll::Ready(Err(_)) => self.failed(),
                _ => {}
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.client_shutdown = true;
        Pin::new(&mut *self.socket).poll_shutdown(cx)
    }
}

enum FirstExchange {
    Keep { read: usize, sent: usize },
    Retry { read: usize },
}

// Wait for whichever peer becomes readable. Before a client write has
// succeeded, a failed v6 leg can be replaced without losing or replaying data.
async fn first_exchange(
    client: &mut TcpStream,
    upstream: &TcpStream,
    held: &mut [u8],
) -> io::Result<FirstExchange> {
    let mut remote_byte = [0; 1];
    let read = tokio::select! {
        biased;
        remote = upstream.peek(&mut remote_byte) => {
            return Ok(match remote {
                Ok(0) | Err(_) => FirstExchange::Retry { read: 0 },
                Ok(_) => FirstExchange::Keep { read: 0, sent: 0 },
            });
        }
        client = client.read(held) => client?,
    };
    if read == 0 {
        return Ok(FirstExchange::Keep { read: 0, sent: 0 });
    }
    // Both operations are cancellation safe. If the write returns a
    // positive byte count, those bytes irrevocably belong to this connection.
    tokio::select! {
        biased;
        remote = upstream.peek(&mut remote_byte) => Ok(match remote {
            Ok(0) | Err(_) => FirstExchange::Retry { read },
            Ok(_) => FirstExchange::Keep { read, sent: 0 },
        }),
        written = async {
            loop {
                upstream.writable().await?;
                match upstream.try_write(&held[..read]) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                    result => break result,
                }
            }
        } => Ok(match written {
            Ok(0) | Err(_) => FirstExchange::Retry { read },
            Ok(sent) => FirstExchange::Keep { read, sent },
        }),
    }
}

async fn handle(mut client: TcpStream, cfg: &Config) -> io::Result<()> {
    client.set_nodelay(true)?;
    let mut req = [0; 262];
    let len = timeout(cfg.client_timeout, client_request(&mut client, &mut req)).await??;

    // Only the cache key is normalized. The original SOCKS address goes upstream.
    let mut key_buf = [0; 257];
    let hostname = req[3] == 3;
    let key = if hostname {
        let host = &req[5..len - 2];
        let n = host.len();
        key_buf[..n].copy_from_slice(host);
        key_buf[..n].make_ascii_lowercase();
        key_buf[n..n + 2].copy_from_slice(&req[len - 2..len]);
        &key_buf[..n + 2]
    } else {
        &key_buf[..0]
    };

    let forced_v4 = hostname && !cfg.force_v4_domains.is_empty() && {
        let host = &key[..key.len() - 2];
        cfg.force_v4_domains
            .contains(host.strip_suffix(b".").unwrap_or(host))
    };
    let cached = if hostname && !forced_v4 {
        cfg.cache.get(key)
    } else {
        None
    };
    let (first, retry_v4) =
        cached.unwrap_or((if req[3] == 1 || forced_v4 { V4 } else { V6 }, false));
    // IP literals have a fixed family. A forced-v4 domain only tries that exit.
    let two_routes = hostname && !forced_v4;
    let picked = match select_route(cfg, first, two_routes, retry_v4, &req[..len]).await {
        Ok(route) => route,
        Err(rep) => return timeout(cfg.client_timeout, send_failure(&mut client, rep)).await?,
    };
    let mut remote = picked.connected;
    timeout(
        cfg.client_timeout,
        client.write_all(&remote.reply[..remote.reply_len]),
    )
    .await??;
    let started = Instant::now();
    let mut route = picked.index;
    // Only the eligible v6 leg participates in the first-exchange check.
    let mut held = Vec::new();
    let (read, sent) = if two_routes && route == V6 && !retry_v4 {
        held.resize(4096, 0);
        match first_exchange(&mut client, &remote.socket, &mut held).await? {
            FirstExchange::Keep { read, sent } => (read, sent),
            FirstExchange::Retry { read } => {
                cfg.cache.note_v6_failure(key);
                drop(remote);
                remote = try_route(cfg, V4, cfg.backup, &req[..len])
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::ConnectionAborted, "both upstreams failed")
                    })?
                    .connected;
                route = V4;
                (read, 0)
            }
        }
    } else {
        (0, 0)
    };
    if let Some(log) = &cfg.access_log {
        log.record(&req[..len], route, remote.socket.peer_addr().ok());
    }
    // Route feedback runs at most once. The forwarding loop does not wait for
    // traffic, spawn extra tasks, or repeatedly access the route cache.
    if two_routes && !cfg.cache.ttl.is_zero() {
        let mut observed = RouteFeedback {
            socket: &mut remote.socket,
            watch: Some((&cfg.cache, key)),
            route,
            started,
            sent_payload: sent != 0,
            client_shutdown: false,
        };
        if sent < read {
            observed.write_all(&held[sent..read]).await?;
        }
        drop(held);
        aio::copy_bidirectional_with_sizes(&mut client, &mut observed, 32 * 1024, 32 * 1024)
            .await?;
    } else {
        if sent < read {
            remote.socket.write_all(&held[sent..read]).await?;
        }
        drop(held);
        aio::copy_bidirectional_with_sizes(&mut client, &mut remote.socket, 32 * 1024, 32 * 1024)
            .await?;
    }
    Ok(())
}

fn value<T: std::str::FromStr>(name: &str, default: T, min: T, max: T) -> Result<T, AnyError>
where
    T: PartialOrd,
{
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default),
        Ok(s) => match s.parse::<T>() {
            Ok(n) if n >= min && n <= max => Ok(n),
            _ => Err(format!("invalid {name}; see README for allowed range").into()),
        },
        Err(e) => Err(e.into()),
    }
}

async fn run(cfg: Config, max_connections: usize) -> io::Result<()> {
    let listener = TcpListener::bind(cfg.listen).await?;
    let listen = listener.local_addr()?;
    let slots = Arc::new(Semaphore::new(max_connections));
    let cfg = Arc::new(cfg);
    let mut ready = Vec::new();
    for (i, label) in ["v6", "v4"].into_iter().enumerate() {
        if matches!(cfg.routes[i].endpoint, Endpoint::Dns { .. }) {
            let cfg = Arc::clone(&cfg);
            let (tx, rx) = oneshot::channel();
            ready.push(rx);
            tokio::spawn(async move {
                cfg.routes[i]
                    .endpoint
                    .refresh_loop(listen, cfg.dns_refresh, label, tx)
                    .await;
            });
        }
    }
    if timeout(Duration::from_secs(3), async {
        for rx in ready {
            let _ = rx.await;
        }
    })
    .await
    .is_err()
    {
        eprintln!("upstream DNS is still resolving; starting listener");
    }
    eprintln!("socks-route listening on {listen}");
    loop {
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        match listener.accept().await {
            Ok((client, _)) => {
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = handle(client, &cfg).await;
                });
            }
            Err(e) => {
                drop(permit);
                eprintln!("accept: {e}");
                sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRoute {
    address: String,
    username: Option<String>,
    password: Option<String>,
    connect_grace_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: Option<SocketAddr>,
    access_log: Option<bool>,
    first_timeout_ms: Option<u64>,
    final_timeout_ms: Option<u64>,
    fallback_delay_ms: Option<u64>,
    client_timeout_ms: Option<u64>,
    route_ttl_secs: Option<u64>,
    upstream_dns_refresh_secs: Option<u64>,
    force_v4_domains: Option<Vec<String>>,
    max_connections: Option<usize>,
    workers: Option<usize>,
    v6: FileRoute,
    v4: FileRoute,
}
fn check<T: PartialOrd>(n: T, min: T, max: T, name: &str) -> Result<T, AnyError> {
    if n >= min && n <= max {
        Ok(n)
    } else {
        Err(format!("{name} out of range; see README").into())
    }
}

fn from_file(path: &str) -> Result<(Config, usize, usize), AnyError> {
    let input =
        fs::read_to_string(path).map_err(|e| format!("cannot read configuration {path:?}: {e}"))?;
    let raw: FileConfig = toml::from_str(&input).map_err(|e| {
        // Parser diagnostics can contain credentials, so report only the location.
        let location = e.span().map_or(String::new(), |span| {
            let line = input.as_bytes()[..span.start.min(input.len())]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
                + 1;
            format!(" near line {line}")
        });
        format!(
            "invalid TOML configuration{location}; check field names, types and required tables"
        )
    })?;
    let v6 = raw.v6;
    let v4 = raw.v4;
    let cfg = Config {
        listen: raw
            .listen
            .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 10808))),
        access_log: AccessLog::start(raw.access_log.unwrap_or(false))?,
        routes: [
            Upstream::configured(
                &v6.address,
                v6.username,
                v6.password,
                "v6",
                v6.connect_grace_ms.unwrap_or(0),
            )?,
            Upstream::configured(
                &v4.address,
                v4.username,
                v4.password,
                "v4",
                v4.connect_grace_ms.unwrap_or(0),
            )?,
        ],
        force_v4_domains: parse_forced_v4(raw.force_v4_domains.unwrap_or_default())?,
        primary: Duration::from_millis(check(
            raw.first_timeout_ms.unwrap_or(800),
            1,
            60_000,
            "first_timeout_ms",
        )?),
        backup: Duration::from_millis(check(
            raw.final_timeout_ms.unwrap_or(4000),
            1,
            60_000,
            "final_timeout_ms",
        )?),
        fallback_delay: Duration::from_millis(check(
            raw.fallback_delay_ms.unwrap_or(250),
            0,
            60_000,
            "fallback_delay_ms",
        )?),
        client_timeout: Duration::from_millis(check(
            raw.client_timeout_ms.unwrap_or(3000),
            1,
            60_000,
            "client_timeout_ms",
        )?),
        dns_refresh: Duration::from_secs(check(
            raw.upstream_dns_refresh_secs.unwrap_or(60),
            1,
            86_400,
            "upstream_dns_refresh_secs",
        )?),
        cache: Cache::new(Duration::from_secs(check(
            raw.route_ttl_secs.unwrap_or(600),
            0,
            86_400,
            "route_ttl_secs",
        )?)),
    };
    let slots = check(
        raw.max_connections.unwrap_or(4096),
        1,
        65_536,
        "max_connections",
    )?;
    let workers = check(raw.workers.unwrap_or(2), 1, 64, "workers")?;
    Ok((cfg, slots, workers))
}

fn from_cli(args: &[String]) -> Result<(Config, usize, usize), AnyError> {
    let listen = args
        .get(2)
        .map(String::as_str)
        .unwrap_or("127.0.0.1:10808")
        .parse()?;
    let cfg = Config {
        listen,
        access_log: AccessLog::start(match env::var("ACCESS_LOG").as_deref() {
            Ok("true" | "1") => true,
            Ok("false" | "0") | Err(env::VarError::NotPresent) => false,
            _ => return Err("ACCESS_LOG must be true, false, 1 or 0".into()),
        })?,
        routes: [
            Upstream::new(&args[0], "V6")?,
            Upstream::new(&args[1], "V4")?,
        ],
        force_v4_domains: parse_forced_v4(match env::var("FORCE_V4_DOMAINS") {
            Ok(value) if !value.trim().is_empty() => value
                .split(',')
                .map(|name| name.trim().to_owned())
                .collect(),
            Ok(_) | Err(env::VarError::NotPresent) => Vec::new(),
            Err(e) => return Err(e.into()),
        })?,
        primary: Duration::from_millis(value("FIRST_TIMEOUT_MS", 800, 1, 60_000)?),
        backup: Duration::from_millis(value("FINAL_TIMEOUT_MS", 4000, 1, 60_000)?),
        fallback_delay: Duration::from_millis(value("FALLBACK_DELAY_MS", 250, 0, 60_000)?),
        client_timeout: Duration::from_millis(value("CLIENT_TIMEOUT_MS", 3000, 1, 60_000)?),
        dns_refresh: Duration::from_secs(value("UPSTREAM_DNS_REFRESH_SECS", 60, 1, 86_400)?),
        cache: Cache::new(Duration::from_secs(value(
            "ROUTE_TTL_SECS",
            600,
            0,
            86_400,
        )?)),
    };
    Ok((
        cfg,
        value("MAX_CONNECTIONS", 4096, 1, 65_536)?,
        value("WORKERS", 2, 1, 64)?,
    ))
}

fn main() -> Result<(), AnyError> {
    let args: Vec<_> = env::args().skip(1).collect();
    let usage = "Usage: socks-route --config <file.toml>\n       socks-route <v6-exit-host:port> <v4-exit-host:port> [loopback-IP:port]";
    let (cfg, max_connections, workers) = match args.as_slice() {
        [option] if matches!(option.as_str(), "-h" | "--help") => {
            println!("{usage}");
            return Ok(());
        }
        [option] if matches!(option.as_str(), "-V" | "--version") => {
            println!("socks-route {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        [option, path] if option == "--config" => from_file(path)?,
        [first, ..] if !first.starts_with('-') && (2..=3).contains(&args.len()) => from_cli(&args)?,
        _ => return Err(usage.into()),
    };
    if !cfg.listen.ip().is_loopback() {
        return Err("listen address must be loopback (local SOCKS has no authentication)".into());
    }
    if cfg
        .routes
        .iter()
        .any(|up| matches!(up.endpoint, Endpoint::Ip(a) if same_endpoint(a, cfg.listen)))
    {
        return Err("upstream must not point to this listener".into());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_io()
        .enable_time()
        .worker_threads(workers)
        .build()?
        .block_on(run(cfg, max_connections))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_accepts_ips_and_hostnames() {
        for s in ["192.0.2.1:80", "[2001:db8::1]:80"] {
            assert!(matches!(Endpoint::parse(s, "v4").unwrap(), Endpoint::Ip(_)));
        }
        for s in [
            "localhost:80",
            "exit.example.net:443",
            "exit.example.net.:443",
        ] {
            assert!(matches!(
                Endpoint::parse(s, "v4").unwrap(),
                Endpoint::Dns { .. }
            ));
        }
        for s in [
            "https://exit.example.net:443",
            "exit.example.net",
            "exit.example.net:0",
            "2001:db8::1:443",
            "192.0.2.1:65536",
            "[::]:80",
            "0.0.0.0:80",
        ] {
            assert!(Endpoint::parse(s, "v4").is_err(), "{s}");
        }
    }

    #[test]
    fn dns_refresh_keeps_stale_on_failure_and_forgets_removed_preference() {
        let a = "192.0.2.1:80".parse().unwrap();
        let b = "[2001:db8::1]:80".parse().unwrap();
        let mut state = Resolved::default();
        state.refresh(vec![a, b]);
        state.preferred = Some(a);
        state.refresh(vec![]);
        assert_eq!(&*state.addresses, &[a, b]);
        assert_eq!(state.preferred, Some(a));
        state.refresh(vec![b, a]);
        assert_eq!(state.preferred, Some(a));
        state.refresh(vec![b]);
        assert_eq!(&*state.addresses, &[b]);
        assert_eq!(state.preferred, None);
    }

    #[test]
    fn mapped_ipv6_cannot_bypass_self_connect_check() {
        assert!(same_endpoint(
            "127.0.0.1:80".parse().unwrap(),
            "[::ffff:127.0.0.1]:80".parse().unwrap()
        ));
    }
}
