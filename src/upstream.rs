//! Upstream clients: UDP, TCP and DoH (optionally through SOCKS5).

use crate::config::GroupCfg;
use crate::dnsmsg;
use arc_swap::ArcSwap;
use hickory_proto::op::Message;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub enum Target {
    Udp(SocketAddr),
    Tcp(SocketAddr),
    Doh {
        url: String,
        host: String,
        port: u16,
        dial: Option<IpAddr>,
    },
}

impl Target {
    pub fn label(&self) -> String {
        match self {
            Target::Udp(a) => format!("udp://{a}"),
            Target::Tcp(a) => format!("tcp://{a}"),
            Target::Doh { url, .. } => url.clone(),
        }
    }
}

fn split_host_port(s: &str, default_port: u16) -> Result<(String, u16), String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty address".into());
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("bad address {s}"))?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return Ok((host.to_string(), port));
    }
    let colons = s.matches(':').count();
    if colons == 1 {
        let (host, port) = s.rsplit_once(':').unwrap();
        if let Ok(p) = port.parse::<u16>() {
            return Ok((host.to_string(), p));
        }
    }
    Ok((s.to_string(), default_port))
}

pub fn parse_target(spec: &str) -> Result<Target, String> {
    let spec = spec.trim();
    if let Some(rest) = spec.strip_prefix("https://").or_else(|| spec.strip_prefix("http://")) {
        let scheme_https = spec.starts_with("https");
        let (url_part, dial) = match rest.rsplit_once('@') {
            Some((u, ip)) if !u.contains('/') => (
                u,
                Some(ip.parse::<IpAddr>().map_err(|_| format!("bad dial ip in {spec}"))?),
            ),
            Some((u, ip)) if ip.parse::<IpAddr>().is_ok() => (
                u,
                Some(ip.parse::<IpAddr>().map_err(|_| format!("bad dial ip in {spec}"))?),
            ),
            _ => (rest, None),
        };
        let (hostport, path) = match url_part.find('/') {
            Some(i) => (&url_part[..i], &url_part[i..]),
            None => (url_part, "/dns-query"),
        };
        let (host, port) = split_host_port(hostport, if scheme_https { 443 } else { 80 })?;
        // `split_host_port` strips the brackets off an IPv6 literal, but a URL
        // needs them back: without them the colons read as a port separator and
        // the request goes to a host called `2606`.
        let url_host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let url = format!(
            "{}://{}:{}{}",
            if scheme_https { "https" } else { "http" },
            url_host,
            port,
            path
        );
        return Ok(Target::Doh { url, host, port, dial });
    }
    if let Some(rest) = spec.strip_prefix("udp://") {
        let (h, p) = split_host_port(rest, 53)?;
        let ip: IpAddr = h.parse().map_err(|_| format!("bad ip in {spec}"))?;
        return Ok(Target::Udp(SocketAddr::new(ip, p)));
    }
    if let Some(rest) = spec.strip_prefix("tcp://") {
        let (h, p) = split_host_port(rest, 53)?;
        let ip: IpAddr = h.parse().map_err(|_| format!("bad ip in {spec}"))?;
        return Ok(Target::Tcp(SocketAddr::new(ip, p)));
    }
    let (h, p) = split_host_port(spec, 53)?;
    let ip: IpAddr = h.parse().map_err(|_| format!("bad ip in {spec}"))?;
    Ok(Target::Udp(SocketAddr::new(ip, p)))
}

pub struct Upstream {
    pub target: Target,
    pub socks5: Option<String>,
    pub ecs: Option<IpAddr>,
    timeout: Duration,
    client: ArcSwap<reqwest::Client>,
    /// Queries dispatched to this member (counted at dispatch, so it also
    /// covers the ones later aborted by a faster sibling).
    pub tries: AtomicU64,
    /// Queries that finished with a usable answer.
    pub ok: AtomicU64,
    /// Queries that failed (timeout / network / bad response).
    pub fail: AtomicU64,
    /// Unix seconds of the most recent failure; 0 = never failed.
    ///
    /// `fail` is a lifetime counter and never decays, so one bad night (a
    /// router reboot is the usual suspect) would leave the row looking broken
    /// forever. Storing *when* it last happened lets the panel say "14 次，最近
    /// 一次 9 小时前" instead of implying the member is down right now.
    pub last_fail: AtomicU64,
    /// Queries whose answer was actually returned to the client (race winner).
    pub adopted: AtomicU64,
    pub total_ms: AtomicU64,
    /// Last single-shot probe latency in microseconds. A member that always
    /// loses the race (`tries` climbs, `ok` stays 0, `total_ms` never moves)
    /// would otherwise show "—" in the panel even though it is reachable —
    /// the probe is the only number those rows can honestly show.
    pub probe_ms: AtomicU64,
    /// Unix seconds of the last probe; 0 = never probed.
    pub probe_at: AtomicU64,
    /// Whether that probe got a usable answer.
    pub probe_ok: std::sync::atomic::AtomicBool,
}

/// One member's answer, tagged with whether it is worth believing.
pub struct Reply {
    pub msg: Message,
    /// `false` when the peer answered with `SERVFAIL` / `REFUSED` / `FORMERR` /
    /// `NOTIMP`. Such a response must not win a race, must not be cached, and
    /// must not be turned into a learned `nov4` / `nov6` entry.
    pub usable: bool,
}

impl Upstream {
    fn new(
        target: Target,
        socks5: Option<String>,
        ecs: Option<IpAddr>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let client = build_client(&target, socks5.as_deref(), timeout)?;
        Ok(Self {
            target,
            socks5,
            ecs,
            timeout,
            client: ArcSwap::from_pointee(client),
            tries: Default::default(),
            ok: Default::default(),
            fail: Default::default(),
            last_fail: Default::default(),
            adopted: Default::default(),
            total_ms: Default::default(),
            probe_ms: Default::default(),
            probe_at: Default::default(),
            probe_ok: Default::default(),
        })
    }

    /// Drop all pooled connections (called after sleep / network change).
    ///
    /// On a rebuild failure the previous client is kept: it still carries the
    /// proxy and the pinned address, so it is strictly safer than a fresh
    /// unproxied one.
    pub fn reset(&self) {
        if matches!(self.target, Target::Doh { .. }) {
            match build_client(&self.target, self.socks5.as_deref(), self.timeout) {
                Ok(c) => self.client.store(Arc::new(c)),
                Err(e) => crate::log_warn!("{e}; keeping the previous client"),
            }
        }
    }

    /// Wire-level exchange: random id, optional ECS, send, parse, retry on
    /// truncation. Deliberately free of counters so `probe` can reuse it
    /// without polluting `tries` / `ok` / `total_ms`.
    async fn exchange(&self, req: &Message) -> Result<Message, String> {
        let mut m = req.clone();
        let id: u16 = rand::random();
        m.set_id(id);
        if let Some(ecs) = self.ecs {
            dnsmsg::add_ecs(&mut m, ecs);
        }
        let wire = dnsmsg::encode(&m)?;

        let raw = match &self.target {
            Target::Udp(addr) => udp_exchange(*addr, &wire, self.timeout).await?,
            Target::Tcp(addr) => tcp_exchange(*addr, &wire, self.timeout).await?,
            Target::Doh { url, .. } => self.doh_exchange(url, wire.clone()).await?,
        };

        let mut resp = dnsmsg::parse(&raw)?;
        if resp.id() != id {
            return Err("dns: response id mismatch".into());
        }
        // Truncated UDP answer -> retry over TCP when we know the address.
        if resp.truncated() && !matches!(self.target, Target::Tcp(_)) {
            if let Some(addr) = match &self.target {
                Target::Udp(a) => Some(*a),
                _ => None,
            } {
                if let Ok(v) = tcp_exchange(addr, &wire, self.timeout).await {
                    if let Ok(m2) = dnsmsg::parse(&v) {
                        if !m2.truncated() {
                            resp = m2;
                        }
                    }
                }
            }
        }
        resp.set_id(req.id());
        Ok(resp)
    }

    /// One failure: bump the lifetime counter and stamp the wall clock.
    ///
    /// Only the error path pays for the clock read, and that path has already
    /// waited a full timeout — a `clock_gettime` next to it is noise.
    fn note_fail(&self) {
        self.fail.fetch_add(1, Ordering::Relaxed);
        self.last_fail
            .store(crate::engine::now_secs(), Ordering::Relaxed);
    }

    pub async fn query(&self, req: &Message) -> Result<Reply, String> {
        self.tries.fetch_add(1, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let resp = match self.exchange(req).await {
            Ok(v) => v,
            Err(e) => {
                self.note_fail();
                return Err(e);
            }
        };
        let usable = dnsmsg::usable(&resp);
        // An error response counts as a failure for the stats too — it is not
        // "ok" just because the packet parsed.
        if usable {
            self.ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.note_fail();
        }
        self.total_ms.fetch_add(
            started.elapsed().as_micros() as u64,
            Ordering::Relaxed,
        );
        Ok(Reply { msg: resp, usable })
    }

    /// Single-shot latency probe, outside the race and outside the counters.
    ///
    /// Only the probe columns move; `tries`/`ok`/`total_ms` stay untouched so
    /// the race statistics keep meaning what they say.
    pub async fn probe(&self, qname: &str) -> Option<u32> {
        use hickory_proto::op::{MessageType, OpCode, Query};
        use hickory_proto::rr::{Name, RecordType};
        let name = Name::from_ascii(qname).ok()?;
        let mut m = Message::new();
        m.set_id(rand::random());
        m.set_message_type(MessageType::Query);
        m.set_op_code(OpCode::Query);
        m.set_recursion_desired(true);
        let mut q = Query::new();
        q.set_name(name);
        q.set_query_type(RecordType::A);
        m.add_query(q);

        let started = std::time::Instant::now();
        let ok = match self.exchange(&m).await {
            Ok(r) => dnsmsg::usable(&r),
            Err(_) => false,
        };
        let us = started.elapsed().as_micros() as u64;
        self.probe_ms.store(us, Ordering::Relaxed);
        self.probe_at.store(crate::engine::now_secs(), Ordering::Relaxed);
        self.probe_ok.store(ok, Ordering::Relaxed);
        Some(us as u32)
    }

    async fn doh_exchange(&self, url: &str, wire: Vec<u8>) -> Result<Vec<u8>, String> {
        let client = self.client.load_full();
        let resp = client
            .post(url)
            .header("content-type", "application/dns-message")
            .header("accept", "application/dns-message")
            .body(wire)
            .send()
            .await
            .map_err(|e| format!("doh send: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("doh status {status}"));
        }
        let body = resp.bytes().await.map_err(|e| format!("doh body: {e}"))?;
        Ok(body.to_vec())
    }
}

/// Build the HTTP client for a DoH member.
///
/// Returns `Err` rather than degrading. A DoH upstream with a broken `socks5`
/// value used to fall through to a plain client — no proxy, no pinned address —
/// which silently sends DNS queries straight out of the machine. That is a
/// fail-open path, and a resolver must fail closed: refusing to build the
/// member is visible in the log and in the upstream panel, whereas a quiet
/// direct connection is not.
fn build_client(
    target: &Target,
    socks5: Option<&str>,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .tcp_nodelay(true)
        .use_rustls_tls();
    if let Target::Doh { host, port, dial: Some(ip), .. } = target {
        b = b.resolve(host, SocketAddr::new(*ip, *port));
    }
    if let Some(s5) = socks5 {
        if !s5.is_empty() {
            // socks5h: let the proxy resolve, avoids a resolver loop on this host.
            let p = reqwest::Proxy::all(format!("socks5h://{s5}"))
                .map_err(|e| format!("bad socks5 {s5:?}: {e}"))?;
            b = b.proxy(p);
        }
    }
    b.build().map_err(|e| format!("build doh client: {e}"))
}

async fn udp_exchange(addr: SocketAddr, wire: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
    let bind: SocketAddr = if addr.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0u16; 8], 0))
    };
    let sock = UdpSocket::bind(bind).await.map_err(|e| format!("udp bind: {e}"))?;
    sock.connect(addr).await.map_err(|e| format!("udp connect: {e}"))?;
    sock.send(wire).await.map_err(|e| format!("udp send: {e}"))?;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(timeout, sock.recv(&mut buf))
        .await
        .map_err(|_| format!("udp timeout {addr}"))?
        .map_err(|e| format!("udp recv: {e}"))?;
    buf.truncate(n);
    Ok(buf)
}

async fn tcp_exchange(addr: SocketAddr, wire: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
    let fut = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| format!("tcp connect {addr}: {e}"))?;
        stream.set_nodelay(true).ok();
        let len = wire.len() as u16;
        let mut buf = Vec::with_capacity(wire.len() + 2);
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(wire);
        stream.write_all(&buf).await.map_err(|e| format!("tcp write: {e}"))?;
        let mut lenbuf = [0u8; 2];
        stream.read_exact(&mut lenbuf).await.map_err(|e| format!("tcp read len: {e}"))?;
        let n = u16::from_be_bytes(lenbuf) as usize;
        let mut out = vec![0u8; n];
        stream.read_exact(&mut out).await.map_err(|e| format!("tcp read body: {e}"))?;
        Ok::<Vec<u8>, String>(out)
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("tcp timeout {addr}"))?
}

/// Runtime overrides for the per-group member lists.
///
/// Kept in a separate JSON file so `config.toml` remains the documented,
/// human-edited baseline; deleting the file restores the baseline.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Overrides {
    /// group name -> address specs (`udp://`, `tcp://`, `https://` …)
    #[serde(default)]
    pub groups: std::collections::BTreeMap<String, Vec<String>>,
}

impl Overrides {
    pub fn load(path: &std::path::Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return Self::default(),
        };
        match serde_json::from_str::<Overrides>(&text) {
            Ok(mut o) => {
                o.groups.retain(|_, v| !v.is_empty());
                crate::log_info!(
                    "upstream overrides loaded from {} ({} groups)",
                    path.display(),
                    o.groups.len()
                );
                o
            }
            Err(e) => {
                crate::log_warn!("bad upstream overrides {}: {e}", path.display());
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if self.groups.is_empty() {
            if path.exists() {
                std::fs::remove_file(path)
                    .map_err(|e| format!("remove {}: {e}", path.display()))?;
            }
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
            }
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
        Ok(())
    }
}

/// A group of upstreams queried concurrently, first success wins.
pub struct Group {
    pub members: Vec<Arc<Upstream>>,
    concurrent: usize,
}

impl Group {
    /// Probe every member in parallel and wait for all of them.
    ///
    /// Called only from the panel's 「测试延迟」 button. A member that always
    /// loses the race never accumulates `total_ms`, so without this its row
    /// would show "—" forever. Deliberately **not** scheduled: each call costs
    /// one real query per member, and the 3 DoH members pay a TLS handshake.
    pub async fn probe_all(&self, qname: &'static str) -> usize {
        let mut set = JoinSet::new();
        for m in &self.members {
            let m = m.clone();
            set.spawn(async move { m.probe(qname).await });
        }
        let mut n = 0;
        while let Some(r) = set.join_next().await {
            if matches!(r, Ok(Some(_))) {
                n += 1;
            }
        }
        n
    }

    pub fn from_cfg(name: &str, cfg: &GroupCfg) -> Result<Self, String> {
        if cfg.addrs.is_empty() {
            return Err(format!("upstream group {name}: no addresses"));
        }
        let timeout = Duration::from_millis(cfg.timeout_ms.max(100));
        let ecs = if cfg.ecs.is_empty() {
            None
        } else {
            Some(cfg.ecs.parse::<IpAddr>().map_err(|_| format!("bad ecs in {name}"))?)
        };
        let socks5 = if cfg.socks5.is_empty() { None } else { Some(cfg.socks5.clone()) };
        let mut members = Vec::new();
        for a in &cfg.addrs {
            let target = parse_target(a)?;
            // Propagate, do not swallow: a member whose client cannot be built
            // must be reported, not silently replaced by a direct connection.
            let up = Upstream::new(target, socks5.clone(), ecs, timeout)
                .map_err(|e| format!("upstream group {name}: {e}"))?;
            members.push(Arc::new(up));
        }
        let concurrent = cfg.concurrent.max(1).min(members.len());
        Ok(Self { members, concurrent })
    }

    pub fn reset(&self) {
        for m in &self.members {
            m.reset();
        }
    }

    /// Current member labels, in the order they are raced.
    pub fn labels(&self) -> Vec<String> {
        self.members.iter().map(|m| m.target.label()).collect()
    }

    /// How many members are queried in parallel (`1` = strict failover).
    pub fn concurrent(&self) -> usize {
        self.concurrent
    }

    /// The ECS this group stamps on every query (`None` = no ECS option at all).
    /// All members of a group share one value, so the first one speaks for all.
    pub fn ecs(&self) -> Option<IpAddr> {
        self.members.first().and_then(|m| m.ecs)
    }

    /// The socks5 endpoint every member dials through (`None` = direct).
    pub fn socks5(&self) -> Option<&str> {
        self.members.first().and_then(|m| m.socks5.as_deref())
    }

    pub async fn query(&self, req: &Message) -> Result<(Message, String), String> {
        // A member that answered `SERVFAIL` is kept here so the caller still gets
        // *something* when nobody has a real answer, but it never ends the race
        // early: one 5 ms `SERVFAIL` must not cancel two healthy siblings.
        let mut fallback: Option<(Message, String)> = None;

        if self.concurrent <= 1 {
            let mut last = String::from("no upstream tried");
            for m in &self.members {
                match m.query(req).await {
                    Ok(r) if r.usable => {
                        m.adopted.fetch_add(1, Ordering::Relaxed);
                        return Ok((r.msg, m.target.label()));
                    }
                    Ok(r) => fallback = Some((r.msg, m.target.label())),
                    Err(e) => last = format!("{}: {e}", m.target.label()),
                }
            }
            return match fallback {
                Some((msg, label)) => Ok((msg, label)),
                None => Err(last),
            };
        }

        // Race the first `concurrent` members. The loser's task is aborted, so it
        // never reaches the `ok`/`fail` counters — `tries` is what tells the two
        // apart in the UI ("attempted but always beaten" vs "never used").
        let raced: Vec<Arc<Upstream>> = self.members.iter().take(self.concurrent).cloned().collect();
        let mut set: JoinSet<(Result<Reply, String>, Arc<Upstream>)> = JoinSet::new();
        for m in &raced {
            let m = m.clone();
            let req = req.clone();
            set.spawn(async move {
                let out = m.query(&req).await;
                (out, m)
            });
        }
        let mut last = String::from("no upstream tried");
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((Ok(r), u)) if r.usable => {
                    u.adopted.fetch_add(1, Ordering::Relaxed);
                    let label = u.target.label();
                    set.abort_all();
                    return Ok((r.msg, label));
                }
                Ok((Ok(r), u)) => fallback = Some((r.msg, u.target.label())),
                Ok((Err(e), u)) => last = format!("{}: {e}", u.target.label()),
                Err(e) => last = format!("join: {e}"),
            }
        }

        // Every racer failed or returned an error code: give the members that
        // were not raced a chance instead of reporting a failure while a usable
        // upstream sits idle (only reachable once a group has more members than
        // `concurrent`).
        for m in self.members.iter().skip(self.concurrent) {
            match m.query(req).await {
                Ok(r) if r.usable => {
                    m.adopted.fetch_add(1, Ordering::Relaxed);
                    return Ok((r.msg, m.target.label()));
                }
                Ok(r) => {
                    if fallback.is_none() {
                        fallback = Some((r.msg, m.target.label()));
                    }
                }
                Err(e) => last = format!("{}: {e}", m.target.label()),
            }
        }
        match fallback {
            Some((msg, label)) => Ok((msg, label)),
            None => Err(last),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fail` alone can never tell "down now" from "broke once last night",
    /// so every failure must also stamp a wall-clock second.
    #[test]
    fn note_fail_stamps_the_clock() {
        let u = Upstream::new(
            parse_target("udp://127.0.0.1:1").unwrap(),
            None,
            None,
            Duration::from_millis(10),
        )
        .expect("plain udp member");
        assert_eq!(u.last_fail.load(Ordering::Relaxed), 0, "starts at never");
        u.note_fail();
        let t = u.last_fail.load(Ordering::Relaxed);
        assert!(t > 1_700_000_000, "expected unix seconds, got {t}");
        assert_eq!(u.fail.load(Ordering::Relaxed), 1);
    }

    /// The WebUI stores the *normalised* label and later deletes by that exact
    /// string, so `parse_target(label).label()` must be a fixed point.
    #[test]
    fn label_is_idempotent() {
        for spec in [
            "udp://2400:3200::1",
            "udp://[2400:3200::1]:53",
            "udp://211.136.192.6",
            "tcp://8.8.8.8:53",
            "https://dns.google/dns-query",
            "https://1.1.1.1",
            "https://[2606:4700:4700::1111]/dns-query",
            "https://[2606:4700:4700::1111]:8443/dns-query@1.2.3.4",
            "http://127.0.0.1:8080/dns-query",
            "223.5.5.5",
        ] {
            let once = parse_target(spec).unwrap_or_else(|e| panic!("{spec}: {e}")).label();
            let twice = parse_target(&once).unwrap_or_else(|e| panic!("{once}: {e}")).label();
            assert_eq!(once, twice, "label not stable for {spec}");
        }
    }

    /// An IPv6 literal in a URL has to keep its brackets, otherwise the colons
    /// parse as a port separator and the request goes to a host called `2606`.
    #[test]
    fn ipv6_doh_url_keeps_its_brackets() {
        let t = parse_target("https://[2606:4700:4700::1111]/dns-query").unwrap();
        assert_eq!(t.label(), "https://[2606:4700:4700::1111]:443/dns-query");
        match t {
            Target::Doh { host, port, .. } => {
                assert_eq!(host, "2606:4700:4700::1111", "resolve() wants the bare host");
                assert_eq!(port, 443);
            }
            _ => panic!("not a DoH target"),
        }
    }

    /// `@dial_ip` must connect on the URL's own port, not a hardcoded 443.
    #[test]
    fn dial_ip_uses_the_configured_port() {
        match parse_target("http://dns.example:8080/dns-query@127.0.0.1").unwrap() {
            Target::Doh { port, dial, .. } => {
                assert_eq!(port, 8080);
                assert_eq!(dial, Some("127.0.0.1".parse().unwrap()));
            }
            _ => panic!("not a DoH target"),
        }
    }

    #[test]
    fn overrides_roundtrip_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("dnsdk-ov-{}", std::process::id()));
        let path = dir.join("upstreams.json");
        let mut o = Overrides::default();
        o.groups
            .insert("domestic".into(), vec!["udp://223.5.5.5:53".into()]);
        o.save(&path).expect("save");

        let back = Overrides::load(&path);
        assert_eq!(
            back.groups.get("domestic").map(|v| v.as_slice()),
            Some(&["udp://223.5.5.5:53".to_string()][..])
        );

        // An empty override set removes the file entirely (back to config.toml).
        Overrides::default().save(&path).expect("clear");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_addrs_is_rejected() {
        let cfg = GroupCfg {
            concurrent: 1,
            timeout_ms: 3000,
            socks5: String::new(),
            ecs: String::new(),
            addrs: vec![],
        };
        assert!(Group::from_cfg("domestic", &cfg).is_err());
    }

    /// The fail-closed guarantee: a proxy string that cannot be turned into a
    /// proxy must abort the build, not quietly produce a client that dials out
    /// directly. Before this, `if let Ok(p)` swallowed the error and the final
    /// `unwrap_or_else(|_| Client::new())` handed back an unproxied client.
    #[test]
    fn a_broken_socks5_fails_the_build_instead_of_going_direct() {
        let cfg = GroupCfg {
            concurrent: 1,
            timeout_ms: 1000,
            socks5: "127.0.0.1:notaport".into(),
            ecs: String::new(),
            addrs: vec!["https://8.8.8.8/dns-query".into()],
        };
        let err = match Group::from_cfg("foreign", &cfg) {
            Ok(_) => panic!("a broken socks5 must not build a group"),
            Err(e) => e,
        };
        assert!(err.contains("socks5"), "error should name the culprit: {err}");
    }

    /// The WebUI edits one ECS string per group; every member has to end up with
    /// it, otherwise `Group::ecs()` would report a value half the race ignores.
    #[test]
    fn ecs_applies_to_every_member_and_survives_a_rebuild() {
        let base = GroupCfg {
            concurrent: 2,
            timeout_ms: 3000,
            socks5: String::new(),
            ecs: String::new(),
            addrs: vec!["udp://223.5.5.5".into(), "https://8.8.8.8/dns-query".into()],
        };
        let plain = Group::from_cfg("foreign_ecs", &base).unwrap();
        assert_eq!(plain.ecs(), None);

        let mut with_ecs = base.clone();
        with_ecs.ecs = "240e:0:0:1::1".into();
        let g = Group::from_cfg("foreign_ecs", &with_ecs).unwrap();
        let want: IpAddr = "240e:0:0:1::1".parse().unwrap();
        assert_eq!(g.ecs(), Some(want));
        for m in &g.members {
            assert_eq!(m.ecs, Some(want));
        }

        // A rebuild driven by the live label list (what `Engine::set_ecs` does)
        // must keep both the addresses and the new ECS.
        let mut rebuilt = base.clone();
        rebuilt.addrs = g.labels();
        rebuilt.ecs = String::new();
        let g2 = Group::from_cfg("foreign_ecs", &rebuilt).unwrap();
        assert_eq!(g2.labels(), g.labels());
        assert_eq!(g2.ecs(), None);

        // A prefix-length suffix is not an address; `set_ecs` must reject it
        // before it ever reaches `from_cfg`.
        assert!("240e::/20".parse::<IpAddr>().is_err());
    }
}
