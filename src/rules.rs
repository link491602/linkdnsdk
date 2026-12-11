//! Rule storage and domain matching.
//!
//! The legacy fork never matches a domain against each list independently.
//! `unified_matcher1` (`plugin/data_provider/domain_mapper`) collects the raw
//! rule strings of every provider, tags them with that provider's `fast_mark`
//! and then performs a single lookup with the following semantics:
//!
//! 1. Every provider contributes its rules as text (`full:` / `domain:` /
//!    `keyword:` / `regexp:`). The same string contributed by several
//!    providers accumulates the **union** of their marks.
//! 2. A `full:` or `domain:` rule additionally inherits the marks of every
//!    `domain:` ancestor of the same name (`full:a.b.com` inherits
//!    `domain:a.b.com`, `domain:b.com`, `domain:com`).
//! 3. A lookup stops at the **first** matching layer, in the fixed order
//!    `full` → `domain` → `regexp` → `keyword` (mosdns `MixMatcher.Match`).
//!
//! Point 3 is decisive and easy to get wrong: a name listed in `whitelist.txt`
//! through `keyword:itunes` *and* covered by `geolocation-!cn.srs` through
//! `domain:apple.com` is routed by the suffix rule, because the `domain` layer
//! is consulted before the `keyword` layer. Unioning all matches instead would
//! wrongly promote such names to the white list.

use crate::srs::{self, IpRanges, SuccinctSet};
use regex::Regex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::RwLock;

pub const MARK_BLOCKLIST: u8 = 1;
pub const MARK_NOV4: u8 = 2;
pub const MARK_NOV6: u8 = 3;
pub const MARK_SV4: u8 = 4;
pub const MARK_ADGUARD: u8 = 5;
pub const MARK_DDNS: u8 = 6;
pub const MARK_GREY: u8 = 7;
pub const MARK_WHITE: u8 = 8;
pub const MARK_REALIP: u8 = 9;
/// Reserved for the legacy `cnfakeipfilter` list. Nothing reads this bit any
/// more (see `RuleStore::build`), but the id keeps the numbering identical to
/// the original `rule_set.yaml`, so keep it even though it is unused.
#[allow(dead_code)]
pub const MARK_CNFAKEFILTER: u8 = 10;
pub const MARK_LEARNED_REALIP: u8 = 11;
pub const MARK_LEARNED_FAKEIP: u8 = 12;
pub const MARK_CUSCN: u8 = 13;
pub const MARK_GEOSITE_NOCN: u8 = 14;
pub const MARK_CUSNOCN: u8 = 15;
pub const MARK_GEOSITE_CN: u8 = 16;
pub const MARK_UNKNOWN: u8 = 17;

/// Bit for `mark` (kept one-based so the constant values read like the
/// legacy `fast_mark` ids).
#[inline]
pub const fn bit(mark: u8) -> u32 {
    1u32 << mark
}

pub fn mark_tag(mark: u8) -> &'static str {
    match mark {
        // `0` is not a set: it is what a query carries when it was answered
        // before classification ever ran — blocked by type (`block_aaaa`,
        // `block_soa_ptr_https`), served from a cache hit on the node / debug
        // entries, or resolved from `hosts`. Naming it "未命中" would be a lie
        // (nothing was matched), and the empty string is also what makes the
        // log's highlight pick no pill instead of the wrong one.
        0 => "",
        MARK_BLOCKLIST => "黑名单",
        MARK_NOV4 => "记忆无V4",
        MARK_NOV6 => "记忆无V6",
        MARK_SV4 => "特殊域名",
        MARK_ADGUARD => "广告屏蔽",
        MARK_DDNS => "DDNS域名",
        MARK_GREY => "灰名单",
        MARK_WHITE => "白名单",
        MARK_REALIP => "!CN fakeip filter",
        MARK_CNFAKEFILTER => "CN fakeip filter",
        MARK_LEARNED_REALIP => "记忆直连",
        MARK_LEARNED_FAKEIP => "记忆代理",
        MARK_CUSCN => "订阅直连补充",
        MARK_GEOSITE_NOCN => "订阅代理",
        MARK_CUSNOCN => "订阅代理补充",
        MARK_GEOSITE_CN => "订阅直连",
        _ => "未命中",
    }
}

/// A plain domain set, used for the runtime learned lists (all `full:`).
#[derive(Default)]
pub struct DomainSet {
    /// `name -> day learned` (days since the Unix epoch). `0` means **static**:
    /// the entry came from a hand-maintained text list, so it never expires.
    /// Learned entries carry the day they were first recorded and are ignored
    /// once they exceed the learning TTL (see [`fresh_exact`]).
    exact: std::collections::HashMap<Box<str>, u32>,
    suffix: std::collections::HashSet<Box<str>>,
    keyword: Vec<String>,
    regex: Vec<Regex>,
}

/// Days since the Unix epoch. One `clock_gettime` (~25 ns), so calling it per
/// query is free compared to a 130 µs lookup, and it can never go stale the way
/// a cached "today" would across midnight.
pub fn now_day() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as u32)
        .unwrap_or(0)
}

/// A learned mark older than this is ignored once, which pushes the name back
/// through `Classify` so a stale decision (CDN moved to CN, IPv6 got added,
/// "no A record" no longer true) is corrected on the next visit.
static LEARN_TTL_DAYS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(7);

pub fn set_learn_ttl_days(days: u32) {
    LEARN_TTL_DAYS.store(days.max(1), std::sync::atomic::Ordering::Relaxed);
}

pub fn learn_ttl_days() -> u32 {
    LEARN_TTL_DAYS.load(std::sync::atomic::Ordering::Relaxed)
}

impl DomainSet {
    /// Insert or refresh. Returns `true` when the name was not present before.
    pub fn add_exact_day(&mut self, d: &str, day: u32) -> bool {
        use std::collections::hash_map::Entry;
        match self.exact.entry(d.into()) {
            Entry::Occupied(mut e) => {
                e.insert(day);
                false
            }
            Entry::Vacant(v) => {
                v.insert(day);
                true
            }
        }
    }

    fn add_suffix(&mut self, d: &str) {
        self.suffix.insert(d.into());
    }

    fn add_keyword(&mut self, d: &str) {
        self.keyword.push(d.to_string());
    }

    fn add_regex(&mut self, d: &str) {
        if let Ok(re) = Regex::new(d) {
            self.regex.push(re);
        }
    }

    /// Exact (`full:`) membership that also honours the learning TTL.
    pub fn fresh_exact(&self, name: &str, now: u32) -> bool {
        match self.exact.get(name) {
            None => false,
            Some(&day) => day == 0 || now.saturating_sub(day) <= learn_ttl_days(),
        }
    }

    /// Drop entries that have been stale for longer than `keep_days`.
    /// Static entries (`day == 0`) are never touched.
    pub fn prune(&mut self, now: u32, keep_days: u32) -> usize {
        let before = self.exact.len();
        self.exact
            .retain(|_, day| *day == 0 || now.saturating_sub(*day) <= keep_days);
        before - self.exact.len()
    }

    /// Entries the mapper would actually honour right now. Differs from
    /// [`len`] while stale-but-not-yet-pruned entries are still on disk.
    pub fn fresh_len(&self, now: u32) -> usize {
        let ttl = learn_ttl_days();
        self.exact
            .values()
            .filter(|d| **d == 0 || now.saturating_sub(**d) <= ttl)
            .count()
            + self.suffix.len()
            + self.keyword.len()
            + self.regex.len()
    }

    /// Union of the masks of every `domain:` ancestor.
    pub fn suffix_union(&self, name: &str) -> u32 {
        if self.suffix.is_empty() {
            return 0;
        }
        let mut m = if self.suffix.contains(name) { 1 } else { 0 };
        for (i, b) in name.bytes().enumerate() {
            if b == b'.' && self.suffix.contains(&name[i + 1..]) {
                m = 1;
            }
        }
        m
    }

    /// Serialise as mosdns-style text lines (used when persisting learned lists).
    ///
    /// The learned day rides along as a `#d=<day>` comment, which keeps the file
    /// byte-compatible with mosdns (`load_text_domains` strips `#...` anyway) and
    /// means no sidecar file has to be kept in sync.
    pub fn dump_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.exact.len() + self.suffix.len());
        for (d, day) in &self.exact {
            if *day == 0 {
                out.push(format!("full:{d}"));
            } else {
                out.push(format!("full:{d} #d={day}"));
            }
        }
        for d in &self.suffix {
            out.push(format!("domain:{d}"));
        }
        out.sort();
        out
    }
}

/// Domain lists produced at runtime (was `domain_output`).
#[derive(Default)]
pub struct Learned {
    pub nov4: RwLock<DomainSet>,
    pub nov6: RwLock<DomainSet>,
    pub sv4: RwLock<DomainSet>,
    pub realip: RwLock<DomainSet>,
    pub fakeip: RwLock<DomainSet>,
}

impl Learned {
    /// `(mark, set)` in `domain_mapper` rule order.
    pub fn layers(&self) -> [(u8, &RwLock<DomainSet>); 5] {
        [
            (MARK_NOV4, &self.nov4),
            (MARK_NOV6, &self.nov6),
            (MARK_SV4, &self.sv4),
            (MARK_LEARNED_REALIP, &self.realip),
            (MARK_LEARNED_FAKEIP, &self.fakeip),
        ]
    }
}

pub struct RuleStore {
    /// `full:` rules → union of the marks of every provider carrying them.
    exact: HashMap<Box<str>, u32>,
    /// `domain:` rules → union of the marks of every provider carrying them.
    suffix: HashMap<Box<str>, u32>,
    /// Binary `.srs` tries. A trie holds both exact and suffix entries, which
    /// is why it participates in the suffix layer: `domain` still precedes
    /// `regexp`/`keyword`, so the observable result is identical.
    srs: Vec<(SuccinctSet, u32)>,
    keywords: Vec<(Box<str>, u32)>,
    regexes: Vec<(Regex, u32)>,

    pub direct_ip: IpRanges,
    pub geoip_cn: IpRanges,
    pub hosts: HashMap<String, Vec<IpAddr>>,
    pub stats: Vec<(&'static str, usize)>,
    /// 在 `config` 里声明了、却加载出 0 条的强制集合。
    ///
    /// 非空表示进程处于**降级**状态：能解析、面板能开，但分流结论不可信。
    /// 之所以不 fail-fast 退出，是因为 `exit` 会让 launchd 反复拉起反复退出，
    /// 整机没有解析器——比"结论错但能用"更糟。见 [`load_store`] 顶部说明。
    pub degraded: Vec<&'static str>,
    /// `geoip_cn` 声明了却是空的。单列一个 bool 是因为它出现在
    /// `classify_unknown_v4` / `path_v6` 的热路径上，不能每查一次都去扫 `degraded`。
    pub geoip_cn_broken: bool,
}

impl RuleStore {
    /// Marks of `name`, replicating `domain_mapper.Exec` + `MixMatcher.Match`.
    pub fn marks(&self, name: &str, learned: &Learned) -> u32 {
        let mut exact = self.exact.get(name).copied().unwrap_or(0);
        let mut suf = self.suffix_union(name);

        let now = now_day();
        for (mark, lock) in learned.layers() {
            if let Ok(set) = lock.read() {
                // A stale entry is deliberately ignored instead of deleted: the
                // name then falls through to `Classify`, which re-learns it with
                // today's date (see `Learner::record`).
                if set.fresh_exact(name, now) {
                    exact |= bit(mark);
                }
                if set.suffix_union(name) != 0 {
                    suf |= bit(mark);
                }
            }
        }

        // Layer 1: full: — inherits every domain: ancestor.
        if exact != 0 {
            return exact | suf;
        }
        // Layer 2: domain: — union over the whole ancestor chain.
        if suf != 0 {
            return suf;
        }
        // Layer 3: regexp:
        for (re, b) in &self.regexes {
            if re.is_match(name) {
                return *b;
            }
        }
        // Layer 4: keyword:
        for (kw, b) in &self.keywords {
            if name.contains(&**kw) {
                return *b;
            }
        }
        0
    }

    fn suffix_union(&self, name: &str) -> u32 {
        let mut m = self.suffix.get(name).copied().unwrap_or(0);
        for (i, b) in name.bytes().enumerate() {
            if b == b'.' {
                if let Some(&x) = self.suffix.get(&name[i + 1..]) {
                    m |= x;
                }
            }
        }
        if !self.srs.is_empty() {
            let src = name.as_bytes();
            let n = src.len().min(255);
            let mut buf = [0u8; 255];
            for (i, b) in src[..n].iter().enumerate() {
                buf[n - 1 - i] = *b;
            }
            for (set, b) in &self.srs {
                if set.has_reversed(&buf[..n]) {
                    m |= *b;
                }
            }
        }
        m
    }

    /// Human readable set list, same shape as mosdns `domain_set`.
    pub fn tags(&self, marks: u32) -> String {
        let mut parts: Vec<&'static str> = Vec::new();
        for m in 1u8..=16 {
            if marks & bit(m) != 0 {
                parts.push(mark_tag(m));
            }
        }
        if parts.is_empty() {
            "未命中".to_string()
        } else {
            parts.join("|")
        }
    }
}

#[inline]
pub fn has(marks: u32, mark: u8) -> bool {
    marks & bit(mark) != 0
}

/// A host name we are willing to keep: ASCII letters, digits, dot, hyphen and
/// underscore, at most 253 bytes.
///
/// Shared by the runtime learner and the startup list loader. The loader used
/// to accept any text after the `full:` / `domain:` prefix, so the mosdns-era
/// `domain_output` leftovers (`full:0000000001\ 2026-11-02\ host #d=20795`,
/// with the hit count and date still glued on) were read back into the matcher
/// on every boot and written out again on every flush.
pub fn is_learnable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Builder {
    exact: HashMap<Box<str>, u32>,
    suffix: HashMap<Box<str>, u32>,
    srs: Vec<(SuccinctSet, u32)>,
    keywords: Vec<(Box<str>, u32)>,
    kw_pos: HashMap<Box<str>, usize>,
    regexes: Vec<(Regex, u32)>,
    re_pos: HashMap<Box<str>, usize>,
    stats: Vec<(&'static str, usize)>,
}

impl Builder {
    /// Feed one mosdns-style rule line.
    ///
    /// `MixMatcher.Add` rejects any line without a recognised `type:` prefix
    /// (there is no default matcher configured), so such lines are dropped.
    fn add_rule(&mut self, line: &str, mark: u8) -> bool {
        let b = bit(mark);
        let (typ, pat) = match line.split_once(':') {
            Some(v) => v,
            None => return false,
        };
        match typ {
            "full" => {
                *self.exact.entry(pat.into()).or_insert(0) |= b;
                true
            }
            "domain" => {
                *self.suffix.entry(pat.into()).or_insert(0) |= b;
                true
            }
            "keyword" => {
                if let Some(&i) = self.kw_pos.get(pat) {
                    self.keywords[i].1 |= b;
                } else {
                    self.kw_pos.insert(pat.into(), self.keywords.len());
                    self.keywords.push((pat.into(), b));
                }
                true
            }
            "regexp" => {
                if let Some(&i) = self.re_pos.get(pat) {
                    self.regexes[i].1 |= b;
                    return true;
                }
                match Regex::new(pat) {
                    Ok(re) => {
                        self.re_pos.insert(pat.into(), self.regexes.len());
                        self.regexes.push((re, b));
                        true
                    }
                    Err(_) => false,
                }
            }
            _ => false,
        }
    }

    fn add_text_file(&mut self, path: &Path, mark: u8) -> usize {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return 0,
        };
        let mut n = 0;
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('!') {
                continue;
            }
            if self.add_rule(line, mark) {
                n += 1;
            }
        }
        n
    }

    fn add_srs_file(&mut self, path: &Path, mark: u8) -> Result<usize, String> {
        let data = srs::load(path)?;
        let n = data.rule_count();
        for trie in data.domains {
            self.srs.push((trie, bit(mark)));
        }
        for kw in data.keywords {
            self.add_rule(&format!("keyword:{kw}"), mark);
        }
        for re in data.regexes {
            self.add_rule(&format!("regexp:{re}"), mark);
        }
        Ok(n)
    }

    fn add_list(
        &mut self,
        name: &'static str,
        dir: &Path,
        files: &[String],
        mark: u8,
    ) {
        let mut n = 0;
        for f in files {
            n += self.add_text_file(&dir.join(f), mark);
        }
        self.stats.push((name, n));
    }

    fn finish(self) -> RuleStore {
        RuleStore {
            exact: self.exact,
            suffix: self.suffix,
            srs: self.srs,
            keywords: self.keywords,
            regexes: self.regexes,
            direct_ip: IpRanges::default(),
            geoip_cn: IpRanges::default(),
            hosts: HashMap::new(),
            stats: self.stats,
            degraded: Vec::new(),
            geoip_cn_broken: false,
        }
    }
}

/// AdGuard rule parsing, mirroring `plugin/executable/adguard` byte for byte:
/// only `||domain^`, `@@||domain^`, `/regex/` and bare `domain.tld` survive;
/// every other AdGuard syntax (`$modifiers`, cosmetic rules, paths) is dropped.
fn parse_adguard_line(line: &str, mark: u8, out: &mut Builder) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with('!') || line.starts_with('#') {
        return false;
    }
    // IP rules (`0.0.0.0 host`) are ignored by the legacy parser.
    if line.contains(|c: char| c.is_ascii_digit())
        && (line.contains("127.0.0.1") || line.contains("0.0.0.0") || line.contains("::"))
        && line.split_whitespace().count() > 1
    {
        return false;
    }
    if line.contains("#?#") || line.contains("##") || line.contains("$$") {
        return false;
    }

    // `@@||domain^` is an *exception* rule. The legacy plugin this parser mirrors
    // only ever builds a block list, so there is nothing to subtract from — and
    // collecting the name into a `Vec` that nobody reads (which is what this used
    // to do) is worse than ignoring it: it looks supported and silently is not.
    if line.starts_with("@@||") {
        return false;
    }

    let body = if let Some(rest) = line.strip_prefix("||") {
        match rest.strip_suffix('^') {
            Some(d) if is_adguard_domain(d) => d,
            _ => return false,
        }
    } else if line.len() > 2 && line.starts_with('/') && line.ends_with('/') {
        let pat = &line[1..line.len() - 1];
        return out.add_rule(&format!("regexp:{pat}"), mark);
    } else if is_bare_domain(line) {
        return out.add_rule(&format!("full:{line}"), mark);
    } else {
        return false;
    };

    let d = body.trim_start_matches("*.").trim_start_matches('.');
    if d.is_empty() {
        return false;
    }
    if d.contains('*') {
        let re = d.replace('.', "\\.").replace('*', ".*");
        return out.add_rule(&format!("regexp:{re}"), mark);
    }
    out.add_rule(&format!("domain:{d}"), mark)
}

fn is_adguard_domain(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_' || b == b'*')
}

fn is_bare_domain(s: &str) -> bool {
    !s.is_empty()
        && s.contains('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

fn load_adguard(b: &mut Builder, dir: &Path, mark: u8) -> usize {
    let cfg_path = dir.join("config.json");
    let mut enabled: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&cfg_path) {
        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&text) {
            for item in arr {
                if item.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
                    continue;
                }
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    enabled.push(id.to_string());
                }
            }
        }
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut n = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rules") {
            continue;
        }
        let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !enabled.iter().any(|e| e == id) {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                crate::log_warn!("adguard rule file {} unreadable: {e}", path.display());
                continue;
            }
        };
        for line in text.lines() {
            if parse_adguard_line(line, mark, b) {
                n += 1;
            }
        }
    }
    n
}

/// 一段 AdGuard 规则文本能真正解析出多少条 —— 在线更新的校验入口。
///
/// 复用 [`parse_adguard_line`] 而不是数非空行，因为「行数」会放过两种坏内容：
/// 整份都是 `@@||` 例外规则（行数好看，实际一条都没进 blocklist），以及
/// 上游换了格式之后全部行都解析不出来的情况。用同一个解析器计数，面板显示的
/// `rule_count` 与下次启动真正收进去的条数就永远一致。
pub(crate) fn count_adguard_rules(text: &str) -> usize {
    let mut b = Builder::default();
    let mut n = 0;
    for line in text.lines() {
        if parse_adguard_line(line, MARK_ADGUARD, &mut b) {
            n += 1;
        }
    }
    n
}

pub fn load_hosts(map: &mut HashMap<String, Vec<IpAddr>>, path: &Path) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        // The list is optional and `txt_hosts` is enabled in the shipped
        // config, so a machine without the file must still start. Anything
        // other than "not found" (permissions, bad encoding) is still fatal.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::log_warn!("hosts file missing, skipped: {}", path.display());
            return Ok(());
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let name = match it.next() {
            Some(v) => v.to_ascii_lowercase(),
            None => continue,
        };
        let ips: Vec<IpAddr> = it.filter_map(|s| s.parse().ok()).collect();
        // A name with no address is a deliberate "there is nothing here": it
        // stays in the map with an empty list, so `response_for_hosts` answers
        // an empty NOERROR (NODATA). That is the honest way to silence a client
        // that keeps polling a name you do not want resolved — better than
        // pointing it at 0.0.0.0, which some stacks route to localhost.
        map.entry(name).or_default().extend(ips);
    }
    Ok(())
}

pub fn load_ip_text(set: &mut IpRanges, path: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(net) = line.parse::<ipnet::IpNet>() {
            match net {
                ipnet::IpNet::V4(n) => {
                    let s = u32::from(n.network());
                    let b = n.prefix_len();
                    let size = if b == 0 { u32::MAX } else { (1u64 << (32 - b)) as u32 - 1 };
                    set.v4.push((s, s.saturating_add(size)));
                }
                ipnet::IpNet::V6(n) => {
                    let s = u128::from(n.network());
                    let b = n.prefix_len();
                    let size = if b == 0 { u128::MAX } else { (1u128 << (128 - b)) - 1 };
                    set.v6.push((s, s.saturating_add(size)));
                }
            }
        } else if let Ok(ip) = line.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(v4) => {
                    let x = u32::from(v4);
                    set.v4.push((x, x));
                }
                IpAddr::V6(v6) => {
                    let x = u128::from(v6);
                    set.v6.push((x, x));
                }
            }
        }
    }
    set.sort();
    Ok(())
}

fn load_srs_ips(set: &mut IpRanges, path: &Path) -> Result<usize, String> {
    let mut data = srs::load(path)?;
    let n = data.ips.len();
    set.v4.append(&mut data.ips.v4);
    set.v6.append(&mut data.ips.v6);
    set.sort();
    Ok(n)
}

/// Which `fast_mark` an `srs/*.json` descriptor feeds.
fn srs_mark(ty: &str) -> Option<u8> {
    match ty {
        "geositecn" => Some(MARK_GEOSITE_CN),
        "geositenocn" => Some(MARK_GEOSITE_NOCN),
        "cuscn" => Some(MARK_CUSCN),
        "cusnocn" => Some(MARK_CUSNOCN),
        _ => None,
    }
}

pub struct LoadReport {
    pub entries: Vec<(&'static str, usize)>,
    /// 加载失败但被跳过的**数据文件**，每项是 `path: error`。
    ///
    /// 非空时进程仍然启动。理由见 [`load_store`] 顶部关于"配置错 vs 数据错"的说明。
    pub skipped: Vec<String>,
    /// 声明了但加载出 0 条的强制集合（`geosite_cn` / `geosite_nocn` / `geoip_cn`）。
    /// 非空时进程仍启动，但处于降级状态。
    pub degraded: Vec<&'static str>,
    pub elapsed_ms: u128,
}

/// 加载全部规则。
///
/// 错误分两类，处理方式不同：
///
/// - **配置错**（`config.toml`、`srs/*.json` 描述符读不出/解析不了）：直接返回 `Err`，
///   由 `main` 退出。这类错误是人为改动引入的，fail-fast 才能让问题立刻暴露。
/// - **数据错**（某个 `.srs` / 文本列表损坏、下载被截断、解压失败）：记 `ERROR`、
///   跳过该文件、继续启动。DNS 服务"少一个规则集"远好于"完全不起"——后者会让
///   launchd 反复拉起、反复退出，整机没有解析器，只能进系统手动恢复。
///
/// 被跳过的文件汇总在 [`LoadReport::skipped`]，由 `main` 在启动日志里再报一次。
///
/// 跳过之后，`geosite_cn` / `geosite_nocn` / `geoip_cn` 这类**声明了却变成 0 条**的
/// 强制集合会被记进 [`LoadReport::degraded`]。降级不等于可以忽略：`geoip_cn` 为空时
/// `classify_unknown_*` 里 `ip_in` 恒为 false，所有"未命中任何域名集合"的查询都会
/// 被判成境外——所以引擎会在这种状态下停止学习 `Fakeip`（见 `fakeip_lookup` 的
/// `learn` 参数），避免把错误结论写进 7 天有效的持久列表。
pub fn load_store(cfg: &crate::config::RulesCfg) -> Result<(RuleStore, LoadReport), String> {
    let t0 = std::time::Instant::now();
    let dir = Path::new(&cfg.dir);
    let mut b = Builder::default();
    let mut skipped: Vec<String> = Vec::new();

    // ---- domain_mapper rule order (mark ids are fixed by the legacy config).
    b.add_list("blocklist", dir, &cfg.txt_blocklist, MARK_BLOCKLIST);
    // marks 2/3/4 are the runtime learned lists (see `Learned`).
    let adg = load_adguard(&mut b, &dir.join(&cfg.adguard_dir), MARK_ADGUARD);
    if adg == 0 {
        // A non-zero enabled count with zero parsed rules means the `.rules` files were
        // unreadable (they are often 0600 root-owned) — surface it instead of failing silent.
        crate::log_warn!(
            "adguard: 0 rules parsed from {} (check file permissions; legacy runs as root)",
            dir.join(&cfg.adguard_dir).display()
        );
    }
    b.stats.push(("adguard", adg));
    b.add_list("ddnslist", dir, &cfg.txt_ddnslist, MARK_DDNS);
    b.add_list("greylist", dir, &cfg.txt_greylist, MARK_GREY);
    b.add_list("whitelist", dir, &cfg.txt_whitelist, MARK_WHITE);
    b.add_list("realiplist", dir, &cfg.txt_realiplist, MARK_REALIP);
    // `rule/cnfakeipfilter.txt` is intentionally *not* loaded any more: since
    // `cn_fakeip` was dropped nothing reads mark 10, and a count on the panel
    // that no branch consults is just noise. The mark id stays reserved so the
    // numbering still lines up with the original `rule_set.yaml`.

    // ---- srs-backed lists (13/14/15/16) + geoip_cn.
    let mut geoip_cn = IpRanges::default();
    // 哪些强制集合在配置里**声明过**。只有声明过、结果却是 0 条才算降级；
    // 压根没配（例如用户自愿不要 geoip_cn）是正常配置，不该报警。
    let mut declared: Vec<&'static str> = Vec::new();
    if cfg.srs_config.is_empty() {
        // 老格式（直接列文件、没有 srs/*.json 描述符）。同样要记录被跳过的文件，
        // 否则这条路径上坏文件会静默变成「0 条规则」，和上面 srs_config 分支不一致。
        fn feed(
            b: &mut Builder,
            skipped: &mut Vec<String>,
            dir: &Path,
            files: &[String],
            mark: u8,
            label: &'static str,
        ) {
            let mut n = 0;
            for f in files {
                let p = dir.join(f);
                if p.extension().and_then(|e| e.to_str()) == Some("srs") {
                    match b.add_srs_file(&p, mark) {
                        Ok(c) => n += c,
                        Err(e) => {
                            crate::log_error!("srs 加载失败，已跳过 {}: {e}", p.display());
                            skipped.push(format!("{}: {e}", p.display()));
                        }
                    }
                } else {
                    n += b.add_text_file(&p, mark);
                }
            }
            b.stats.push((label, n));
        }
        feed(&mut b, &mut skipped, dir, &cfg.srs_cuscn, MARK_CUSCN, "cuscn");
        feed(&mut b, &mut skipped, dir, &cfg.srs_geosite_nocn, MARK_GEOSITE_NOCN, "geosite_nocn");
        feed(&mut b, &mut skipped, dir, &cfg.srs_cusnocn, MARK_CUSNOCN, "cusnocn");
        feed(&mut b, &mut skipped, dir, &cfg.srs_geosite_cn, MARK_GEOSITE_CN, "geosite_cn");
        if !cfg.srs_geosite_cn.is_empty() {
            declared.push("geosite_cn");
        }
        if !cfg.srs_geosite_nocn.is_empty() {
            declared.push("geosite_nocn");
        }
        if !cfg.srs_geoip_cn.is_empty() {
            declared.push("geoip_cn");
        }
        for f in &cfg.srs_geoip_cn {
            let p = dir.join(f);
            if let Err(e) = load_srs_ips(&mut geoip_cn, &p) {
                crate::log_error!("geoip_cn 加载失败，已跳过 {}: {e}", p.display());
                skipped.push(format!("{}: {e}", p.display()));
            }
        }
        b.stats.push(("geoip_cn", geoip_cn.len()));
    } else {
        let mut counts: HashMap<&'static str, usize> = HashMap::new();
        for rel in &cfg.srs_config {
            let path = dir.join(rel);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            let arr: Vec<serde_json::Value> = serde_json::from_str(&text)
                .map_err(|e| format!("parse {}: {e}", path.display()))?;
            for item in arr {
                if item.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
                    continue;
                }
                let ty = item.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let files: Vec<String> = match item.get("files") {
                    Some(serde_json::Value::String(s)) => vec![s.clone()],
                    Some(serde_json::Value::Array(a)) => a
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => Vec::new(),
                };
                let label: &'static str = match ty.as_str() {
                    "geositecn" => "geosite_cn",
                    "geositenocn" => "geosite_nocn",
                    "cuscn" => "cuscn",
                    "cusnocn" => "cusnocn",
                    "geoipcn" => "geoip_cn",
                    _ => continue,
                };
                // 只要描述符里 `enabled: true` 就算"声明过"，与文件在不在无关：
                // 文件被删掉正是需要报警的情形。
                if matches!(label, "geosite_cn" | "geosite_nocn" | "geoip_cn")
                    && !declared.contains(&label)
                {
                    declared.push(label);
                }
                for f in files {
                    let p = dir.join(&f);
                    if !p.exists() {
                        continue;
                    }
                    let n = if ty == "geoipcn" {
                        match load_srs_ips(&mut geoip_cn, &p) {
                            Ok(n) => n,
                            Err(e) => {
                                crate::log_error!("geoip_cn 加载失败，已跳过 {}: {e}", p.display());
                                skipped.push(format!("{}: {e}", p.display()));
                                0
                            }
                        }
                    } else if p.extension().and_then(|e| e.to_str()) == Some("srs") {
                        match b.add_srs_file(&p, srs_mark(&ty).unwrap_or(0)) {
                            Ok(n) => n,
                            Err(e) => {
                                crate::log_error!("srs 加载失败，已跳过 {}: {e}", p.display());
                                skipped.push(format!("{}: {e}", p.display()));
                                0
                            }
                        }
                    } else {
                        b.add_text_file(&p, srs_mark(&ty).unwrap_or(0))
                    };
                    *counts.entry(label).or_insert(0) += n;
                }
            }
        }
        for label in ["cuscn", "geosite_nocn", "cusnocn", "geosite_cn", "geoip_cn"] {
            b.stats.push((label, counts.get(label).copied().unwrap_or(0)));
        }
    }

    let mut direct_ip = IpRanges::default();
    for f in &cfg.txt_direct_ip {
        let p = dir.join(f);
        if let Err(e) = load_ip_text(&mut direct_ip, &p) {
            crate::log_error!("direct_ip 加载失败，已跳过 {}: {e}", p.display());
            skipped.push(format!("{}: {e}", p.display()));
        }
    }
    b.stats.push(("direct_ip", direct_ip.len()));

    let mut hosts = HashMap::new();
    for f in &cfg.txt_hosts {
        let p = dir.join(f);
        if let Err(e) = load_hosts(&mut hosts, &p) {
            crate::log_error!("hosts 加载失败，已跳过 {}: {e}", p.display());
            skipped.push(format!("{}: {e}", p.display()));
        }
    }

    let mut store = b.finish();
    store.direct_ip = direct_ip;
    store.geoip_cn = geoip_cn;
    store.hosts = hosts;

    // 声明过却 0 条 —— 降级。用最终统计而不是"加载时有没有报错"，因为文件缺失
    // （`!p.exists() { continue }`）不会产生错误，但同样让集合变空。
    for label in &declared {
        let n = store
            .stats
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        if n == 0 {
            store.degraded.push(label);
        }
    }
    store.geoip_cn_broken = store.degraded.contains(&"geoip_cn");

    let report = LoadReport {
        entries: store.stats.clone(),
        skipped,
        degraded: store.degraded.clone(),
        elapsed_ms: t0.elapsed().as_millis(),
    };
    Ok((store, report))
}

/// Parse a mosdns-style text domain list into a plain [`DomainSet`].
///
/// `default_day` is what entries without an explicit `#d=<day>` comment get:
/// pass `0` for hand-maintained lists (never expire) and `now_day()` for the
/// learned lists, whose entries should start their TTL clock now.
pub fn load_text_domains(set: &mut DomainSet, path: &Path, default_day: u32) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    for raw in text.lines() {
        let (body, day) = match raw.split_once('#') {
            Some((b, c)) => {
                let d = c
                    .trim()
                    .strip_prefix("d=")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(default_day);
                (b, d)
            }
            None => (raw, default_day),
        };
        let line = body.trim();
        if line.is_empty() || line.starts_with('!') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("full:") {
            let d = rest.trim();
            if is_learnable(d) {
                set.add_exact_day(d, day);
            }
        } else if let Some(rest) = line.strip_prefix("domain:") {
            let d = rest.trim();
            if is_learnable(d) {
                set.add_suffix(d);
            }
        } else if let Some(rest) = line.strip_prefix("keyword:") {
            set.add_keyword(rest.trim());
        } else if let Some(rest) = line.strip_prefix("regexp:") {
            set.add_regex(rest.trim());
        }
    }
    Ok(())
}

/// Seed learned lists from the legacy `gen/*.txt` files (read-only import).
///
/// Entries carry their persisted `#d=<day>`; files written by mosdns have no
/// comment, so those entries start their TTL clock at `default_day`.
pub fn seed_learned(learned: &Learned, dir: &Path, default_day: u32) {
    let pairs: [(&str, &RwLock<DomainSet>); 5] = [
        ("nov4rule.txt", &learned.nov4),
        ("nov6rule.txt", &learned.nov6),
        ("sv4rule.txt", &learned.sv4),
        ("realiprule.txt", &learned.realip),
        ("fakeiprule.txt", &learned.fakeip),
    ];
    for (file, lock) in pairs {
        let path = dir.join(file);
        if !path.exists() {
            continue;
        }
        if let Ok(mut set) = lock.write() {
            let _ = load_text_domains(&mut set, &path, default_day);
        }
    }
}

/// Drop learned entries that have been stale for `keep_days`. Called at startup
/// so the lists cannot grow without bound across restarts.
pub fn prune_learned(learned: &Learned, now: u32, keep_days: u32) -> usize {
    let mut dropped = 0;
    for (_, lock) in learned.layers() {
        if let Ok(mut set) = lock.write() {
            dropped += set.prune(now, keep_days);
        }
    }
    dropped
}

pub fn ip_in(ip: IpAddr, ranges: &IpRanges) -> bool {
    ranges.contains(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: u32) -> u32 {
        y
    }

    /// `0` means "answered before classification", not "matched nothing".
    /// The log highlight compares pill text against this, so it must be empty
    /// rather than "未命中" — otherwise a type-blocked row would claim a
    /// driving set it never had.
    #[test]
    fn mark_zero_names_no_set() {
        assert_eq!(mark_tag(0), "");
        assert_eq!(mark_tag(MARK_UNKNOWN), "未命中");
        assert_eq!(mark_tag(MARK_GREY), "灰名单");
    }

    /// The startup loader used to accept anything after `full:` / `domain:`,
    /// so the mosdns `domain_output` leftovers — hit count and date still glued
    /// to the front with backslashes — were re-read into the matcher on every
    /// boot and written back out on every flush.
    #[test]
    fn loader_drops_mosdns_era_junk_lines() {
        let p = std::env::temp_dir().join(format!("dnsdk-junk-{}.txt", std::process::id()));
        std::fs::write(
            &p,
            r#"full:0000000001\ 2026-08-22\ rr0.googlevideo.com #d=20795
full:good.example #d=20795
domain:ok.example
"#,
        )
        .unwrap();
        let mut set = DomainSet::default();
        load_text_domains(&mut set, &p, 0).unwrap();
        std::fs::remove_file(&p).ok();

        // The file's `#d=20795` overrides the default day, so ask one day later.
        assert!(set.fresh_exact("good.example", 20_796));
        assert!(
            !set.fresh_exact("0000000001\\ 2026-08-22\\ rr0.googlevideo.com", 20_796),
            "带计数前缀的脏行不能进入匹配器"
        );
    }

    #[test]
    fn is_learnable_accepts_only_host_characters() {
        assert!(is_learnable("good.example"));
        assert!(is_learnable("a-b_c.d"));
        assert!(!is_learnable(""));
        assert!(!is_learnable(r"0000000001\ 2026-08-22\ x.com"));
        assert!(!is_learnable("a b.com"));
    }

    #[test]
    fn ttl_makes_stale_entries_invisible_but_keeps_them() {
        set_learn_ttl_days(7);
        let mut s = DomainSet::default();
        s.add_exact_day("fresh.example", day(100));
        s.add_exact_day("stale.example", day(90));
        s.add_exact_day("static.example", 0);

        assert!(s.fresh_exact("fresh.example", 105));
        assert!(!s.fresh_exact("stale.example", 105), "10 天前的记忆必须失效");
        assert!(s.fresh_exact("static.example", 100_000), "静态条目永不过期");
        // 失效只是「忽略」，条目本身还在，等 Classify 重新判定后刷新日期。
        assert_eq!(s.fresh_len(105), 2);
        assert!(!s.add_exact_day("stale.example", 105));
        assert!(s.fresh_exact("stale.example", 105), "重新学习后立刻恢复");
    }

    #[test]
    fn prune_drops_only_long_dead_entries() {
        set_learn_ttl_days(7);
        let mut s = DomainSet::default();
        s.add_exact_day("a.example", 105);
        s.add_exact_day("b.example", 10);
        s.add_exact_day("static.example", 0);
        assert_eq!(s.prune(110, 30), 1);
        assert_eq!(s.fresh_len(110), 2);
        assert!(s.fresh_exact("a.example", 110));
        assert!(s.fresh_exact("static.example", 110));
    }

    #[test]
    fn dump_and_load_roundtrip_keeps_the_learned_day() {
        let mut a = DomainSet::default();
        a.add_exact_day("x.example", 19999);
        a.add_exact_day("static.example", 0);
        let lines = a.dump_lines();
        assert!(lines.iter().any(|l| l == "full:x.example #d=19999"));
        assert!(lines.iter().any(|l| l == "full:static.example"));

        let dir = std::env::temp_dir().join(format!("dnsdk-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("list.txt");
        std::fs::write(&path, lines.join("\n")).unwrap();

        let mut b = DomainSet::default();
        load_text_domains(&mut b, &path, 0).unwrap();
        assert!(b.fresh_exact("x.example", 19999));
        assert!(!b.fresh_exact("x.example", 20010), "落盘后日期必须还在");
        assert!(b.fresh_exact("static.example", 99999));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_mosdns_files_get_the_default_day() {
        let dir = std::env::temp_dir().join(format!("dnsdk-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fakeiprule.txt");
        std::fs::write(&path, "full:a.example\nfull:b.example\n").unwrap();
        let mut s = DomainSet::default();
        load_text_domains(&mut s, &path, 500).unwrap();
        assert!(s.fresh_exact("a.example", 500));
        assert!(!s.fresh_exact("a.example", 520));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A hosts line with no address must survive loading as an *empty* entry,
    /// which is what turns into a NODATA answer. Dropping it would silently
    /// turn "silence this name" back into "resolve it upstream".
    #[test]
    fn hosts_name_without_address_means_nodata() {
        let dir = std::env::temp_dir().join(format!("dnsdk-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hosts.txt");
        std::fs::write(&path, "deny.example\nkeep.example 1.2.3.4\n").unwrap();
        let mut m = HashMap::new();
        load_hosts(&mut m, &path).unwrap();
        assert_eq!(m.get("deny.example").map(|v| v.len()), Some(0));
        assert_eq!(m.get("keep.example").map(|v| v.len()), Some(1));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 损坏的 `.srs` 必须被跳过，而不是让 `load_store` 返回 `Err`。
    ///
    /// 这是「配置错 fail-fast、数据错降级运行」这条原则的落地点：一次被截断的
    /// 在线更新、一个 502 页面、一次手抖覆盖，都不该让整机失去解析器 —— 那样
    /// launchd 会反复拉起、反复退出，用户只能进系统手动恢复。少一个规则集是
    /// 可接受的降级，被跳过的文件会记进 `LoadReport::skipped`。
    #[test]
    fn broken_srs_is_skipped_not_fatal() {
        let dir = std::env::temp_dir().join(format!("dnsdk-badsrs-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("srs")).unwrap();
        // 不是合法 srs：没有 SRS 魔数，srs::load 会报错。
        std::fs::write(dir.join("srs/broken.srs"), b"<html>502 Bad Gateway</html>").unwrap();
        std::fs::write(
            dir.join("srs/sets.json"),
            r#"[{"name":"x","type":"geositecn","enabled":true,"files":["srs/broken.srs"]}]"#,
        )
        .unwrap();
        let cfg = crate::config::RulesCfg {
            dir: dir.to_string_lossy().into_owned(),
            srs_config: vec!["srs/sets.json".into()],
            ..Default::default()
        };
        let got = load_store(&cfg);
        assert!(
            got.is_ok(),
            "坏 .srs 不该让整个规则加载失败：{:?}",
            got.err()
        );
        let (_, report) = got.unwrap();
        assert_eq!(report.skipped.len(), 1, "应记录 1 个被跳过的文件");
        assert!(
            report.skipped[0].contains("broken.srs"),
            "跳过记录应包含文件名：{:?}",
            report.skipped
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 声明了却 0 条的强制集合必须被标成降级，并且 `geoip_cn` 要单独置位
    /// （引擎靠这个 bool 决定降级时不学习 Fakeip）。
    #[test]
    fn empty_mandatory_set_is_reported_as_degraded() {
        let dir = std::env::temp_dir().join(format!("dnsdk-degraded-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("srs")).unwrap();
        // 描述符里声明了 geoipcn，但文件根本不存在 —— 不产生错误，只会静默变空。
        std::fs::write(
            dir.join("srs/sets.json"),
            r#"[{"name":"cn","type":"geoipcn","enabled":true,"files":["srs/missing.srs"]}]"#,
        )
        .unwrap();
        let cfg = crate::config::RulesCfg {
            dir: dir.to_string_lossy().into_owned(),
            srs_config: vec!["srs/sets.json".into()],
            ..Default::default()
        };
        let (store, report) = load_store(&cfg).expect("缺文件不该让加载失败");
        assert_eq!(report.degraded, vec!["geoip_cn"], "应报告 geoip_cn 降级");
        assert!(store.geoip_cn_broken, "geoip_cn_broken 必须置位");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 压根没配的集合不算降级：用户自愿不要 geoip_cn 是合法配置。
    #[test]
    fn undeclared_mandatory_set_is_not_degraded() {
        let dir = std::env::temp_dir().join(format!("dnsdk-nodecl-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::config::RulesCfg {
            dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let (store, report) = load_store(&cfg).expect("空配置也要能加载");
        assert!(report.degraded.is_empty(), "没声明就不该报降级");
        assert!(!store.geoip_cn_broken);
        std::fs::remove_dir_all(&dir).ok();
    }
}
