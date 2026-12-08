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
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
            *v = (*v + 1) / 2;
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
    pub errors: AtomicU64,
    pub latency_ms: AtomicU64,
    pub latency_n: AtomicU64,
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
    pub fn snapshot(
        &self,
        limit: usize,
    ) -> Vec<(u64, String, &'static str, u8, String, &'static str, String, String, u32)> {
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
}

struct Ctx {
    name: String,
    qtype: RecordType,
    tags: String,
    t0: Instant,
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

        let domestic = Group::from_cfg("domestic", &tuned("domestic", &cfg.upstream.domestic))
            .expect("domestic upstream");
        let foreign = Group::from_cfg("foreign", &tuned("foreign", &cfg.upstream.foreign))
            .expect("foreign upstream");
        let foreign_ecs = cfg.upstream.foreign_ecs.as_ref().and_then(|base| {
            let c = tuned("foreign_ecs", base);
            if c.addrs.is_empty() {
                return None;
            }
            Group::from_cfg("foreign_ecs", &c).ok()
        });
        let fakeip = Group::from_cfg("fakeip", &tuned("fakeip", &cfg.upstream.fakeip))
            .expect("fakeip upstream");
        let cache = Cache::new(cfg.cache.size, cfg.cache.lazy_ttl_secs);
        Arc::new(Self {
            // 5000 rows ≈ 600 KB; the /logs page searches this whole buffer.
            logs: LogRing::new(LOG_CAP),
            slow: SlowLog::new(SLOW_CAP, SLOW_MS),
            stats: Stats::default(),
            top: Mutex::new(HashMap::new()),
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

    pub fn reset_upstreams(&self) {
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

    /// Swap in a new member list for one group. `addrs` must already be valid specs.
    fn apply_group_addrs(&self, name: &str, addrs: &[String]) -> Result<(), String> {
        let mut c = self
            .base_group_cfg(name)
            .ok_or_else(|| format!("上游组 {name} 未在 config.toml 中定义"))?;
        if addrs.is_empty() {
            if name == "foreign_ecs" {
                self.foreign_ecs.store(None);
                return Ok(());
            }
            return Err(format!("{name} 至少需要保留一个上游"));
        }
        c.addrs = addrs.to_vec();
        let g = Arc::new(Group::from_cfg(name, &c)?);
        match name {
            "domestic" => self.domestic.store(g),
            "foreign" => self.foreign.store(g),
            "fakeip" => self.fakeip.store(g),
            "foreign_ecs" => self.foreign_ecs.store(Some(g)),
            _ => return Err(format!("未知上游组: {name}")),
        }
        Ok(())
    }

    /// Apply a new member list and persist it to the override file.
    pub fn set_group_addrs(&self, name: &str, addrs: Vec<String>) -> Result<(), String> {
        self.apply_group_addrs(name, &addrs)?;
        let mut ov = self
            .up_overrides
            .lock()
            .map_err(|_| "upstream override lock poisoned".to_string())?;
        if addrs.is_empty() {
            ov.groups.remove(name);
        } else {
            ov.groups.insert(name.to_string(), addrs.clone());
        }
        ov.save(std::path::Path::new(&self.cfg.upstream.override_file))?;
        crate::log_info!("upstream group {name} -> {addrs:?}");
        Ok(())
    }

    /// Drop all overrides and rebuild the groups from `config.toml`.
    pub fn clear_overrides(&self) -> Result<(), String> {
        {
            let mut ov = self
                .up_overrides
                .lock()
                .map_err(|_| "upstream override lock poisoned".to_string())?;
            ov.groups.clear();
            ov.save(std::path::Path::new(&self.cfg.upstream.override_file))?;
        }
        for name in ["domestic", "foreign", "fakeip"] {
            let addrs = self.base_group_cfg(name).map(|c| c.addrs).unwrap_or_default();
            self.apply_group_addrs(name, &addrs)?;
        }
        if let Some(c) = self.base_group_cfg("foreign_ecs") {
            self.apply_group_addrs("foreign_ecs", &c.addrs)?;
        }
        crate::log_info!("upstream overrides cleared, config.toml baseline restored");
        Ok(())
    }

    fn bump_top(&self, name: &str) {
        let mut m = self.top.lock().unwrap_or_else(|e| e.into_inner());
        top_insert(&mut m, name);
    }

    pub fn top_domains(&self, limit: usize) -> Vec<(String, u64)> {
        let m = self.top.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<(String, u64)> = m.iter().map(|(k, v)| (k.clone(), *v)).collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        v.truncate(limit);
        v
    }

    /// Debug helper used by `/api/match`.
    pub fn inspect(&self, name: &str) -> (u32, String, String) {
        let rules = self.rules.load_full();
        let marks = rules.marks(name, &self.learned);
        let tags = rules.tags(marks);
        let (route, mark) = route_v4(marks);
        (marks, tags, format!("{:?}/{}", route, mark))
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
        let key = Key {
            ns: entry.ns(),
            name: name.clone().into_boxed_str(),
            qtype: u16::from(qtype),
            do_bit,
            leak: sw.leak_mode,
        };

        if entry == Entry::Node {
            let ctx = Ctx { name, qtype, tags: "节点解析".into(), t0 };
            if sw.cache {
                if let Some(hit) = self.cache.get(&key) {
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

        let marks = {
            let rules = self.rules.load_full();
            rules.marks(&name, &self.learned)
        };
        let tags = {
            let rules = self.rules.load_full();
            rules.tags(marks)
        };
        let ctx = Ctx { name, qtype, tags, t0 };

        if sw.block_invalid {
            if has(marks, MARK_NOV4) && qtype == RecordType::A {
                return self.reject(&ctx, MARK_NOV4, "记忆无记录", dnsmsg::nodata(&req));
            }
            if has(marks, MARK_NOV6) && qtype == RecordType::AAAA {
                return self.reject(&ctx, MARK_NOV6, "记忆无记录", dnsmsg::nodata(&req));
            }
            if has(marks, MARK_BLOCKLIST) {
                return self.reject(&ctx, MARK_BLOCKLIST, "黑名单", dnsmsg::nxdomain(&req));
            }
        }
        if sw.adguard && has(marks, MARK_ADGUARD) {
            return self.reject(&ctx, MARK_ADGUARD, "广告屏蔽", dnsmsg::nxdomain(&req));
        }
        if has(marks, MARK_DDNS) {
            let mut out = self.local_lookup(&req, &ctx.name, qtype, false).await;
            out.cacheable = false;
            return self.finish(&req, &ctx, out, None, MARK_DDNS);
        }

        if sw.cache {
            if let Some(hit) = self.cache.get(&key) {
                if hit.stale {
                    let me = self.clone();
                    let r = req.clone();
                    let k = key.clone();
                    let sw2 = sw.clone();
                    tokio::spawn(async move {
                        let name = dnsmsg::first_question(&r)
                            .map(|(n, _)| dnsmsg::normalize(&n))
                            .unwrap_or_default();
                        let marks = {
                            let rules = me.rules.load_full();
                            rules.marks(&name, &me.learned)
                        };
                        let (out, _) =
                            me.dispatch(&r, &name, marks, &sw2).await;
                        if out.cacheable {
                            let ttl = dnsmsg::min_ttl(&out.msg).max(1);
                            if let Ok(w) = dnsmsg::encode(&out.msg) {
                                me.cache.insert(k, w, ttl, out.fakeip, &out.upstream);
                            }
                        }
                    });
                }
                let (_, driving) = match qtype {
                    RecordType::A => route_v4(marks),
                    RecordType::AAAA => route_v6(marks),
                    _ => (Route::Local, 0),
                };
                return self.serve_hit(&req, hit, &ctx, driving);
            }
        }

        if let Some(ips) = self.hosts_lookup(&ctx.name) {
            let msg = dnsmsg::response_for_hosts(&req, &qname, qtype, &ips);
            return self.finish(&req, &ctx, Outcome::new(msg, "hosts", "-"), None, 0);
        }

        let (out, driving) = self.dispatch(&req, &ctx.name, marks, &sw).await;
        // Only keep a slot for the answer when the cache is actually on —
        // otherwise `finish` would keep filling a cache nobody reads.
        let store_key = if sw.cache { Some(key) } else { None };
        self.finish(&req, &ctx, out, store_key, driving)
    }

    fn hosts_lookup(&self, name: &str) -> Option<Vec<IpAddr>> {
        let rules = self.rules.load_full();
        rules.hosts.get(name).cloned()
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
            RecordType::AAAA => self.path_v6(req, name, marks).await,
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
            Route::Fakeip => self.fakeip_lookup(req, name, qt).await,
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

        let addrs = dnsmsg::a_records(&resp);
        if addrs.is_empty() {
            // Legacy `forward_1.yaml` writes the name into `nov4rule.txt` whenever an
            // A response carries no IPv4 address (`!resp_ip 0.0.0.0/0`), so that the
            // next query can be answered locally with an empty NOERROR. Note this is
            // only reached on a *successful* upstream answer — a timeout returns
            // through `upstream_fail` above and is never learned.
            self.learner.record(Kind::Nov4, name);
            self.stats.noanswer.fetch_add(1, Ordering::Relaxed);
            return Outcome::new(resp, "无应答", label);
        }

        let (direct, cn) = {
            let rules = self.rules.load_full();
            (
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V4(*ip), &rules.direct_ip)),
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V4(*ip), &rules.geoip_cn)),
            )
        };

        if direct || cn {
            self.learner.record(Kind::Realip, name);
            self.stats.realip.fetch_add(1, Ordering::Relaxed);
            return Outcome::new(resp, "直连", label);
        }

        self.learner.record(Kind::Fakeip, name);
        self.fakeip_lookup(req, name, qt).await
    }

    async fn path_v6(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        marks: u32,
    ) -> (Outcome, u8) {
        let qt = RecordType::AAAA;
        let (route, mark) = route_v6(marks);
        let out = match route {
            Route::Foreign => self.foreign_lookup(req, qt).await,
            Route::Fakeip => self.fakeip_lookup(req, name, qt).await,
            Route::LocalLearn => self.local_lookup(req, name, qt, true).await,
            Route::Local => self.local_lookup(req, name, qt, false).await,
            Route::LocalNov6 => self.local_with_nov6(req, name, qt).await,
            Route::Empty => Outcome::blocked(dnsmsg::nodata(req), "特殊域名"),
            Route::Classify => self.classify_unknown_v6(req, name, qt).await,
        };
        (out, mark)
    }

    async fn classify_unknown_v6(
        self: &Arc<Self>,
        req: &Message,
        name: &str,
        qt: RecordType,
    ) -> Outcome {
        let (mut resp, label) = match self.domestic.load_full().query(req).await {
            Ok(v) => v,
            Err(e) => return self.upstream_fail(req, e),
        };
        dnsmsg::strip_cname(&mut resp, qt);

        let addrs = dnsmsg::aaaa_records(&resp);
        if addrs.is_empty() {
            self.learner.record(Kind::Nov6, name);
            self.stats.noanswer.fetch_add(1, Ordering::Relaxed);
            // `process_v6.yaml` ends the out-of-list path with `reject 0`, i.e. the
            // upstream rcode is overwritten with NOERROR even when the authority
            // answered NXDOMAIN. So AAAA for a v4-only name is "empty", not "not found".
            return Outcome::new(dnsmsg::nodata(req), "无应答", label);
        }

        let (direct, cn) = {
            let rules = self.rules.load_full();
            (
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V6(*ip), &rules.direct_ip)),
                addrs.iter().any(|ip| rules::ip_in(IpAddr::V6(*ip), &rules.geoip_cn)),
            )
        };

        if direct || cn {
            self.learner.record(Kind::Realip, name);
            self.stats.realip.fetch_add(1, Ordering::Relaxed);
            return Outcome::new(resp, "直连", label);
        }
        self.learner.record(Kind::Fakeip, name);
        self.fakeip_lookup(req, name, qt).await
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
        if has(marks, MARK_GEOSITE_CN) {
            (self.local_lookup(req, name, qt, false).await, MARK_GEOSITE_CN)
        } else {
            (self.foreign_lookup(req, qt).await, 0)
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
                if learn {
                    self.learner.record(Kind::Realip, name);
                }
                self.stats.realip.fetch_add(1, Ordering::Relaxed);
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
                self.learner.record(Kind::Realip, name);
                if dnsmsg::aaaa_records(&resp).is_empty() {
                    self.learner.record(Kind::Nov6, name);
                    self.stats.noanswer.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.stats.realip.fetch_add(1, Ordering::Relaxed);
                }
                Outcome::new(resp, "直连", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    async fn foreign_lookup(self: &Arc<Self>, req: &Message, qt: RecordType) -> Outcome {
        match self.foreign.load_full().query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::strip_cname(&mut resp, qt);
                self.stats.realip_proxy.fetch_add(1, Ordering::Relaxed);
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
                self.stats.realip_proxy.fetch_add(1, Ordering::Relaxed);
                Outcome::new(resp, "代理(真实IP·ECS)", label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    async fn fakeip_lookup(self: &Arc<Self>, req: &Message, name: &str, _qt: RecordType) -> Outcome {
        match self.fakeip.load_full().query(req).await {
            Ok((mut resp, label)) => {
                dnsmsg::set_ttl_all(&mut resp, 5);
                self.learner.record(Kind::Fakeip, name);
                self.stats.fakeip.fetch_add(1, Ordering::Relaxed);
                Outcome::fakeip(resp, label)
            }
            Err(e) => self.upstream_fail(req, e),
        }
    }

    fn upstream_fail(&self, req: &Message, err: String) -> Outcome {
        self.stats.errors.fetch_add(1, Ordering::Relaxed);
        crate::log_warn!("upstream failed: {err}");
        Outcome::blocked(dnsmsg::servfail(req), "上游失败")
    }

    /// Single write path for the audit log: every entry also gets a chance to
    /// land in the slow list, so the two views can never disagree.
    fn record(&self, e: LogEntry) {
        self.slow.push(&e);
        self.logs.push(e);
    }

    fn serve_hit(&self, req: &Message, hit: crate::cache::Hit, ctx: &Ctx, mark: u8) -> Message {
        let mut msg = match dnsmsg::parse(&hit.wire) {
            Ok(m) => m,
            Err(_) => return dnsmsg::servfail(req),
        };
        msg.set_id(req.id());
        if hit.stale {
            dnsmsg::set_ttl_all(&mut msg, 5);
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
        self.stats.blocked.fetch_add(1, Ordering::Relaxed);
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
            if out.cacheable {
                let ttl = dnsmsg::min_ttl(&msg).max(1);
                if let Ok(wire) = dnsmsg::encode(&msg) {
                    self.cache.insert(key, wire, ttl, out.fakeip, &out.upstream);
                }
            }
        }
        let ms = ctx.t0.elapsed().as_millis() as u32;
        self.stats.latency_ms.fetch_add(ms as u64, Ordering::Relaxed);
        self.stats.latency_n.fetch_add(1, Ordering::Relaxed);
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
}
