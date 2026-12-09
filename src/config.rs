//! Configuration model (TOML).

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub log: LogCfg,
    #[serde(default)]
    pub api: ApiCfg,
    #[serde(default)]
    pub server: ServerCfg,
    #[serde(default)]
    pub rules: RulesCfg,
    pub upstream: UpstreamsCfg,
    #[serde(default)]
    pub cache: CacheCfg,
    #[serde(default)]
    pub learn: LearnCfg,
    #[serde(default)]
    pub switches: Switches,
}

/// `[learn]` — how long a learned route decision stays trusted.
#[derive(Debug, Clone, Deserialize)]
pub struct LearnCfg {
    /// Days a learned mark stays valid. Once it expires the name is ignored by
    /// the mapper and goes through `Classify` again on its next visit, so a
    /// stale decision (CDN moved, IPv6 added) gets corrected.
    #[serde(default = "d_learn_ttl")]
    pub ttl_days: u32,
}

fn d_learn_ttl() -> u32 {
    7
}

impl Default for LearnCfg {
    fn default() -> Self {
        Self { ttl_days: d_learn_ttl() }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogCfg {
    #[serde(default = "d_level")]
    pub level: String,
    #[serde(default = "d_logfile")]
    pub file: String,
    /// 日志文件超过这个天数就轮转：旧文件改名为 `<file>.1`，重新开一个空文件。
    /// `0` 关闭按时间轮转。
    #[serde(default = "d_rotate_days")]
    pub rotate_days: u32,
    /// 单个日志文件的体积上限（MB）。超过即轮转，用于兜住日志风暴。
    /// `0` 关闭按体积轮转。
    #[serde(default = "d_rotate_mb")]
    pub rotate_mb: u64,
}

impl Default for LogCfg {
    fn default() -> Self {
        Self {
            level: d_level(),
            file: d_logfile(),
            rotate_days: d_rotate_days(),
            rotate_mb: d_rotate_mb(),
        }
    }
}
fn d_level() -> String {
    "info".into()
}
fn d_logfile() -> String {
    "state/dnsdk.log".into()
}
fn d_rotate_days() -> u32 {
    90
}
fn d_rotate_mb() -> u64 {
    32
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiCfg {
    #[serde(default = "d_api")]
    pub listen: String,
}
impl Default for ApiCfg {
    fn default() -> Self {
        Self { listen: d_api() }
    }
}
fn d_api() -> String {
    "127.0.0.1:9099".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerCfg {
    #[serde(default = "d_listen")]
    pub listen: Vec<String>,
    /// Extra listener used by sing-box `domain_resolver` (nodedns).
    #[serde(default = "d_node_listen")]
    pub node_listen: Vec<String>,
    /// Debug listener that skips every rule and always asks the `foreign`
    /// group. Handy for "what would the proxy say about this domain?".
    /// Empty (the default) means the port is not opened at all.
    #[serde(default)]
    pub foreign_listen: Vec<String>,
    /// Same as `foreign_listen`, but asks `foreign_ecs` — the same 8.8.8.8
    /// endpoint with a China ECS prefix. Mirrors the original mosdns `:4444`
    /// (`sub_config/forward_nocn_ecs.yaml`). Empty means not opened.
    #[serde(default)]
    pub foreign_ecs_listen: Vec<String>,
    #[serde(default = "d_tcp_idle")]
    pub tcp_idle_secs: u64,
    #[serde(default = "d_rcvbuf")]
    pub udp_recv_buffer: usize,
    /// Queries allowed in flight per UDP listener. Each one holds at least one
    /// socket (three for a `domestic` race), and a macOS daemon starts with a
    /// 256-file soft limit — an unbounded `spawn` per datagram walks straight
    /// into `Too many open files`.
    #[serde(default = "d_max_inflight")]
    pub max_inflight: usize,
    /// Concurrent TCP client connections per listener.
    #[serde(default = "d_max_conns")]
    pub max_conns: usize,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            listen: d_listen(),
            node_listen: d_node_listen(),
            foreign_listen: Vec::new(),
            foreign_ecs_listen: Vec::new(),
            tcp_idle_secs: d_tcp_idle(),
            udp_recv_buffer: d_rcvbuf(),
            max_inflight: d_max_inflight(),
            max_conns: d_max_conns(),
        }
    }
}
fn d_listen() -> Vec<String> {
    vec![":53".into()]
}
fn d_node_listen() -> Vec<String> {
    vec![":7777".into()]
}
fn d_tcp_idle() -> u64 {
    60
}
fn d_rcvbuf() -> usize {
    1 << 20
}
fn d_max_inflight() -> usize {
    512
}
fn d_max_conns() -> usize {
    256
}

#[derive(Debug, Clone, Deserialize)]
pub struct RulesCfg {
    pub dir: String,
    /// mosdns `srs/*.json` descriptors; when present they are authoritative
    /// (only entries with `enabled: true` are loaded).
    #[serde(default)]
    pub srs_config: Vec<String>,
    #[serde(default)]
    pub srs_geosite_cn: Vec<String>,
    #[serde(default)]
    pub srs_geosite_nocn: Vec<String>,
    #[serde(default)]
    pub srs_geoip_cn: Vec<String>,
    #[serde(default)]
    pub srs_cusnocn: Vec<String>,
    #[serde(default)]
    pub srs_cuscn: Vec<String>,
    #[serde(default)]
    pub txt_whitelist: Vec<String>,
    #[serde(default)]
    pub txt_greylist: Vec<String>,
    #[serde(default)]
    pub txt_blocklist: Vec<String>,
    #[serde(default)]
    pub txt_realiplist: Vec<String>,
    #[serde(default)]
    pub txt_ddnslist: Vec<String>,
    #[serde(default)]
    pub txt_direct_ip: Vec<String>,
    #[serde(default)]
    pub txt_hosts: Vec<String>,
    #[serde(default)]
    pub adguard_dir: String,
    #[serde(default = "d_learn")]
    pub learn_dir: String,
    /// Seed learned lists from the legacy mosdns `gen/` directory (read-only).
    #[serde(default)]
    pub seed_learn_dir: String,
}

impl Default for RulesCfg {
    fn default() -> Self {
        Self {
            dir: String::new(),
            srs_config: vec![],
            srs_geosite_cn: vec![],
            srs_geosite_nocn: vec![],
            srs_geoip_cn: vec![],
            srs_cusnocn: vec![],
            srs_cuscn: vec![],
            txt_whitelist: vec![],
            txt_greylist: vec![],
            txt_blocklist: vec![],
            txt_realiplist: vec![],
            txt_ddnslist: vec![],
            txt_direct_ip: vec![],
            txt_hosts: vec![],
            adguard_dir: String::new(),
            learn_dir: d_learn(),
            seed_learn_dir: String::new(),
        }
    }
}
fn d_learn() -> String {
    "state/gen".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpstreamsCfg {
    pub domestic: GroupCfg,
    pub foreign: GroupCfg,
    #[serde(default)]
    pub foreign_ecs: Option<GroupCfg>,
    pub fakeip: GroupCfg,
    /// JSON file holding UI-edited member lists; overrides `addrs` above when
    /// present. Delete it to fall back to this file.
    #[serde(default = "d_override_file")]
    pub override_file: String,
    /// Fallback upstream for the `:7777` node resolver (unused when node entry = domestic).
    #[serde(default)]
    #[allow(dead_code)]
    pub extra: BTreeMap<String, GroupCfg>,
}

fn d_override_file() -> String {
    "state/upstreams.json".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupCfg {
    #[serde(default = "d_conc")]
    pub concurrent: usize,
    #[serde(default = "d_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub socks5: String,
    #[serde(default)]
    pub ecs: String,
    #[serde(default)]
    pub addrs: Vec<String>,
}
fn d_conc() -> usize {
    1
}
fn d_timeout() -> u64 {
    3000
}

#[derive(Debug, Clone, Deserialize)]
pub struct CacheCfg {
    #[serde(default = "d_cache_size")]
    pub size: usize,
    #[serde(default = "d_lazy")]
    pub lazy_ttl_secs: u64,
    #[serde(default = "d_dump_file")]
    pub dump_file: String,
    #[serde(default = "d_dump_interval")]
    pub dump_interval_secs: u64,
}
impl Default for CacheCfg {
    fn default() -> Self {
        Self {
            size: d_cache_size(),
            lazy_ttl_secs: d_lazy(),
            dump_file: d_dump_file(),
            dump_interval_secs: d_dump_interval(),
        }
    }
}
fn d_cache_size() -> usize {
    100_000
}
fn d_lazy() -> u64 {
    259_200
}
fn d_dump_file() -> String {
    "state/cache.dump".into()
}
fn d_dump_interval() -> u64 {
    36_000
}

/// Runtime switches, mirroring the subset of mosdns `switchN` that is actually used.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct Switches {
    /// switch1: reject empty A/AAAA of memorised lists, block blacklist
    #[serde(default = "d_true")]
    pub block_invalid: bool,
    /// switch3: true = leak mode (compat), false = safe mode
    #[serde(default = "d_true")]
    pub leak_mode: bool,
    /// switch5: block SOA / PTR / HTTPS(65)
    #[serde(default = "d_true")]
    pub block_soa_ptr_https: bool,
    /// switch6: block all AAAA
    #[serde(default)]
    pub block_aaaa: bool,
    /// switch7: AdGuard rules
    #[serde(default = "d_true")]
    pub adguard: bool,
    /// switch8
    #[serde(default)]
    pub prefer_ipv4: bool,
    /// switch10
    #[serde(default)]
    pub prefer_ipv6: bool,
    /// switch13
    #[serde(default = "d_true")]
    pub cache: bool,
    /// write learned domain lists to disk
    #[serde(default = "d_true")]
    pub route_learning: bool,
}

impl Default for Switches {
    fn default() -> Self {
        Self {
            block_invalid: true,
            leak_mode: true,
            block_soa_ptr_https: true,
            block_aaaa: false,
            adguard: true,
            prefer_ipv4: false,
            prefer_ipv6: false,
            cache: true,
            route_learning: true,
        }
    }
}
fn d_true() -> bool {
    true
}

impl Switches {
    pub fn set(&mut self, key: &str, value: bool) -> Result<(), String> {
        match key {
            "block_invalid" => self.block_invalid = value,
            "leak_mode" => self.leak_mode = value,
            "block_soa_ptr_https" => self.block_soa_ptr_https = value,
            "block_aaaa" => self.block_aaaa = value,
            "adguard" => self.adguard = value,
            "prefer_ipv4" => self.prefer_ipv4 = value,
            "prefer_ipv6" => self.prefer_ipv6 = value,
            "cache" => self.cache = value,
            "route_learning" => self.route_learning = value,
            other => return Err(format!("unknown switch: {other}")),
        }
        Ok(())
    }
}

pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("read config {}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("parse config {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config shipped in the repo is what `install.sh` copies to
    /// /Applications/dnsdk/config, so a typo there breaks every fresh install.
    #[test]
    fn shipped_config_parses_and_opens_the_documented_ports() {
        let cfg: Config = toml::from_str(include_str!("../config/config.toml")).unwrap();
        assert_eq!(cfg.server.listen, vec!["127.0.0.1:53", "[::1]:53"]);
        assert_eq!(cfg.server.foreign_listen, vec!["127.0.0.1:3333"]);
        assert_eq!(cfg.server.foreign_ecs_listen, vec!["127.0.0.1:4444"]);
        // The debug group must not point at a socks port that does not exist.
        let ecs = cfg.upstream.foreign_ecs.as_ref().expect("foreign_ecs group");
        assert_eq!(ecs.socks5, "127.0.0.1:7887");
    }
}
