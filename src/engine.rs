//! The routing engine: a typed port of the active `sequence_6666` path.
//!
//! The legacy fork sets *multiple* `fast_mark`s per query and then walks the
//! sequence in a fixed order, so the decision is driven by the first matching
//! mark in that order — not by set priority. `route_v4` / `route_v6` reproduce
//! that order literally.

use crate::cache::{Cache, Key};
use crate::config::{Config, Switches};
use crate::dnsmsg;
use crate::learn::{Kind, Learner};
use crate::rules::{
    self, has, Learned, RuleStore, MARK_ADGUARD, MARK_BLOCKLIST, MARK_CUSCN, MARK_CUSNOCN,
    MARK_DDNS, MARK_GEOSITE_CN, MARK_GEOSITE_NOCN, MARK_GREY, MARK_LEARNED_FAKEIP,
    MARK_LEARNED_REALIP, MARK_NOV4, MARK_NOV6, MARK_REALIP, MARK_SV4, MARK_WHITE,
};
use crate::upstream::{Group, Overrides};
use arc_swap::{ArcSwap, ArcSwapOption};
use hickory_proto::op::Message;
use hickory_proto::rr::RecordType;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

tokio::task_local! {
    /// Marks the task as a background stale-refresh.
    ///
    /// A revalidation reuses the exact same lookup path as a client query, but
    /// it is not one: it must not move the dashboard counters, write an audit
    /// row, or touch the learned lists a second time. A task-local flag keeps
    /// that distinction without threading a `bool` through every function.
    static BG_REFRESH: ();
}

/// Are we inside a background refresh task?
fn is_bg() -> bool {
    BG_REFRESH.try_with(|_| ()).is_ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// `server.listen` — the real resolver, full routing.
    Main,
    /// `server.node_listen` — sing-box's `domain_resolver`, always domestic.
    Node,
    /// `server.foreign_listen` — debug port, always the `foreign` group.
    Foreign,
    /// `server.foreign_ecs_listen` — debug port, always `foreign_ecs`
    /// (8.8.8.8 with a China ECS prefix, the original `:4444`).
    ForeignEcs,
}

impl Entry {
    /// Cache namespace. Answers fetched through different entries must never
    /// mix (a FakeIP and a proxied real address for the same name are both
    /// valid but not interchangeable).
    fn ns(self) -> u8 {
        match self {
            Entry::Main => 0,
            Entry::Node => 1,
            Entry::Foreign => 2,
            Entry::ForeignEcs => 3,
        }
    }
}

/// Audit-log ring depth. `/api/logs` scans the whole ring, so this is also the
/// window that the log page can search.
pub const LOG_CAP: usize = 5000;
/// How many slow queries to keep, and the threshold that counts as slow.
pub const SLOW_CAP: usize = 200;
pub const SLOW_MS: u32 = 20;
/// Hot-domain table cap. A long-running instance sees an endless stream of
/// CDN subdomains; without a ceiling this map grows without bound and the
/// panel has to sort all of it on every refresh.
pub const TOP_CAP: usize = 20_000;
/// Wake and interface-change arrive a few seconds apart; one rebuild covers
/// both. Long enough to swallow the pair, short enough that a genuine second
/// network change (moving to another Wi-Fi) still gets its own reset.
const RESET_DEBOUNCE: Duration = Duration::from_secs(10);

/// Count one hit in the hot-domain table, keeping it bounded.
///
/// When the map is full every counter is halved and whatever is still at 1 is
/// dropped: the long tail (CDN subdomains seen once or twice) falls out, the
/// ranking of the domains that actually matter barely moves, and it costs one
/// O(n) pass instead of a full sort.
fn top_insert(m: &mut HashMap<String, u64>, name: &str) {
    if let Some(v) = m.get_mut(name) {
        *v += 1;
        return;
    }
    if m.len() >= TOP_CAP {
        for v in m.values_mut() {
            *v = (*v).div_ceil(2);
        }
        m.retain(|_, v| *v > 1);
        if m.len() >= TOP_CAP {
            return;
        }
    }
    m.insert(name.to_string(), 1);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Route {
    Foreign,
    Fakeip,
    LocalLearn,
    Local,
    LocalNov6,
    Empty,
    Classify,
}

fn route_v4(marks: u32) -> (Route, u8) {
    if has(marks, MARK_REALIP) {
        (Route::Foreign, MARK_REALIP)
    } else if has(marks, MARK_GREY) {
        (Route::Fakeip, MARK_GREY)
    } else if has(marks, MARK_WHITE) {
        (Route::LocalLearn, MARK_WHITE)
    } else if has(marks, MARK_SV4) {
        if has(marks, MARK_LEARNED_FAKEIP) {
            (Route::Fakeip, MARK_LEARNED_FAKEIP)
        } else if has(marks, MARK_LEARNED_REALIP) {
            (Route::LocalLearn, MARK_LEARNED_REALIP)
        } else {
            (Route::Empty, MARK_SV4)
        }
    } else if has(marks, MARK_CUSNOCN) {
        (Route::Fakeip, MARK_CUSNOCN)
    } else if has(marks, MARK_CUSCN) {
        (Route::LocalLearn, MARK_CUSCN)
    } else if has(marks, MARK_GEOSITE_NOCN) {
        (Route::Fakeip, MARK_GEOSITE_NOCN)
    } else if has(marks, MARK_GEOSITE_CN) {
        (Route::LocalLearn, MARK_GEOSITE_CN)
    } else if has(marks, MARK_LEARNED_FAKEIP) {
        (Route::Fakeip, MARK_LEARNED_FAKEIP)
    } else if has(marks, MARK_LEARNED_REALIP) {
        (Route::LocalLearn, MARK_LEARNED_REALIP)
    } else {
        (Route::Classify, rules::MARK_UNKNOWN)
    }
}

fn route_v6(marks: u32) -> (Route, u8) {
    if has(marks, MARK_REALIP) {
        (Route::Foreign, MARK_REALIP)
    } else if has(marks, MARK_GREY) {
        (Route::Fakeip, MARK_GREY)
    } else if has(marks, MARK_WHITE) {
        (Route::LocalNov6, MARK_WHITE)
    } else if has(marks, MARK_CUSNOCN) {
        (Route::Fakeip, MARK_CUSNOCN)
    } else if has(marks, MARK_CUSCN) {
        (Route::LocalNov6, MARK_CUSCN)
    } else if has(marks, MARK_GEOSITE_NOCN) {
        (Route::Fakeip, MARK_GEOSITE_NOCN)
    } else if has(marks, MARK_GEOSITE_CN) {
        (Route::LocalNov6, MARK_GEOSITE_CN)
    } else if has(marks, MARK_LEARNED_FAKEIP) {
        (Route::Fakeip, MARK_LEARNED_FAKEIP)
    } else if has(marks, MARK_LEARNED_REALIP) {
        (Route::Local, MARK_LEARNED_REALIP)
    } else {
        (Route::Classify, rules::MARK_UNKNOWN)
    }
}

/// The mark `route_v4` would actually pick for this mark set.
///
/// A name can match several sets at once (`灰名单|记忆代理|订阅代理`), and the log
/// shows all of them because that is what was matched. But only **one** of them
/// decided the answer, and it is the first hit in `route_v4`'s chain — not the
/// first one in the string, which is sorted by mark number. Exposed so the UI can
/// highlight the one that mattered instead of leaving the reader to guess.
/// Result of evaluating a name for the debug endpoint.
///
/// `gate` is the pre-route branch `handle()` would answer with, as
/// `(mark, label)`; `None` means the name really does follow `route`.
pub struct Inspect {
    pub marks: u32,
    pub tags: String,
    pub route: String,
    pub gate: Option<(u8, &'static str)>,
}

pub fn driving_mark(marks: u32) -> u8 {
    route_v4(marks).1
}

/// `true` when the name carries a route the operator wrote by hand.
///
/// Those outrank the learned "no IPv4 / no IPv6" memories: `push.apple.com`
/// sits in both `whitelist.txt` and `nov4rule.txt`, and the stale memory used
/// to win, so its A query returned NODATA forever and the whitelist line did
/// nothing. An explicit route always beats an automatic observation.
fn manual_route(marks: u32) -> bool {
    has(marks, MARK_WHITE) || has(marks, MARK_GREY) || has(marks, MARK_REALIP)
}

/// Whether the ad-block list should answer for this name.
///
/// A whitelist entry wins. The rule sets are third-party data that do block
/// legitimate hosts — `||mcdn.bilivideo.cn^` sits in the `httpdns` set, and
/// B站's player spends eight mirror lookups on NXDOMAIN before it falls back
/// to the normal CDN, which reads as a stuttering video. Adding the name to
/// `whitelist.txt` is the operator saying "this one must resolve".
fn adguard_blocks(marks: u32) -> bool {
    has(marks, MARK_ADGUARD) && !has(marks, MARK_WHITE)
}

/// Which side a non-`A`/`AAAA` query belongs to, and the mark to show for it.
///
/// There is no FakeIP for these types, so every mark that `route_v4` would have
/// sent to the FakeIP upstream collapses to the `foreign` group — FakeIP only
/// ever answered A/AAAA, and a `TXT` for a blocked-domain name still has to come
/// from somewhere real. The priority order is `route_v4`'s, so a name cannot be
/// "foreign" for `A` and "domestic" for `MX`.
fn other_side(marks: u32) -> (bool, u8) {
    if has(marks, MARK_REALIP) {
        (false, MARK_REALIP)
    } else if has(marks, MARK_GREY) {
        (false, MARK_GREY)
    } else if has(marks, MARK_WHITE) {
        (true, MARK_WHITE)
    } else if has(marks, MARK_CUSNOCN) {
        (false, MARK_CUSNOCN)
    } else if has(marks, MARK_CUSCN) {
        (true, MARK_CUSCN)
    } else if has(marks, MARK_GEOSITE_NOCN) {
        (false, MARK_GEOSITE_NOCN)
    } else if has(marks, MARK_GEOSITE_CN) {
        (true, MARK_GEOSITE_CN)
    } else if has(marks, MARK_LEARNED_FAKEIP) {
        (false, MARK_LEARNED_FAKEIP)
    } else if has(marks, MARK_LEARNED_REALIP) {
        (true, MARK_LEARNED_REALIP)
    } else {
        (false, 0)
    }
}

struct Outcome {
    msg: Message,
    action: &'static str,
    upstream: String,
    fakeip: bool,
    cacheable: bool,
}

impl Outcome {
    fn new(msg: Message, action: &'static str, upstream: impl Into<String>) -> Self {
        Self { msg, action, upstream: upstream.into(), fakeip: false, cacheable: true }
    }
    fn blocked(msg: Message, action: &'static str) -> Self {
        Self { msg, action, upstream: String::new(), fakeip: false, cacheable: false }
    }
    fn fakeip(msg: Message, upstream: impl Into<String>) -> Self {
        Self { msg, action: "代理", upstream: upstream.into(), fakeip: true, cacheable: true }
    }
    /// The upstream answered, but with an error code. Hand it back to the client
    /// as-is — it is a truthful "I could not resolve this" — while making sure
    /// nothing remembers it.
    fn bad_rcode(msg: Message, upstream: impl Into<String>) -> Self {
        Self {
            msg,
            action: "上游异常",
            upstream: upstream.into(),
            fakeip: false,
            cacheable: false,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub total: AtomicU64,
    pub cache_hit: AtomicU64,
    pub blocked: AtomicU64,
    pub fakeip: AtomicU64,
    pub realip: AtomicU64,
    /// Answers fetched as a *real* address through the socks5 foreign group
    /// (mark 9 / non-A·AAAA). Counted apart from `realip` so the 「直连」 card
    /// does not silently include proxied lookups.
    pub realip_proxy: AtomicU64,
    pub noanswer: AtomicU64,
    /// 本地「学到的没有这个类型的记录」而直接回 NODATA（动作 = 记忆无记录）。
    /// 它不拦截任何东西，混在 `blocked` 里会让「屏蔽」虚高一个数量级，
    /// 所以单列。计数成本与其它计数器相同：一次 relaxed fetch_add。
    pub local_empty: AtomicU64,
    pub errors: AtomicU64,
    pub latency_ms: AtomicU64,
    pub latency_n: AtomicU64,
    /// Answers per winning mark (index = mark number 0..=17). The dashboard's
    /// 「分流结果统计」 pie reads this; the tag string of a row is derived from
    /// the same number, so the two can never disagree.
    pub by_mark: [AtomicU64; 18],
}

#[derive(Clone)]
pub struct LogEntry {
    pub t: u64,
    pub name: String,
    pub qtype: &'static str,
    pub mark: u8,
    pub tags: String,
    pub action: &'static str,
    pub upstream: String,
    /// First few A/AAAA addresses of the answer, e.g. `250.0.27.21 (+2)`.
    /// Empty for blocks and for negative answers. FakeIP shows up here too —
    /// that is the whole point: it makes "what did the client actually get"
    /// visible without a packet capture.
    pub answers: String,
    pub ms: u32,
}

/// Flattened log row, in the order the API layer destructures it:
/// `(t, name, qtype, mark, tags, action, upstream, answers, ms)`.
pub type LogTuple = (u64, String, &'static str, u8, String, &'static str, String, String, u32);

/// Compact rendering of the answer section for the audit log.
///
/// Keeps at most three addresses (the first three are the ones a client is most
/// likely to try) and appends a `(+N)` tail so a large CDN answer does not blow
/// up the log row.
pub fn answers_text(msg: &Message) -> String {
    const MAX: usize = 3;
    let a = dnsmsg::a_records(msg);
    let aaaa = dnsmsg::aaaa_records(msg);
    let total = a.len() + aaaa.len();
    if total == 0 {
        return String::new();
    }
    let out: Vec<String> = a
        .iter()
        .map(|x| x.to_string())
        .chain(aaaa.iter().map(|x| x.to_string()))
        .take(MAX)
        .collect();
    let mut s = out.join(", ");
    if total > out.len() {
        s.push_str(&format!(" (+{})", total - out.len()));
    }
    s
}

pub struct LogRing {
    inner: Mutex<VecDeque<LogEntry>>,
    cap: usize,
}

impl LogRing {
    pub fn new(cap: usize) -> Self {
        Self { inner: Mutex::new(VecDeque::with_capacity(cap)), cap }
    }
    fn push(&self, e: LogEntry) {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() == self.cap {
            q.pop_front();
        }
        q.push_back(e);
    }
    pub fn len(&self) -> usize {
        self.inner.lock().map(|q| q.len()).unwrap_or(0)
    }
    /// Newest first, as owned rows so the caller can build JSON without holding
    /// the lock.
    pub fn rows(&self, limit: usize) -> Vec<LogEntry> {
        match self.inner.lock() {
            Ok(q) => q.iter().rev().take(limit).cloned().collect(),
            Err(_) => Vec::new(),
        }
    }
    pub fn snapshot(&self, limit: usize) -> Vec<LogTuple> {
        self.rows(limit)
            .into_iter()
            .map(|e| {
                (e.t, e.name, e.qtype, e.mark, e.tags, e.action, e.upstream, e.answers, e.ms)
            })
            .collect()
    }
}

/// Bounded list of the slowest queries seen since start.
///
/// Only entries at or above `min_ms` are kept, sorted descending by duration, so
/// the dashboard never has to sort and the list cannot grow without bound. A slow
/// query that is *faster* than everything already in a full list is dropped — the
/// module is meant to answer "what is chronically slow", not "what happened".
pub struct SlowLog {
    inner: Mutex<Vec<LogEntry>>,
    cap: usize,
    min_ms: u32,
}

impl SlowLog {
    pub fn new(cap: usize, min_ms: u32) -> Self {
        Self { inner: Mutex::new(Vec::with_capacity(cap)), cap, min_ms }
    }

    fn push(&self, e: &LogEntry) {
        if e.ms < self.min_ms {
            return;
        }
        let mut v = match self.inner.lock() {
            Ok(v) => v,
            Err(_) => return,
        };
        if v.len() >= self.cap && e.ms <= v[v.len() - 1].ms {
            return;
        }
        let pos = v.partition_point(|p| p.ms >= e.ms);
        v.insert(pos, e.clone());
        if v.len() > self.cap {
            v.truncate(self.cap);
        }
    }

    pub fn rows(&self, limit: usize) -> Vec<LogEntry> {
        match self.inner.lock() {
            Ok(v) => v.iter().take(limit).cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|v| v.len()).unwrap_or(0)
    }
}

/// `state/<name>.txt` next to the upstream override file. One line, no JSON:
/// these are values an operator may also fix by hand in a terminal.
fn settings_path(override_file: &str, name: &str) -> std::path::PathBuf {
    std::path::Path::new(override_file).with_file_name(format!("{name}.txt"))
}

/// `""` is legal (direct); otherwise it must be `host:port`.
fn validate_socks5(s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Ok(());
    }
    let bad = || format!("SOCKS5 要写成 host:port，例如 127.0.0.1:7887（收到 {s}）");
    // `socks5h://…` is added when dialling; a scheme here would produce
    // `socks5h://socks5://…` and every query would fail at runtime.
    if s.contains("://") {
        return Err(bad());
    }
    let (host, port) = s.rsplit_once(':').ok_or_else(bad)?;
    if host.trim().is_empty() {
        return Err(bad());
    }
    port.parse::<u16>().map_err(|_| bad())?;
    Ok(())
}

/// `""` is legal (no ECS option). A prefix length such as `240e::/20` is not —
/// the length is fixed at /24 (v4) / /56 (v6) by `dnsmsg::add_ecs`.
fn validate_ecs(s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Ok(());
    }
    s.parse::<std::net::IpAddr>().map(|_| ()).map_err(|_| {
        format!("ECS 要填纯地址，不要带 /64 或方括号（收到 {s}）")
    })
}

/// Build an upstream group, falling back to the `config.toml` baseline when the
/// saved override cannot be built.
///
/// `state/upstreams.json` is operator-editable, so it can hold a typo, a
/// half-written file, or a spec copied from another machine. Panicking on that
/// would be self-defeating: `panic = "abort"` under launchd is an unexplained
/// restart loop, and the WebUI that could fix the file lives behind this very
/// process. So: warn, retry the baseline, and only give up with a message.
fn build_group_or_baseline(name: &str, tuned: &crate::config::GroupCfg, base: &crate::config::GroupCfg) -> Group {
    match Group::from_cfg(name, tuned) {
        Ok(g) => g,
        Err(e) => {
            crate::log_warn!("{e}; ignoring the saved override for {name}");
            match Group::from_cfg(name, base) {
                Ok(g) => g,
                Err(e) => {
                    crate::log_error!("{e}");
                    std::process::exit(2);
                }
            }
        }
    }
}

pub struct Engine {
    pub cfg: Arc<Config>,
    pub rules: ArcSwap<RuleStore>,
    pub learned: Arc<Learned>,
    pub sw: ArcSwap<Switches>,
    pub cache: Cache,
    /// Groups are swappable so the WebUI can add/remove upstreams at runtime.
    pub domestic: ArcSwap<Group>,
    pub foreign: ArcSwap<Group>,
    pub foreign_ecs: ArcSwapOption<Group>,
    pub fakeip: ArcSwap<Group>,
    /// Persisted UI edits for the member lists above.
    pub up_overrides: Mutex<Overrides>,
    pub learner: Learner,
    pub logs: LogRing,
    /// Queries at or above `SLOW_MS`, sorted by duration, capped at `SLOW_CAP`.
    pub slow: SlowLog,
    pub stats: Stats,
    pub started: Instant,
    /// Wall-clock start time (unix seconds), shown next to uptime in the UI.
    pub started_wall: u64,
    pub top: Mutex<HashMap<String, u64>>,
    /// Keys with a stale-refresh already in flight. Without this, N concurrent
    /// queries for the same expired name spawn N refreshes at once.
    refreshing: Mutex<HashSet<Key>>,
    /// When the pools were last rebuilt. A wake is always followed by an
    /// interface-fingerprint change a few seconds later (the radio
    /// re-associates), and resetting on both events rebuilt every HTTP client
    /// twice — the second reset throwing away the TLS sessions the first one
    /// had just handshaked. Anything inside the debounce window is the same
    /// event.
    last_reset: Mutex<Option<Instant>>,
}

struct Ctx {
    name: String,
    qtype: RecordType,
    tags: String,
    t0: Instant,
}

/// Releases the single-flight slot for a key, however the refresh ends.
struct RefreshSlot {
    engine: Arc<Engine>,
    key: Key,
}

impl Drop for RefreshSlot {
    fn drop(&mut self) {
        let mut set = self.engine.refreshing.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.key);
    }
}

impl Engine {
    pub fn new(
        cfg: Arc<Config>,
        rules: RuleStore,
        learned: Arc<Learned>,
        learner: Learner,
        sw: Switches,
    ) -> Arc<Self> {
        let overrides = Overrides::load(std::path::Path::new(&cfg.upstream.override_file));
        let tuned = |name: &str, base: &crate::config::GroupCfg| -> crate::config::GroupCfg {
            let mut c = base.clone();
            if let Some(addrs) = overrides.groups.get(name) {
                c.addrs = addrs.clone();
            }
            c
        };
        // WebUI-saved SOCKS5 / ECS win over `config.toml`: `install.sh`
        // overwrites the config on every deploy, so these files are the durable
        // copy. `None` = never saved, keep the baseline.
        let saved = |name: &str| -> Option<String> {
            std::fs::read_to_string(settings_path(&cfg.upstream.override_file, name))
                .ok()
                .map(|s| s.trim().to_string())
        };
        let socks5_ov = saved("socks5").filter(|s| match validate_socks5(s) {
            Ok(()) => true,
            Err(e) => {
                // Same check the WebUI runs on save, applied on load. A
                // hand-edited `state/socks5.txt` used to reach the client
                // builder unchecked; with fail-closed clients that would now
                // take the foreign group down at startup instead of quietly
                // dialling direct. Warn and fall back to `config.toml`.
                crate::log_warn!("ignoring state/socks5.txt: {e}");
                false
            }
        });
        let ecs_ov = saved("ecs").filter(|s| match validate_ecs(s) {
            Ok(()) => true,
            Err(e) => {
                crate::log_warn!("ignoring state/ecs.txt: {e}");
                false
            }
        });
        if socks5_ov.is_some() || ecs_ov.is_some() {
            crate::log_info!(
                "group settings from state: socks5={:?} ecs={:?}",
                socks5_ov.as_deref().unwrap_or("(config.toml)"),
                ecs_ov.as_deref().unwrap_or("(config.toml)")
            );
        }
        // Only the two foreign groups dial through socks5; `domestic` / `fakeip`
        // must stay direct or every query would take the tunnel.
        let tune_socks5 = |c: &mut crate::config::GroupCfg| {
            if let Some(s) = &socks5_ov {
                c.socks5 = s.clone();
            }
        };

        // A bad address in `state/upstreams.json` must not brick the daemon —
        // see `build_group_or_baseline`.
        let domestic_cfg = tuned("domestic", &cfg.upstream.domestic);
        let domestic = build_group_or_baseline("domestic", &domestic_cfg, &cfg.upstream.domestic);
        let mut foreign_cfg = tuned("foreign", &cfg.upstream.foreign);
        tune_socks5(&mut foreign_cfg);
        // The fallback keeps the socks5 value and drops only the address / ECS
        // overrides that broke the build. It still fails if that socks5 cannot
        // build a client — which is the point: no silent direct fallback.
        let mut foreign_base = cfg.upstream.foreign.clone();
        tune_socks5(&mut foreign_base);
        let foreign = build_group_or_baseline("foreign", &foreign_cfg, &foreign_base);
        let foreign_ecs = cfg.upstream.foreign_ecs.as_ref().and_then(|base| {
            let mut c = tuned("foreign_ecs", base);
            if c.addrs.is_empty() {
                return None;
            }
            tune_socks5(&mut c);
            if let Some(e) = &ecs_ov {
                c.ecs = e.clone();
            }
            match Group::from_cfg("foreign_ecs", &c) {
                Ok(g) => Some(g),
                Err(e) => {
                    // Optional group: losing it costs the `:4444` debug port,
                    // not the resolver — but say so instead of vanishing.
                    crate::log_warn!("{e}; foreign_ecs disabled");
                    None
                }
            }
        });
        let fakeip_cfg = tuned("fakeip", &cfg.upstream.fakeip);
        let fakeip = build_group_or_baseline("fakeip", &fakeip_cfg, &cfg.upstream.fakeip);
        let cache = Cache::new(cfg.cache.size, cfg.cache.lazy_ttl_secs);
        Arc::new(Self {
            // 5000 rows ≈ 600 KB; the /logs page searches this whole buffer.
            logs: LogRing::new(LOG_CAP),
            slow: SlowLog::new(SLOW_CAP, SLOW_MS),
            stats: Stats::default(),
            top: Mutex::new(HashMap::new()),
            refreshing: Mutex::new(HashSet::new()),
            last_reset: Mutex::new(None),
            started: Instant::now(),
            started_wall: now_secs(),
            cfg,
            rules: ArcSwap::from_pointee(rules),
            learned,
            sw: ArcSwap::from_pointee(sw),
            cache,
            domestic: ArcSwap::from_pointee(domestic),
            foreign: ArcSwap::from_pointee(foreign),
            foreign_ecs: ArcSwapOption::from(foreign_ecs.map(Arc::new)),
            fakeip: ArcSwap::from_pointee(fakeip),
            up_overrides: Mutex::new(overrides),
            learner,
        })
    }

    /// Rebuild every member's connection pool, unless one already happened
    /// inside [`RESET_DEBOUNCE`]. Used by the self-healing watcher.
    pub fn reset_upstreams(&self) {
        self.reset_upstreams_within(RESET_DEBOUNCE);
    }

    /// Unconditional rebuild — the panel's 「重置」button means what it says.
    pub fn reset_upstreams_now(&self) {
        self.reset_upstreams_within(Duration::ZERO);
    }

    fn reset_upstreams_within(&self, window: Duration) {
        {
            let mut last = self.last_reset.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = *last {
                let since = t.elapsed();
                if since < window {
                    crate::log_info!(
                        "upstream reset skipped: pools were rebuilt {}s ago",
                        since.as_secs()
                    );
                    return;
                }
            }
            *last = Some(Instant::now());
        }
        for g in [
            self.domestic.load_full(),
            self.foreign.load_full(),
            self.fakeip.load_full(),
        ] {
            g.reset();
        }
        if let Some(g) = self.foreign_ecs.load_full() {
            g.reset();
        }
        crate::log_info!("upstream connection pools reset");
    }

    /// Snapshot of a group, `None` when the group is disabled or unknown.
    pub fn group(&self, name: &str) -> Option<Arc<Group>> {
        match name {
            "domestic" => Some(self.domestic.load_full()),
            "foreign" => Some(self.foreign.load_full()),
            "fakeip" => Some(self.fakeip.load_full()),
            "foreign_ecs" => self.foreign_ecs.load_full(),
            _ => None,
        }
    }

    /// The `config.toml` baseline for a group (timeout / socks5 / ecs / concurrent).
    fn base_group_cfg(&self, name: &str) -> Option<crate::config::GroupCfg> {
        match name {
            "domestic" => Some(self.cfg.upstream.domestic.clone()),
            "foreign" => Some(self.cfg.upstream.foreign.clone()),
            "fakeip" => Some(self.cfg.upstream.fakeip.clone()),
            "foreign_ecs" => self.cfg.upstream.foreign_ecs.clone(),
            _ => None,
        }
    }

    /// Build a group without publishing it, so a bad address list is rejected
    /// before anything is stored in memory or written to disk.
    fn build_group(&self, name: &str, addrs: &[String]) -> Result<Option<Arc<Group>>, String> {
        let mut c = self
            .base_group_cfg(name)
            .ok_or_else(|| format!("上游组 {name} 未在 config.toml 中定义"))?;
        if addrs.is_empty() {
            if name == "foreign_ecs" {
                return Ok(None);
            }
            return Err(format!("{name} 至少需要保留一个上游"));
        }
        c.addrs = addrs.to_vec();
        Ok(Some(Arc::new(Group::from_cfg(name, &c)?)))
    }

    fn publish_group(&self, name: &str, g: Option<Arc<Group>>) -> Result<(), String> {
        match (name, g) {
            ("domestic", Some(g)) => self.domestic.store(g),
            ("foreign", Some(g)) => self.foreign.store(g),
            ("fakeip", Some(g)) => self.fakeip.store(g),
            ("foreign_ecs", g) => self.foreign_ecs.store(g),
            _ => return Err(format!("未知上游组: {name}")),
        }
        Ok(())
    }

    /// Apply a new member list and persist it to the override file.
    ///
    /// Order matters: validate → persist → publish. Persisting first means a
    /// failed write leaves the running groups untouched, instead of a memory
    /// state that the next restart would silently revert.
    pub fn set_group_addrs(&self, name: &str, addrs: Vec<String>) -> Result<(), String> {
        let g = self.build_group(name, &addrs)?;
        {
            let mut ov = self
                .up_overrides
                .lock()
                .map_err(|_| "upstream override lock poisoned".to_string())?;
            let prev = if addrs.is_empty() {
                ov.groups.remove(name)
            } else {
                ov.groups.insert(name.to_string(), addrs.clone())
            };
            if let Err(e) = ov.save(std::path::Path::new(&self.cfg.upstream.override_file)) {
                // Keep memory and disk in step when the write fails.
                match prev {
                    Some(v) => {
                        ov.groups.insert(name.to_string(), v);
                    }
                    None => {
                        ov.groups.remove(name);
                    }
                }
                return Err(e);
            }
        }
        self.publish_group(name, g)?;
        crate::log_info!("upstream group {name} -> {addrs:?}");
        Ok(())
    }

    /// Where a WebUI-edited group setting lives (`state/socks5.txt`,
    /// `state/ecs.txt`). Deliberately *not* in `config.toml`: `install.sh` copies
    /// the repo's `config.toml` over `$DST/config/` on every deploy, so anything
    /// hand-edited there is gone after the next upgrade.
    pub fn settings_file(&self, name: &str) -> std::path::PathBuf {
        settings_path(&self.cfg.upstream.override_file, name)
    }

    /// Read a saved setting (`None` = never saved, fall back to `config.toml`).
    fn read_setting(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.settings_file(name))
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// Write a saved setting. `tmp` + `rename` so a crash mid-write cannot leave
    /// a truncated value that the next start would read as "no proxy".
    fn write_setting(&self, name: &str, value: &str) -> Result<(), String> {
        let path = self.settings_file(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension("txt.tmp");
        std::fs::write(&tmp, value).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(())
    }

    /// The ECS currently in effect (`""` = no ECS option is added).
    pub fn ecs(&self) -> String {
        if let Some(g) = self.foreign_ecs.load_full() {
            return g.ecs().map(|ip| ip.to_string()).unwrap_or_default();
        }
        // Group disabled in `config.toml`: the saved value still exists on disk
        // and will be applied the moment the group comes back, so show it
        // instead of an empty box that would look like "nothing is configured".
        self.read_setting("ecs").unwrap_or_default()
    }

    /// The socks5 endpoint the foreign groups dial through (`""` = direct).
    pub fn socks5(&self) -> String {
        if let Some(s) = self.foreign.load_full().socks5() {
            return s.to_string();
        }
        self.read_setting("socks5")
            .unwrap_or_else(|| self.cfg.upstream.foreign.socks5.clone())
    }

    /// Rebuild one group in place with a new socks5 / ECS, keeping the address
    /// list that is currently live (not the `config.toml` baseline, otherwise
    /// addresses added through the WebUI would silently disappear).
    ///
    /// Counters and connection pools are dropped with the old group — this runs
    /// when an operator types a value, not in any hot path.
    fn rebuild_with(&self, name: &str, socks5: &str, ecs: Option<&str>) -> Result<(), String> {
        let Some(mut c) = self.base_group_cfg(name) else {
            // `[upstream.foreign_ecs]` absent from config.toml: nothing to build,
            // the saved value still takes effect the moment the group exists.
            return Ok(());
        };
        if let Some(g) = self.group(name) {
            c.addrs = g.labels();
        }
        if c.addrs.is_empty() {
            return Ok(());
        }
        c.socks5 = socks5.to_string();
        if let Some(e) = ecs {
            c.ecs = e.to_string();
        }
        let g = Arc::new(Group::from_cfg(name, &c)?);
        self.publish_group(name, Some(g))?;
        crate::log_info!(
            "{name} rebuilt: socks5={:?} ecs={:?} ({} 个上游)",
            c.socks5,
            c.ecs,
            c.addrs.len()
        );
        Ok(())
    }

    /// Apply the SOCKS5 / ECS pair typed into the WebUI.
    ///
    /// Validated as a pair before anything is written or rebuilt, so a typo in
    /// one box cannot leave the other one half-applied. `socks5` goes to both
    /// foreign groups (`domestic` / `fakeip` must stay direct); `ecs` only to
    /// `foreign_ecs`, the group whose whole purpose is the Chinese prefix.
    pub fn set_group_settings(&self, socks5: &str, ecs: &str) -> Result<(), String> {
        let socks5 = socks5.trim();
        let ecs = ecs.trim();
        validate_socks5(socks5)?;
        validate_ecs(ecs)?;
        // Persist first: a failed write must not leave memory holding a value
        // that the next restart would silently drop.
        self.write_setting("socks5", socks5)?;
        self.write_setting("ecs", ecs)?;
        self.rebuild_with("foreign", socks5, None)?;
        self.rebuild_with("foreign_ecs", socks5, Some(ecs))?;
        crate::log_info!("group settings -> socks5={socks5:?} ecs={ecs:?}");
        Ok(())
    }

    /// Drop every override — address lists *and* the SOCKS5 / ECS pair — and
    /// rebuild the groups from `config.toml`.
    ///
    /// "Restore baseline" has to mean all of it: leaving the socks5 behind while
    /// the addresses snap back would produce a state that matches neither the
    /// file nor what the operator just clicked. The confirmation dialog spells
    /// out that the two boxes get cleared too.
    pub fn clear_overrides(&self) -> Result<(), String> {
        // Build everything from the baseline before touching either the file or
        // the live groups, so a broken baseline cannot leave a half-applied
        // state behind.
        let mut built: Vec<(&str, Option<Arc<Group>>)> = Vec::new();
        for name in ["domestic", "foreign", "fakeip"] {
            let addrs = self.base_group_cfg(name).map(|c| c.addrs).unwrap_or_default();
            built.push((name, self.build_group(name, &addrs)?));
        }
        if let Some(c) = self.base_group_cfg("foreign_ecs") {
            built.push(("foreign_ecs", self.build_group("foreign_ecs", &c.addrs)?));
        }
        {
            let mut ov = self
                .up_overrides
                .lock()
                .map_err(|_| "upstream override lock poisoned".to_string())?;
            ov.groups.clear();
            ov.save(std::path::Path::new(&self.cfg.upstream.override_file))?;
        }
        for (name, g) in built {
            self.publish_group(name, g)?;
        }
        for name in ["socks5", "ecs"] {
            match std::fs::remove_file(self.settings_file(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", self.settings_file(name).display())),
            }
        }
        crate::log_info!("upstream overrides cleared, config.toml baseline restored");
        Ok(())
    }

    fn bump_top(&self, name: &str) {
        let mut m = self.top.lock().unwrap_or_else(|e| e.into_inner());
        top_insert(&mut m, name);
    }

    /// Bump a dashboard counter — unless this task is a background revalidation.
    fn stat(&self, pick: fn(&Stats) -> &AtomicU64) {
        if !is_bg() {
            pick(&self.stats).fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Add to a learned list — unless this task is a background revalidation,
    /// which would only re-write what the foreground query already wrote.
    fn learn(&self, kind: Kind, name: &str) {
        if !is_bg() {
            self.learner.record(kind, name);
        }
    }

    pub fn top_domains(&self, limit: usize) -> Vec<(String, u64)> {
        let m = self.top.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<(String, u64)> = m.iter().map(|(k, v)| (k.clone(), *v)).collect();
        v.sort_unstable_by_key(|x| std::cmp::Reverse(x.1));
        v.truncate(limit);
        v
    }

    /// Debug helper used by `/api/match`.
    /// What the debug panel needs: the matched sets, the v4 route, and the
    /// pre-route branch that would answer first (empty when none applies).
    ///
    /// `handle()` short-circuits on the blacklist, `hosts` and the learned
    /// no-A/no-AAAA memories *before* it ever consults `route_v4`. Reporting
    /// only the route made the panel claim `ip.istatmenus.app → 灰名单/Fakeip`
    /// while the live path actually answered NODATA from `hosts`.
    pub fn inspect(&self, name: &str) -> Inspect {
        let name = dnsmsg::normalize_str(name);
        let rules = self.rules.load_full();
        let marks = rules.marks(&name, &self.learned);
        let tags = rules.tags(marks);
        let (route, mark) = route_v4(marks);
        let sw = self.sw.load_full();
        let manual = manual_route(marks);
        let gate = if sw.block_invalid && has(marks, MARK_BLOCKLIST) {
            Some((MARK_BLOCKLIST, "黑名单 · NXDOMAIN"))
        } else if sw.block_invalid && !manual && has(marks, MARK_NOV4) {
            Some((MARK_NOV4, "记忆无V4 · A 查询 NODATA"))
        } else if sw.block_invalid && !manual && has(marks, MARK_NOV6) {
            Some((MARK_NOV6, "记忆无V6 · AAAA 查询 NODATA"))
        } else if sw.adguard && adguard_blocks(marks) {
            Some((MARK_ADGUARD, "广告屏蔽 · NXDOMAIN"))
        } else if rules.hosts.contains_key(&name) {
            Some((0, "hosts 覆盖"))
        } else {
            None
        };
        Inspect {
            marks,
            tags,
            route: format!("{:?}/{}", route, mark),
            gate,
        }
    }

    pub async fn handle(self: &Arc<Self>, req: Message, entry: Entry) -> Message {
        let t0 = Instant::now();
        let (qname, qtype) = match dnsmsg::first_question(&req) {
            Some(v) => v,
            None => return dnsmsg::servfail(&req),
        };
        let name = dnsmsg::normalize(&qname);
        let sw = self.sw.load_full();
        self.stats.total.fetch_add(1, Ordering::Relaxed);
        self.bump_top(&name);

        let do_bit = req
            .extensions()
            .as_ref()
            .map(|e| e.dnssec_ok())
            .unwrap_or(false);
        // QCLASS belongs in the key: `example.com CH TXT` and `example.com IN
        // TXT` are different namespaces and must never share an answer. Costs
        // one `u16` in the hash, and IN (1) is what every real query uses.
        let qclass = req
            .queries()
            .first()
            .map(|q| u16::from(q.query_class()))
            .unwrap_or(1);
        let key = Key {
            ns: entry.ns(),
            name: name.clone().into_boxed_str(),
            qtype: u16::from(qtype),
            qclass,
            do_bit,
            leak: sw.leak_mode,
        };

        if entry == Entry::Node {
            let ctx = Ctx { name, qtype, tags: "节点解析".into(), t0 };
            if sw.cache {
                if let Some(hit) = self.cache.get(&key) {
                    // Node lookups are how sing-box resolves its own outbound
                    // servers. Their TTL is often 60 s (DDNS/CDN), so a stale hit
                    // with no refresh pins the node to a dead IP for the whole
                    // 3-day lazy window.
                    if hit.stale {
                        self.spawn_refresh(key.clone(), req.clone(), entry, 0, sw.clone());
                    }
                    return self.serve_hit(&req, hit, &ctx, 0);
                }
            }
            let out = self.local_lookup(&req, &ctx.name, qtype, false).await;
            let store_key = if sw.cache { Some(key) } else { None };
            return self.finish(&req, &ctx, out, store_key, 0);
        }

        // Debug port: no rules, no learning, no FakeIP — straight to `foreign`.
        // Useful for "what does 1.1.1.1 say about this name?" without having to
        // add it to realiplist first.
        if entry == Entry::Foreign {
            let ctx = Ctx { name, qtype, tags: "强制国外".into(), t0 };
            if sw.cache {
                if let Some(hit) = self.cache.get(&key) {
                    if hit.stale {
                        self.spawn_refresh(key.clone(), req.clone(), entry, 0, sw.clone());
                    }
                    return self.serve_hit(&req, hit, &ctx, 0);
                }
            }
            let out = self.foreign_lookup(&req, qtype).await;
            let store_key = if sw.cache { Some(key) } else { None };
            return self.finish(&req, &ctx, out, store_key, 0);
        }

        // Debug port #2: same idea, but through `foreign_ecs` — 8.8.8.8 with a
        // China ECS prefix, which is what the original mosdns `:4444` did.
        if entry == Entry::ForeignEcs {
            let ctx = Ctx { name, qtype, tags: "强制国外(ECS)".into(), t0 };
            if sw.cache {
                if let Some(hit) = self.cache.get(&key) {
                    if hit.stale {
                        self.spawn_refresh(key.clone(), req.clone(), entry, 0, sw.clone());
                    }
                    return self.serve_hit(&req, hit, &ctx, 0);
                }
            }
            let out = self.foreign_ecs_lookup(&req, qtype).await;
            let store_key = if sw.cache { Some(key) } else { None };
            return self.finish(&req, &ctx, out, store_key, 0);
        }

        if sw.block_soa_ptr_https
            && matches!(qtype, RecordType::SOA | RecordType::PTR | RecordType::HTTPS)
        {
            let ctx = Ctx { name, qtype, tags: "类型屏蔽".into(), t0 };
            return self.reject(&ctx, 0, "屏蔽类型", dnsmsg::nodata(&req));
        }
        if sw.block_aaaa && qtype == RecordType::AAAA {
            let ctx = Ctx { name, qtype, tags: "类型屏蔽".into(), t0 };
            return self.reject(&ctx, 0, "屏蔽AAAA", dnsmsg::nodata(&req));
        }

        // One `load_full` for marks, tags and hosts: a reload landing between
        // two loads would pair a mark set with the tag names of a different
        // generation, and the hosts lookup would read yet another one.
        let rules = self.rules.load_full();
        let marks = rules.marks(&name, &self.learned);
        let tags = rules.tags(marks);
        let ctx = Ctx { name, qtype, tags, t0 };

        if sw.block_invalid {
            // The blacklist is an explicit "never resolve this" instruction, so
            // it answers before any learned memory: a name that is both blocked
            // and remembered as having no A record used to come back NODATA for
            // A but NXDOMAIN for AAAA. One answer for every type is clearer.
            if has(marks, MARK_BLOCKLIST) {
                return self.reject(&ctx, MARK_BLOCKLIST, "黑名单", dnsmsg::nxdomain(&req));
            }
            // A learned "no IPv4 / no IPv6" memory must not override a route the
            // operator wrote by hand.
            if !manual_route(marks) {
                if has(marks, MARK_NOV4) && qtype == RecordType::A {
                    return self.reject_empty(&ctx, MARK_NOV4, "记忆无记录", dnsmsg::nodata(&req));
                }
                if has(marks, MARK_NOV6) && qtype == RecordType::AAAA {
                    return self.reject_empty(&ctx, MARK_NOV6, "记忆无记录", dnsmsg::nodata(&req));
                }
            }
        }
        if sw.adguard && adguard_blocks(marks) {
            return self.reject(&ctx, MARK_ADGUARD, "广告屏蔽", dnsmsg::nxdomain(&req));
        }
        if has(marks, MARK_DDNS) {
            let mut out = self.local_lookup(&req, &ctx.name, qtype, false).await;
            out.cacheable = false;
            return self.finish(&req, &ctx, out, None, MARK_DDNS);
        }

        // `hosts` is an explicit local override, so it must beat the cache.
        // It used to sit *after* this lookup, which meant a name that already
        // had an answer cached (a FakeIP one, typically) kept serving that
        // answer for up to the 3-day lazy window — adding a hosts line looked
        // like it did nothing. Empty by default: one `bool` check.
        if !rules.hosts.is_empty() {
            if let Some(ips) = rules.hosts.get(&ctx.name) {
                let msg = dnsmsg::response_for_hosts(&req, &qname, qtype, ips);
                return self.finish(&req, &ctx, Outcome::new(msg, "hosts", "-"), None, 0);
            }
        }

        if sw.cache {
            if let Some(hit) = self.cache.get(&key) {
                if hit.stale {
                    self.spawn_refresh(key.clone(), req.clone(), entry, marks, sw.clone());
                }
                let (_, driving) = match qtype {
                    RecordType::A => route_v4(marks),
                    RecordType::AAAA => route_v6(marks),
                    _ => (Route::Local, 0),
                };
                return self.serve_hit(&req, hit, &ctx, driving);
            }
        }

        let (out, driving) = self.dispatch(&req, &ctx.name, marks, &sw).await;
        // Only keep a slot for the answer when the cache is actually on —
        // otherwise `finish` would keep filling a cache nobody reads.
        let store_key = if sw.cache { Some(key) } else { None };
        self.finish(&req, &ctx, out, store_key, driving)
    }

    /// Revalidate an expired cache entry in the background.
    ///
    /// Single-flight: only one task per key is allowed in flight, so a burst of
    /// queries for the same expired name triggers one upstream lookup instead of
    /// one per query. The task runs under `BG_REFRESH`, so it does not move the
    /// dashboard counters, write an audit row, or re-learn the route.
    fn spawn_refresh(
        self: &Arc<Self>,
        key: Key,
        req: Message,
        entry: Entry,
        marks: u32,
        sw: Arc<Switches>,
    ) {
        {
            let mut set = self.refreshing.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(key.clone()) {
                return;
            }
        }
        let me = self.clone();
        tokio::spawn(async move {
            let slot = RefreshSlot { engine: me.clone(), key: key.clone() };
            BG_REFRESH
                .scope((), async {
                    let name = dnsmsg::first_question(&req)
                        .map(|(n, _)| dnsmsg::normalize(&n))
                        .unwrap_or_default();
                    let out = me.refresh_for(&req, entry, &name, marks, &sw).await;
                    // Same rule as `finish`: never cache an error response.
                    if out.cacheable && dnsmsg::usable(&out.msg) {
                        let ttl = dnsmsg::cache_ttl(&out.msg);
                        if let Ok(w) = dnsmsg::encode(&out.msg) {
                            me.cache.insert(key, w, ttl, out.fakeip, &out.upstream);
                        }
                    }
                })
                .await;
            drop(slot);
        });
    }

    /// The lookup a given listener would perform, reused by the refresher.
    async fn refresh_for(
        self: &Arc<Self>,
        req: &Message,
        entry: Entry,
        name: &str,
        marks: u32,
        sw: &Switches,
    ) -> Outcome {
        let qtype = match dnsmsg::first_question(req) {
            Some((_, t)) => t,
            None => return Outcome::blocked(dnsmsg::servfail(req), "错误"),
        };
        match entry {
            Entry::Node => self.local_lookup(req, name, qtype, false).await,
            Entry::Foreign => self.foreign_lookup(req, qtype).await,
            Entry::ForeignEcs => self.foreign_ecs_lookup(req, qtype).await,
            Entry::Main => self.dispatch(req, name, marks, sw).await.0,
        }
    }

    async fn dispatch(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        marks: u32,
        sw: &Switches,
    ) -> (Outcome, u8) {
        let qtype = match dnsmsg::first_question(req) {
            Some((_, t)) => t,
            None => return (Outcome::blocked(dnsmsg::servfail(req), "错误"), 0),
        };
        match qtype {
            RecordType::A => self.path_v4(req, name, marks, sw).await,
            RecordType::AAAA => self.path_v6(req, name, marks, sw).await,
            _ => self.path_other(req, name, marks).await,
        }
    }

    async fn path_v4(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        marks: u32,
        sw: &Switches,
    ) -> (Outcome, u8) {
        let qt = RecordType::A;
        let (route, mark) = route_v4(marks);
        let out = match route {
            Route::Foreign => self.foreign_lookup(req, qt).await,
            Route::Fakeip => self.fakeip_lookup(req, name, qt, true).await,
            Route::LocalLearn => self.local_lookup(req, name, qt, true).await,
            Route::Local => self.local_lookup(req, name, qt, false).await,
            Route::LocalNov6 => self.local_with_nov6(req, name, qt).await,
            Route::Empty => Outcome::blocked(dnsmsg::nodata(req), "特殊域名"),
            Route::Classify => self.classify_unknown_v4(req, name, qt, sw).await,
        };
        (out, mark)
    }

    async fn classify_unknown_v4(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        qt: RecordType,
        sw: &Switches,
    ) -> Outcome {
        let (first, first_label) = if sw.leak_mode {
            let g = self.domestic.load_full();
            match g.query(req).await {
                Ok(v) => v,
                Err(e) => return self.upstream_fail(req, e),
            }
        } else {
            match self.foreign_ecs.load_full() {
                Some(g) => match g.query(req).await {
                    Ok(v) => v,
                    Err(e) => return self.upstream_fail(req, e),
                },
                None => {
                    let g = self.domestic.load_full();
                    match g.query(req).await {
                        Ok(v) => v,
                        Err(e) => return self.upstream_fail(req, e),
                    }
                }
            }
        };

        let mut resp = first;
        dnsmsg::strip_cname(&mut resp, qt);
        let mut label = first_label;

        if dnsmsg::a_records(&resp).is_empty() && !sw.leak_mode {
            let g = self.domestic.load_full();
            if let Ok((second, l2)) = g.query(req).await {
                let mut s = second;
                dnsmsg::strip_cname(&mut s, qt);
                if !dnsmsg::a_records(&s).is_empty() {
                    resp = s;
                    label = l2;
                }
            }
        }

        // A `SERVFAIL`/`REFUSED` carries no address either, but it means "ask
        // again later", not "this name has no IPv4". Learning it would make
        // `block_invalid` answer `A` locally for the next 7 days.
        if !dnsmsg::usable(&resp) {
            self.stat(|s| &s.errors);
            return Outcome::bad_rcode(resp, label);
        }

        let addrs = dnsmsg::a_records(&resp);
        if addrs.is_empty() {
            // Legacy `forward_1.yaml` writes the name into `nov4rule.txt` whenever an
            // A response carries no IPv4 address (`!resp_ip 0.0.0.0/0`), so that the
            // next query can be answered locally with an empty NOERROR. Note this is
            // only reached on a *usable* upstream answer — a timeout returns through
            // `upstream_fail` above and is never learned.
            self.learn(Kind::Nov4, name);
            self.stat(|s| &s.noanswer);
            return Outcome::new(resp, "无应答", label);
        }

        let (direct, cn, geoip_broken) = {
            let rules = self.rules.load_full();
            (
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V4(*ip), &rules.direct_ip)),
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V4(*ip), &rules.geoip_cn)),
                rules.geoip_cn_broken,
            )
        };

        if direct || cn {
            self.learn(Kind::Realip, name);
            self.stat(|s| &s.realip);
            return Outcome::new(resp, "直连", label);
        }

        // 降级：`geoip_cn` 为空时 `cn` 恒为 false，这里判"境外"是没有依据的。
        // 仍然给 FakeIP（否则未知域名会退回真实 IP，境外站点可能直接连不上），
        // 但不学习——避免把"代理"这个错误结论固化 7 天。
        self.fakeip_lookup(req, name, qt, !geoip_broken).await
    }

    async fn path_v6(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        marks: u32,
        sw: &Switches,
    ) -> (Outcome, u8) {
        let qt = RecordType::AAAA;
        let (route, mark) = route_v6(marks);
        let out = match route {
            Route::Foreign => self.foreign_lookup(req, qt).await,
            Route::Fakeip => self.fakeip_lookup(req, name, qt, true).await,
            Route::LocalLearn => self.local_lookup(req, name, qt, true).await,
            Route::Local => self.local_lookup(req, name, qt, false).await,
            Route::LocalNov6 => self.local_with_nov6(req, name, qt).await,
            Route::Empty => Outcome::blocked(dnsmsg::nodata(req), "特殊域名"),
            Route::Classify => self.classify_unknown_v6(req, name, qt, sw).await,
        };
        (out, mark)
    }

    async fn classify_unknown_v6(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        qt: RecordType,
        sw: &Switches,
    ) -> Outcome {
        // Same rule as the v4 path: in safe mode the name is handed to the
        // ECS-carrying foreign resolver first. macOS asks A and AAAA in
        // parallel for every name, so a v6 path that always went straight to
        // the ISP resolver leaked the whole browsing history on `AAAA` alone.
        let (mut resp, label) = if sw.leak_mode {
            match self.domestic.load_full().query(req).await {
                Ok(v) => v,
                Err(e) => return self.upstream_fail(req, e),
            }
        } else {
            match self.foreign_ecs.load_full() {
                Some(g) => match g.query(req).await {
                    Ok(v) => v,
                    Err(e) => return self.upstream_fail(req, e),
                },
                None => match self.domestic.load_full().query(req).await {
                    Ok(v) => v,
                    Err(e) => return self.upstream_fail(req, e),
                },
            }
        };
        let mut label = label;
        dnsmsg::strip_cname(&mut resp, qt);

        if dnsmsg::aaaa_records(&resp).is_empty() && !sw.leak_mode {
            let g = self.domestic.load_full();
            if let Ok((second, l2)) = g.query(req).await {
                let mut s = second;
                dnsmsg::strip_cname(&mut s, qt);
                if !dnsmsg::aaaa_records(&s).is_empty() {
                    resp = s;
                    label = l2;
                }
            }
        }

        if !dnsmsg::usable(&resp) {
            self.stat(|s| &s.errors);
            return Outcome::bad_rcode(resp, label);
        }

        let addrs = dnsmsg::aaaa_records(&resp);
        if addrs.is_empty() {
            self.learn(Kind::Nov6, name);
            self.stat(|s| &s.noanswer);
            // `process_v6.yaml` ends the out-of-list path with `reject 0`, i.e. the
            // upstream rcode is overwritten with NOERROR even when the authority
            // answered NXDOMAIN. So AAAA for a v4-only name is "empty", not "not found".
            return Outcome::new(dnsmsg::nodata(req), "无应答", label);
        }

        let (direct, cn, geoip_broken) = {
            let rules = self.rules.load_full();
            (
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V6(*ip), &rules.direct_ip)),
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V6(*ip), &rules.geoip_cn)),
                rules.geoip_cn_broken,
            )
        };

        if direct || cn {
            self.learn(Kind::Realip, name);
            self.stat(|s| &s.realip);
            return Outcome::new(resp, "直连", label);
        }
        // 同 v4：降级时不学习，理由见 `fakeip_lookup`。
        self.fakeip_lookup(req, name, qt, !geoip_broken).await
    }

    async fn path_other(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        marks: u32,
    ) -> (Outcome, u8) {
        let qt = match dnsmsg::first_question(req) {
            Some((_, t)) => t,
            None => return (Outcome::blocked(dnsmsg::servfail(req), "错误"), 0),
        };
        // Non-`A`/`AAAA` queries used to look at `geosite_cn` alone, so a
        // whitelisted or `cuscn` domain still had its MX/TXT/SRV sent to
        // 1.1.1.1, and a `greylist` domain in `geosite_cn` still went to the ISP.
        let (domestic, mark) = other_side(marks);
        if domestic {
            (self.local_lookup(req, name, qt, false).await, mark)
        } else {
            (self.foreign_lookup(req, qt).await, mark)
        }
    }

    async fn local_lookup(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        qt: RecordType,
        learn: bool,
    ) -> Outcome {
        match self.domestic.load_full().query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::strip_cname(&mut resp, qt);
                if !dnsmsg::usable(&resp) {
                    self.stat(|s| &s.errors);
                    return Outcome::bad_rcode(resp, label);
                }
                if learn {
                    self.learn(Kind::Realip, name);
                }
                self.stat(|s| &s.realip);
                Outcome::new(resp, "直连", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    async fn local_with_nov6(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        qt: RecordType,
    ) -> Outcome {
        match self.domestic.load_full().query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::strip_cname(&mut resp, qt);
                if !dnsmsg::usable(&resp) {
                    self.stat(|s| &s.errors);
                    return Outcome::bad_rcode(resp, label);
                }
                self.learn(Kind::Realip, name);
                if dnsmsg::aaaa_records(&resp).is_empty() {
                    self.learn(Kind::Nov6, name);
                    self.stat(|s| &s.noanswer);
                    // 动作必须跟着计数器走。这里以前一律写「直连」，导致
                    // `noanswer` 涨了而日志里找不到一条 action == 无应答：
                    // 面板上「无应答」卡片有数字、点进去却是空的，
                    // 同时「直连」明细的扫描数比计数器多出同样多的行。
                    return Outcome::new(resp, "无应答", label);
                }
                self.stat(|s| &s.realip);
                Outcome::new(resp, "直连", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    async fn foreign_lookup(self: &Arc<Self>, req: &Message, qt: RecordType) -> Outcome {
        match self.foreign.load_full().query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::strip_cname(&mut resp, qt);
                if !dnsmsg::usable(&resp) {
                    self.stat(|s| &s.errors);
                    return Outcome::bad_rcode(resp, label);
                }
                self.stat(|s| &s.realip_proxy);
                // This path goes through the socks5 upstream, so the answer is a
                // real address fetched *via the proxy* — not a FakeIP, and not a
                // direct connection. Labelling it plain "直连" was misleading.
                Outcome::new(resp, "代理(真实IP)", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    /// Debug path for the `:4444` listener: ask `foreign_ecs`, which is the
    /// same DoH endpoint as `foreign` but carries a China ECS prefix so the
    /// CDN answers for a Chinese client instead of for Google's own egress.
    async fn foreign_ecs_lookup(self: &Arc<Self>, req: &Message, qt: RecordType) -> Outcome {
        let Some(g) = self.foreign_ecs.load_full() else {
            // Group disabled or deleted from the WebUI — keep the debug port
            // useful by falling back to the plain foreign group.
            return self.foreign_lookup(req, qt).await;
        };
        match g.query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::strip_cname(&mut resp, qt);
                if !dnsmsg::usable(&resp) {
                    self.stat(|s| &s.errors);
                    return Outcome::bad_rcode(resp, label);
                }
                self.stat(|s| &s.realip_proxy);
                Outcome::new(resp, "代理(真实IP·ECS)", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    /// `learn` 为 `false` 时只取 FakeIP、不写学习列表。
    ///
    /// 唯一的用途是 `geoip_cn` 为空（降级）时的 `classify_unknown_*`：这时无法按
    /// IP 判断归属，照常学习会把这个错误结论写进 7 天有效的持久列表，等 `geoip_cn`
    /// 修好之后还要继续错一周。
    async fn fakeip_lookup(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        _qt: RecordType,
        learn: bool,
    ) -> Outcome {
        match self.fakeip.load_full().query(req).await {
            Ok((mut resp, label)) => {
                if !dnsmsg::usable(&resp) {
                    self.stat(|s| &s.errors);
                    return Outcome::bad_rcode(resp, label);
                }
                dnsmsg::set_ttl_all(&mut resp, 5);
                if learn {
                    self.learn(Kind::Fakeip, name);
                }
                self.stat(|s| &s.fakeip);
                Outcome::fakeip(resp, label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    fn upstream_fail(&self, req: &Message, err: String) -> Outcome {
        self.stat(|s| &s.errors);
        // A refresh that fails is routine (the network came back before the
        // record did); logging it would turn one dead upstream into a flood.
        if !is_bg() {
            crate::log_warn!("upstream failed: {err}");
        }
        Outcome::blocked(dnsmsg::servfail(req), "上游失败")
    }

    /// Single write path for the audit log: every entry also gets a chance to
    /// land in the slow list, so the two views can never disagree.
    fn record(&self, e: LogEntry) {
        // A background revalidation is not a client query; giving it a row would
        // double-count every stale hit in the log and in the slow list.
        if is_bg() {
            return;
        }
        self.slow.push(&e);
        self.logs.push(e);
    }

    fn serve_hit(&self, req: &Message, hit: crate::cache::Hit, ctx: &Ctx, mark: u8) -> Message {
        let mut msg = match dnsmsg::parse(&hit.wire) {
            Ok(m) => m,
            Err(_) => return dnsmsg::servfail(req),
        };
        msg.set_id(req.id());
        // Replay the caller's own question section. The cached wire carries the
        // spelling used by whichever query populated it — the key is
        // lower-cased — so a client that randomises case (0x20 encoding) would
        // otherwise see a qname that does not match what it sent and drop the
        // answer as spoofed.
        if !req.queries().is_empty() {
            let qs = req.queries().to_vec();
            *msg.queries_mut() = qs;
        }
        if hit.stale {
            dnsmsg::set_ttl_all(&mut msg, 5);
        } else {
            // Count down from what is actually left. The client caches whatever
            // TTL it is handed, so replaying the original one on every hit
            // silently doubles the effective lifetime of every record.
            dnsmsg::set_ttl_all(&mut msg, hit.ttl_left.max(1));
        }
        self.stats.cache_hit.fetch_add(1, Ordering::Relaxed);
        let ms = ctx.t0.elapsed().as_millis() as u64;
        self.stats.latency_ms.fetch_add(ms, Ordering::Relaxed);
        self.stats.latency_n.fetch_add(1, Ordering::Relaxed);
        self.record(LogEntry {
            t: now_secs(),
            name: ctx.name.clone(),
            qtype: dnsmsg::qtype_name(ctx.qtype),
            mark,
            tags: ctx.tags.clone(),
            action: if hit.stale { "缓存(过期)" } else { "缓存" },
            upstream: hit.label,
            answers: answers_text(&msg),
            ms: ms as u32,
        });
        msg
    }

    fn reject(&self, ctx: &Ctx, mark: u8, action: &'static str, msg: Message) -> Message {
        // 走 `stat` 而不是直接 `fetch_add`：后台 stale 刷新会重新走一遍流水线，
        // 直接加会让计数器凭空翻倍（`record` 已经挡住了日志，计数器却没挡）。
        self.stat(|s| &s.blocked);
        self.reject_record(ctx, mark, action, msg)
    }

    /// 本地空应答：学到了「这个域名没有这个类型的记录」，直接回 NODATA。
    /// 客户端拿到的是空答案，不是被拦，所以计到 `local_empty` 而不是 `blocked`。
    fn reject_empty(&self, ctx: &Ctx, mark: u8, action: &'static str, msg: Message) -> Message {
        self.stat(|s| &s.local_empty);
        self.reject_record(ctx, mark, action, msg)
    }

    fn reject_record(&self, ctx: &Ctx, mark: u8, action: &'static str, msg: Message) -> Message {
        self.record(LogEntry {
            t: now_secs(),
            name: ctx.name.clone(),
            qtype: dnsmsg::qtype_name(ctx.qtype),
            mark,
            tags: ctx.tags.clone(),
            action,
            upstream: String::new(),
            answers: String::new(),
            ms: ctx.t0.elapsed().as_millis() as u32,
        });
        msg
    }

    fn finish(
        &self,
        req: &Message,
        ctx: &Ctx,
        out: Outcome,
        cache_key: Option<Key>,
        mark: u8,
    ) -> Message {
        let mut msg = out.msg;
        msg.set_id(req.id());
        if let Some(key) = cache_key {
            // Never store an error response: one 5 ms `SERVFAIL` would otherwise
            // sit in the cache for the whole lazy window and keep being served.
            if out.cacheable && dnsmsg::usable(&msg) {
                let ttl = dnsmsg::cache_ttl(&msg);
                if let Ok(wire) = dnsmsg::encode(&msg) {
                    self.cache.insert(key, wire, ttl, out.fakeip, &out.upstream);
                }
            }
        }
        let ms = ctx.t0.elapsed().as_millis() as u32;
        self.stats.latency_ms.fetch_add(ms as u64, Ordering::Relaxed);
        self.stats.latency_n.fetch_add(1, Ordering::Relaxed);
        // Per-mark tally for the routing pie. `mark` is the same number that
        // `route_v4`/`route_v6` picked, so the pie and the log rows agree.
        if (mark as usize) < self.stats.by_mark.len() {
            self.stats.by_mark[mark as usize].fetch_add(1, Ordering::Relaxed);
        }
        self.record(LogEntry {
            t: now_secs(),
            name: ctx.name.clone(),
            qtype: dnsmsg::qtype_name(ctx.qtype),
            mark,
            tags: ctx.tags.clone(),
            action: out.action,
            upstream: out.upstream,
            answers: answers_text(&msg),
            ms,
        });
        msg
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Probe every upstream once, for the latency column.
    ///
    /// A member that always loses the race never accumulates `total_ms`, so the
    /// panel would show "—" for a perfectly healthy resolver. This runs a
    /// single real query per member on demand (the panel's 「测试延迟」 button)
    /// and leaves the race counters untouched. It is **not** scheduled: each
    /// call costs real queries, three of them a cross-border TLS handshake.
    pub async fn probe_all_upstreams(&self) -> usize {
        let mut set = tokio::task::JoinSet::new();
        for name in ["domestic", "foreign", "foreign_ecs", "fakeip"] {
            if let Some(g) = self.group(name) {
                set.spawn(async move { g.probe_all("www.qq.com").await });
            }
        }
        let mut n = 0;
        while let Some(r) = set.join_next().await {
            n += r.unwrap_or(0);
        }
        n
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The log lists every set a name matched, ordered by mark number. The
    /// highlight must follow `route_v4`'s chain instead — otherwise a name that
    /// is in both 灰名单 and 订阅代理 would highlight the wrong pill.
    #[test]
    fn driving_mark_is_route_v4_order_not_mark_number() {
        let grey_and_geosite =
            rules::bit(rules::MARK_GREY) | rules::bit(rules::MARK_GEOSITE_NOCN);
        assert_eq!(driving_mark(grey_and_geosite), rules::MARK_GREY);
        assert_eq!(rules::mark_tag(driving_mark(grey_and_geosite)), "灰名单");

        // 订阅代理补充 is mark 15, 订阅代理 is 14, but the chain checks 15 first.
        let both_subs = rules::bit(rules::MARK_GEOSITE_NOCN) | rules::bit(rules::MARK_CUSNOCN);
        assert_eq!(driving_mark(both_subs), rules::MARK_CUSNOCN);

        // 白名单 outranks everything except the realip filter.
        let white_and_grey = rules::bit(rules::MARK_WHITE) | rules::bit(rules::MARK_GREY);
        assert_eq!(driving_mark(white_and_grey), rules::MARK_GREY);
        let realip_and_grey = rules::bit(rules::MARK_REALIP) | rules::bit(rules::MARK_GREY);
        assert_eq!(driving_mark(realip_and_grey), rules::MARK_REALIP);

        // Nothing matched → the unknown mark, which no pill will ever equal.
        assert_eq!(driving_mark(0), rules::MARK_UNKNOWN);
    }

    /// A hand-written route must outrank the learned no-A/no-AAAA memory.
    /// `push.apple.com` is in both `whitelist.txt` and `nov4rule.txt`; before
    /// this rule the memory won and its A query returned NODATA forever.
    #[test]
    fn manual_route_outranks_learned_memories() {
        let white_nov4 = rules::bit(rules::MARK_WHITE) | rules::bit(rules::MARK_NOV4);
        assert!(manual_route(white_nov4), "白名单必须挡住 nov4 记忆");
        let grey_nov6 = rules::bit(rules::MARK_GREY) | rules::bit(rules::MARK_NOV6);
        assert!(manual_route(grey_nov6), "灰名单必须挡住 nov6 记忆");
        let realip_nov4 = rules::bit(rules::MARK_REALIP) | rules::bit(rules::MARK_NOV4);
        assert!(manual_route(realip_nov4), "realiplist 也必须挡住 nov4 记忆");

        // Nothing hand-written → the learned memory still applies.
        assert!(!manual_route(rules::bit(rules::MARK_NOV4)));
        assert!(!manual_route(rules::bit(rules::MARK_NOV6)));
        assert!(!manual_route(0));
    }

    /// A whitelist entry must be able to release a name the ad-block rule sets
    /// have claimed. `||mcdn.bilivideo.cn^` lives in the `httpdns` set, and
    /// blocking it made B站's player walk eight mirrors before falling back to
    /// the normal CDN — which reads as a stuttering video.
    #[test]
    fn whitelist_outranks_the_ad_block_list() {
        let ad = rules::bit(rules::MARK_ADGUARD);
        let white = rules::bit(rules::MARK_WHITE);
        assert!(adguard_blocks(ad), "没有白名单时广告规则照常拦截");
        assert!(!adguard_blocks(ad | white), "白名单必须能放行被误拦的域名");
        assert!(!adguard_blocks(white));
        assert!(!adguard_blocks(0));
    }

    /// The panel sends both boxes at once, so the validators are the only thing
    /// standing between a typo and a group that cannot answer at all.
    #[test]
    fn group_settings_validators() {
        // Empty is a legal value for both: no proxy / no ECS option.
        assert!(validate_socks5("").is_ok());
        assert!(validate_ecs("").is_ok());

        assert!(validate_socks5("127.0.0.1:7887").is_ok());
        assert!(validate_socks5("[::1]:7887").is_ok());
        // A scheme would be prefixed again at dial time → `socks5h://socks5://…`.
        assert!(validate_socks5("socks5://127.0.0.1:7887").is_err());
        assert!(validate_socks5("127.0.0.1").is_err());
        assert!(validate_socks5("127.0.0.1:").is_err());
        assert!(validate_socks5(":7887").is_err());
        assert!(validate_socks5("127.0.0.1:99999").is_err());

        assert!(validate_ecs("240e:0:0:1::1").is_ok());
        assert!(validate_ecs("223.5.5.5").is_ok());
        // Prefix length is fixed in `dnsmsg::add_ecs`; accepting `240e::/20`
        // here would silently mean /56 and mislead the operator.
        assert!(validate_ecs("240e::/20").is_err());
        assert!(validate_ecs("[240e::1]").is_err());
        assert!(validate_ecs("240e::1 ").is_err());
    }

    /// A broken entry in `state/upstreams.json` must cost a warning, not the
    /// resolver: the group falls back to the `config.toml` baseline.
    #[test]
    fn bad_saved_override_falls_back_to_the_baseline() {
        let base = crate::config::GroupCfg {
            concurrent: 1,
            timeout_ms: 3000,
            socks5: String::new(),
            ecs: String::new(),
            addrs: vec!["udp://1.1.1.1:53".into()],
        };
        let broken = crate::config::GroupCfg {
            addrs: vec!["not an address".into(), "".into()],
            ..base.clone()
        };
        let g = build_group_or_baseline("foreign", &broken, &base);
        assert_eq!(g.members.len(), 1);
        assert_eq!(g.labels(), vec!["udp://1.1.1.1:53".to_string()]);
    }

    fn e(name: &str, ms: u32) -> LogEntry {
        LogEntry {
            t: 1,
            name: name.to_string(),
            qtype: "A",
            mark: 17,
            tags: String::new(),
            action: "直连",
            upstream: String::new(),
            answers: String::new(),
            ms,
        }
    }

    fn req_for(name: &hickory_proto::rr::Name) -> Message {
        let mut req = Message::new();
        req.add_query(hickory_proto::op::Query::query(
            name.clone(),
            hickory_proto::rr::RecordType::A,
        ));
        req
    }

    #[test]
    fn answers_text_keeps_three_and_summarises_the_rest() {
        use hickory_proto::rr::{Name, RecordType};
        use std::net::IpAddr;
        use std::str::FromStr;

        let name = Name::from_str("a.example.").unwrap();
        let req = req_for(&name);
        let ip = |s: &str| IpAddr::from_str(s).unwrap();

        let one = dnsmsg::response_for_hosts(&req, &name, RecordType::A, &[ip("1.2.3.4")]);
        assert_eq!(answers_text(&one), "1.2.3.4");

        let many: Vec<IpAddr> =
            ["1.1.1.1", "2.2.2.2", "3.3.3.3", "4.4.4.4", "5.5.5.5"].iter().map(|s| ip(s)).collect();
        let resp = dnsmsg::response_for_hosts(&req, &name, RecordType::A, &many);
        assert_eq!(answers_text(&resp), "1.1.1.1, 2.2.2.2, 3.3.3.3 (+2)");

        let empty = dnsmsg::response_for_hosts(&req, &name, RecordType::A, &[]);
        assert_eq!(answers_text(&empty), "", "空应答不能写成 ' (+0)'");
    }

    #[test]
    fn slow_log_ignores_fast_queries() {
        let s = SlowLog::new(10, 20);
        s.push(&e("fast.example", 19));
        assert_eq!(s.len(), 0);
        s.push(&e("edge.example", 20));
        assert_eq!(s.len(), 1, "阈值本身要算慢查询");
    }

    #[test]
    fn slow_log_keeps_descending_order() {
        let s = SlowLog::new(10, 20);
        for ms in [25, 400, 60, 130] {
            s.push(&e(&format!("d{ms}.example"), ms));
        }
        let got: Vec<u32> = s.rows(10).iter().map(|r| r.ms).collect();
        assert_eq!(got, vec![400, 130, 60, 25]);
    }

    #[test]
    fn slow_log_caps_and_drops_the_fastest() {
        let s = SlowLog::new(3, 20);
        for ms in [30, 90, 200] {
            s.push(&e(&format!("d{ms}.example"), ms));
        }
        assert_eq!(s.len(), 3);
        // Slower than everything kept → enters, fastest one leaves.
        s.push(&e("slowest.example", 900));
        let got: Vec<u32> = s.rows(10).iter().map(|r| r.ms).collect();
        assert_eq!(got, vec![900, 200, 90]);
        // Faster than everything kept → rejected outright, list untouched.
        s.push(&e("meh.example", 40));
        assert_eq!(s.len(), 3);
        let got: Vec<u32> = s.rows(10).iter().map(|r| r.ms).collect();
        assert_eq!(got, vec![900, 200, 90]);
    }

    #[test]
    fn slow_log_rows_respects_limit() {
        let s = SlowLog::new(10, 20);
        for ms in [21, 22, 23] {
            s.push(&e(&format!("d{ms}.example"), ms));
        }
        assert_eq!(s.rows(2).len(), 2);
        assert_eq!(s.rows(2)[0].ms, 23);
    }

    #[test]
    fn entries_get_distinct_cache_namespaces() {
        // A FakeIP (main), a domestic real address (node) and a proxied real
        // address (foreign) for the same name must not overwrite each other.
        assert_eq!(Entry::Main.ns(), 0);
        assert_eq!(Entry::Node.ns(), 1);
        assert_eq!(Entry::Foreign.ns(), 2);
        assert_eq!(Entry::ForeignEcs.ns(), 3);
        // The dump stores the mode flag in bit 4 of the same byte, so the
        // namespace must stay below 16.
        assert!(Entry::ForeignEcs.ns() < 16);
    }

    #[test]
    fn hot_domains_stop_growing_at_the_cap() {
        let mut m = HashMap::new();
        // Fill past the cap with names seen exactly once (the CDN case).
        for i in 0..(TOP_CAP + 500) {
            top_insert(&mut m, &format!("n{i}.example"));
        }
        assert!(m.len() <= TOP_CAP, "map grew to {}", m.len());
        // A name that is actually hot must survive the trimming.
        let mut m = HashMap::new();
        for _ in 0..50 {
            top_insert(&mut m, "hot.example");
        }
        for i in 0..(TOP_CAP + 100) {
            top_insert(&mut m, &format!("n{i}.example"));
        }
        assert!(m.len() <= TOP_CAP);
        // Counters are halved on every trim, so the number decays — what must
        // survive is the *ranking*: the hot name stays far above the newcomers.
        let hot = m.get("hot.example").copied().unwrap_or(0);
        assert!(hot > 10, "hot name dropped to {hot}");
        assert!(hot > m.get("n0.example").copied().unwrap_or(0));
    }

    /// A non-`A`/`AAAA` query must land on the same side its `A` query would.
    /// Before this, `path_other` only looked at `geosite_cn`, so a whitelisted
    /// or `cuscn` name still had its MX/TXT/SRV sent to 1.1.1.1.
    #[test]
    fn non_address_queries_follow_the_same_priority_as_a_queries() {
        let m = |mark: u8| 1u32 << mark;
        // Domestic side.
        assert_eq!(other_side(m(MARK_WHITE)), (true, MARK_WHITE));
        assert_eq!(other_side(m(MARK_CUSCN)), (true, MARK_CUSCN));
        assert_eq!(other_side(m(MARK_GEOSITE_CN)), (true, MARK_GEOSITE_CN));
        assert_eq!(other_side(m(MARK_LEARNED_REALIP)), (true, MARK_LEARNED_REALIP));
        // Foreign side.
        assert_eq!(other_side(m(MARK_GREY)), (false, MARK_GREY));
        assert_eq!(other_side(m(MARK_CUSNOCN)), (false, MARK_CUSNOCN));
        assert_eq!(other_side(m(MARK_GEOSITE_NOCN)), (false, MARK_GEOSITE_NOCN));
        assert_eq!(other_side(m(MARK_LEARNED_FAKEIP)), (false, MARK_LEARNED_FAKEIP));
        // `realiplist` outranks a geosite hit, exactly as in `route_v4`.
        assert_eq!(
            other_side(m(MARK_REALIP) | m(MARK_GEOSITE_CN)),
            (false, MARK_REALIP)
        );
        // Nothing matched: foreign, with no mark to show.
        assert_eq!(other_side(0), (false, 0));
    }
}
