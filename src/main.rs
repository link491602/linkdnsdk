//! dnsdk — a small, typed replacement for the mosdns PH fork on macOS.

mod api;
mod cache;
mod config;
mod dnsmsg;
mod engine;
mod learn;
mod rules;
mod srs;
mod upstream;
mod watch;

use engine::{Engine, Entry};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

pub mod logging {
    use std::io::Write;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Mutex, OnceLock};

    static SINK: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
    /// Minimum level actually emitted; set from `[log] level` in the config.
    static MIN_LEVEL: AtomicU8 = AtomicU8::new(2);

    fn rank(level: &str) -> u8 {
        match level {
            "error" => 0,
            "warn" | "warning" => 1,
            "info" => 2,
            "debug" => 3,
            "trace" => 4,
            _ => 2,
        }
    }

    pub fn init(path: &str, level: &str) {
        MIN_LEVEL.store(rank(&level.trim().to_ascii_lowercase()), Ordering::Relaxed);
        let file = if path.is_empty() {
            None
        } else {
            if let Some(parent) = std::path::Path::new(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        };
        let _ = SINK.set(Mutex::new(file));
    }

    pub fn log(level: &str, args: std::fmt::Arguments<'_>) {
        if rank(&level.to_ascii_lowercase()) > MIN_LEVEL.load(Ordering::Relaxed) {
            return;
        }
        let line = format!("{} [{}] {}\n", stamp(), level, args);
        if let Some(sink) = SINK.get() {
            if let Ok(mut guard) = sink.lock() {
                if let Some(f) = guard.as_mut() {
                    let _ = f.write_all(line.as_bytes());
                    let _ = f.flush();
                }
            }
        }
        eprint!("{line}");
    }

    fn stamp() -> String {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let (y, mo, d, h, mi, s) = civil(secs + 8 * 3600);
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
    }

    /// Civil date from Unix days (Howard Hinnant's algorithm), +08:00 applied by caller.
    fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let y = if m <= 2 { y + 1 } else { y };
        (
            y,
            m,
            d,
            (rem / 3600) as u32,
            ((rem % 3600) / 60) as u32,
            (rem % 60) as u32,
        )
    }
}

#[macro_export]
macro_rules! log_info {
    ($($t:tt)*) => { $crate::logging::log("INFO", format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($t:tt)*) => { $crate::logging::log("WARN", format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($t:tt)*) => { $crate::logging::log("ERROR", format_args!($($t)*)) };
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "version" || a == "--version" || a == "-v") {
        println!(
            "dnsdk {VERSION} ({} {})",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        return;
    }

    let mut cfg_path = PathBuf::from("config/config.toml");
    let mut work_dir = PathBuf::from(".");
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "--config" => {
                if i + 1 < args.len() {
                    cfg_path = PathBuf::from(&args[i + 1]);
                    i += 1;
                }
            }
            "-d" | "--dir" => {
                if i + 1 < args.len() {
                    work_dir = PathBuf::from(&args[i + 1]);
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    if let Err(e) = std::env::set_current_dir(&work_dir) {
        eprintln!("cannot enter work dir {}: {e}", work_dir.display());
        std::process::exit(1);
    }
    if !cfg_path.is_absolute() {
        cfg_path = std::env::current_dir().unwrap_or_default().join(&cfg_path);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start runtime: {e}");
            std::process::exit(1);
        }
    };
    runtime.block_on(run(cfg_path));
}

async fn run(cfg_path: PathBuf) {
    let cfg = match config::load(&cfg_path) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    logging::init(&cfg.log.file, &cfg.log.level);
    log_info!(
        "dnsdk {VERSION} starting (config {})",
        cfg_path.display()
    );

    let cfg_load = cfg.clone();
    let loaded = tokio::task::spawn_blocking(move || rules::load_store(&cfg_load.rules)).await;
    let (store, report) = match loaded {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            log_error!("rule loading failed: {e}");
            std::process::exit(3);
        }
        Err(e) => {
            log_error!("rule loading panicked: {e}");
            std::process::exit(3);
        }
    };
    let parts: Vec<String> = report
        .entries
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    log_info!(
        "rules loaded in {}ms: {}",
        report.elapsed_ms,
        parts.join(" ")
    );

    let learned = Arc::new(rules::Learned::default());
    rules::set_learn_ttl_days(cfg.learn.ttl_days);
    let today = rules::now_day();
    // 1) 基线：出厂快照（data/gen-seed），只在数据目录初始化时由 init-data.sh 生成。
    //    这些条目多半是从 mosdns 继承来的旧判断，所以从今天起算 TTL，而不是永久信任。
    if !cfg.rules.seed_learn_dir.is_empty() {
        let seed = Path::new(&cfg.rules.seed_learn_dir);
        if seed.exists() {
            rules::seed_learned(&learned, seed, today);
            log_info!("seeded learned lists from {}", seed.display());
        }
    }
    // 2) 增量：本程序自己上次运行学到的结果。必须在 seed 之后加载，
    //    否则每次重启都会退回快照，运行期学到的东西全部丢失。
    //    条目自带 `#d=<day>`，读到的是真实的学习日期。
    let own = Path::new(&cfg.rules.learn_dir);
    if own.exists() {
        rules::seed_learned(&learned, own, today);
        log_info!("restored learned lists from {}", own.display());
    }
    let dropped = rules::prune_learned(&learned, today, cfg.learn.ttl_days.saturating_mul(4).max(30));
    if dropped > 0 {
        log_info!("pruned {dropped} learned entries older than {} days", cfg.learn.ttl_days.saturating_mul(4).max(30));
    }
    let learner = learn::Learner::new(
        PathBuf::from(&cfg.rules.learn_dir),
        learned.clone(),
        cfg.switches.route_learning,
    );
    let seeded: Vec<String> = learner
        .counts()
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    log_info!(
        "learned lists: {} (ttl {}d)",
        seeded.join(" "),
        rules::learn_ttl_days()
    );

    // WebUI 保存的 ECS 覆盖在 `Engine::new` 里加载：单独存 `state/ecs.txt`，
    // 因为 `install.sh` 每次都会用仓库里的 config.toml 覆盖 `$DST/config/`。
    let engine = Engine::new(cfg.clone(), store, learned, learner, cfg.switches.clone());

    match engine.cache.load(Path::new(&cfg.cache.dump_file)) {
        Ok(n) if n > 0 => log_info!("cache restored: {n} entries"),
        Ok(_) => {}
        Err(e) => log_warn!("cache restore failed: {e}"),
    }

    if cfg.switches.prefer_ipv4 || cfg.switches.prefer_ipv6 {
        log_warn!("prefer_ipv4 / prefer_ipv6 are not implemented in this build (ignored)");
    }

    // ---- listeners ----
    let mut handles = Vec::new();
    let inflight = cfg.server.max_inflight.max(1);
    let conns = cfg.server.max_conns.max(1);
    for spec in cfg.server.listen.iter() {
        for sa in expand_listen(spec) {
            spawn_udp(
                sa,
                engine.clone(),
                Entry::Main,
                cfg.server.udp_recv_buffer,
                inflight,
                &mut handles,
            );
            spawn_tcp(
                sa,
                engine.clone(),
                Entry::Main,
                cfg.server.tcp_idle_secs,
                conns,
                &mut handles,
            );
        }
    }
    for spec in cfg.server.node_listen.iter() {
        for sa in expand_listen(spec) {
            spawn_udp(
                sa,
                engine.clone(),
                Entry::Node,
                cfg.server.udp_recv_buffer,
                inflight,
                &mut handles,
            );
            spawn_tcp(
                sa,
                engine.clone(),
                Entry::Node,
                cfg.server.tcp_idle_secs,
                conns,
                &mut handles,
            );
        }
    }
    // Debug port: always the foreign group. Opt-in — an empty list opens nothing.
    for spec in cfg.server.foreign_listen.iter() {
        for sa in expand_listen(spec) {
            spawn_udp(
                sa,
                engine.clone(),
                Entry::Foreign,
                cfg.server.udp_recv_buffer,
                inflight,
                &mut handles,
            );
            spawn_tcp(
                sa,
                engine.clone(),
                Entry::Foreign,
                cfg.server.tcp_idle_secs,
                conns,
                &mut handles,
            );
        }
    }
    // Debug port #2: same as `foreign_listen`, but the `foreign_ecs` group
    // (8.8.8.8 + China ECS). Mirrors the original mosdns `:4444`.
    for spec in cfg.server.foreign_ecs_listen.iter() {
        for sa in expand_listen(spec) {
            spawn_udp(
                sa,
                engine.clone(),
                Entry::ForeignEcs,
                cfg.server.udp_recv_buffer,
                inflight,
                &mut handles,
            );
            spawn_tcp(
                sa,
                engine.clone(),
                Entry::ForeignEcs,
                cfg.server.tcp_idle_secs,
                conns,
                &mut handles,
            );
        }
    }
    if handles.is_empty() {
        log_error!("no listener could be bound, exiting");
        std::process::exit(4);
    }

    // ---- control api ----
    {
        let e = engine.clone();
        let addr = cfg.api.listen.clone();
        tokio::spawn(async move {
            if let Err(err) = api::serve(addr, e).await {
                log_error!("{err}");
            }
        });
    }

    // ---- self healing ----
    {
        let e = engine.clone();
        tokio::spawn(async move { watch::watch(e).await });
    }

    // ---- periodic persistence ----
    {
        let e = engine.clone();
        let dump_path = cfg.cache.dump_file.clone();
        let dump_every = cfg.cache.dump_interval_secs.max(60);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(dump_every)).await;
                let p = PathBuf::from(&dump_path);
                let e2 = e.clone();
                // Serialising a 100k-entry cache is tens of thousands of writes;
                // on a worker thread it would stall every query behind it.
                match tokio::task::spawn_blocking(move || e2.cache.dump(&p)).await {
                    Ok(Ok(n)) => log_info!("cache dumped: {n} entries"),
                    Ok(Err(err)) => log_warn!("cache dump failed: {err}"),
                    Err(err) => log_warn!("cache dump task failed: {err}"),
                }
            }
        });
    }
    {
        let e = engine.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                e.learner.flush_if_dirty();
            }
        });
    }

    let members = engine.domestic.load().members.len()
        + engine.foreign.load().members.len()
        + engine.fakeip.load().members.len()
        + engine
            .foreign_ecs
            .load()
            .as_ref()
            .map(|g| g.members.len())
            .unwrap_or(0);
    log_info!(
        "ready: {members} upstream members, cache size {}",
        engine.cache.len()
    );

    wait_for_shutdown().await;

    log_info!("shutting down: flushing state");
    engine.learner.flush_if_dirty();
    let _ = engine.learner.flush();
    if let Err(e) = engine.cache.dump(Path::new(&cfg.cache.dump_file)) {
        log_warn!("cache dump on exit failed: {e}");
    }
    let _ = engine.stats.cache_hit.load(Ordering::Relaxed);
    log_info!("bye");
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn expand_listen(spec: &str) -> Vec<SocketAddr> {
    if let Some(port) = spec.strip_prefix(':') {
        let mut out = Vec::new();
        if let Ok(p) = port.parse::<u16>() {
            out.push(SocketAddr::from(([0, 0, 0, 0], p)));
            out.push(SocketAddr::from(([0u16; 8], p)));
        }
        out
    } else {
        spec.parse::<SocketAddr>().ok().into_iter().collect()
    }
}

fn make_udp(sa: SocketAddr, rcvbuf: usize) -> Result<UdpSocket, String> {
    let domain = if sa.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("socket udp: {e}"))?;
    sock.set_reuse_address(true).ok();
    if sa.is_ipv6() {
        sock.set_only_v6(true).ok();
    }
    sock.set_recv_buffer_size(rcvbuf).ok();
    sock.bind(&sa.into())
        .map_err(|e| format!("bind udp {sa}: {e}"))?;
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock).map_err(|e| format!("udp from_std: {e}"))
}

fn make_tcp(sa: SocketAddr) -> Result<TcpListener, String> {
    let domain = if sa.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| format!("socket tcp: {e}"))?;
    sock.set_reuse_address(true).ok();
    if sa.is_ipv6() {
        sock.set_only_v6(true).ok();
    }
    sock.bind(&sa.into())
        .map_err(|e| format!("bind tcp {sa}: {e}"))?;
    sock.listen(1024).map_err(|e| e.to_string())?;
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    let std_listener: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_listener).map_err(|e| format!("tcp from_std: {e}"))
}

fn spawn_udp(
    sa: SocketAddr,
    engine: Arc<Engine>,
    entry: Entry,
    rcvbuf: usize,
    max_inflight: usize,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    match make_udp(sa, rcvbuf) {
        Ok(sock) => {
            log_info!("udp listening on {sa}");
            let sem = Arc::new(tokio::sync::Semaphore::new(max_inflight));
            handles.push(tokio::spawn(udp_loop(Arc::new(sock), engine, entry, sem)));
        }
        Err(e) => log_warn!("{e}"),
    }
}

fn spawn_tcp(
    sa: SocketAddr,
    engine: Arc<Engine>,
    entry: Entry,
    idle: u64,
    max_conns: usize,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    match make_tcp(sa) {
        Ok(listener) => {
            log_info!("tcp listening on {sa}");
            let sem = Arc::new(tokio::sync::Semaphore::new(max_conns));
            handles.push(tokio::spawn(tcp_loop(listener, engine, entry, idle, sem)));
        }
        Err(e) => log_warn!("{e}"),
    }
}

async fn udp_loop(
    sock: Arc<UdpSocket>,
    engine: Arc<Engine>,
    entry: Entry,
    sem: Arc<tokio::sync::Semaphore>,
) {
    // 8 KiB covers any realistic query (EDNS options included). A request that
    // fills the buffer would be a datagram we cannot parse anyway.
    let mut buf = vec![0u8; 8192];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, peer)) => {
                if n < 12 {
                    continue;
                }
                let data = buf[..n].to_vec();
                // Backpressure rather than one task per datagram: a browser
                // restoring 200 tabs, or a resolver retry storm, would otherwise
                // spawn hundreds of sockets at once and hit the fd limit.
                let permit = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return,
                };
                let e = engine.clone();
                let s = sock.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let req = match dnsmsg::parse(&data) {
                        Ok(r) => r,
                        Err(_) => return,
                    };
                    // The client's EDNS bufsize has to be read from the request;
                    // `handle` consumes it.
                    let limit = dnsmsg::udp_payload_limit(&req);
                    let resp = e.handle(req, entry).await;
                    let wire = dnsmsg::encode_truncated(resp, limit);
                    let _ = s.send_to(&wire, peer).await;
                });
            }
            Err(e) => {
                log_warn!("udp recv: {e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

async fn tcp_loop(
    listener: TcpListener,
    engine: Arc<Engine>,
    entry: Entry,
    idle_secs: u64,
    conns: Arc<tokio::sync::Semaphore>,
) {
    let idle = Duration::from_secs(idle_secs.max(5));
    loop {
        match listener.accept().await {
            Ok((mut sock, _peer)) => {
                let permit = match conns.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return,
                };
                let e = engine.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    loop {
                        let mut len = [0u8; 2];
                        match tokio::time::timeout(idle, sock.read_exact(&mut len)).await {
                            Ok(Ok(_)) => {}
                            _ => break,
                        }
                        let n = u16::from_be_bytes(len) as usize;
                        if n == 0 || n > 4096 {
                            break;
                        }
                        let mut body = vec![0u8; n];
                        if tokio::time::timeout(idle, sock.read_exact(&mut body))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let req = match dnsmsg::parse(&body) {
                            Ok(r) => r,
                            Err(_) => break,
                        };
                        let resp = e.handle(req, entry).await;
                        // TC=1 only means "retry over TCP" — a client that is
                        // already on TCP has nowhere left to go, so a truncated
                        // body would be a partial answer it can never complete.
                        let resp = if resp.truncated() {
                            dnsmsg::servfail(&resp)
                        } else {
                            resp
                        };
                        let wire = match dnsmsg::encode(&resp) {
                            Ok(w) => w,
                            Err(_) => break,
                        };
                        let l = (wire.len() as u16).to_be_bytes();
                        if sock.write_all(&l).await.is_err()
                            || sock.write_all(&wire).await.is_err()
                        {
                            break;
                        }
                    }
                });
            }
            Err(e) => {
                log_warn!("tcp accept: {e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}
