//! 规则集定时更新。
//!
//! 面板上的 `auto_update` / `update_interval_hours` 从 mosdns 的 `srs/*.json`
//! 继承而来，但在这之前**没有任何代码读它** —— 开关能点、能存，就是不生效。
//! 这个模块把它接上：每 [`TICK`] 扫一遍描述文件，把「启用 + 开了自动更新 +
//! 已过期」的集合交给 `api::update_one`，全部更新完再 reload 一次。
//!
//! 两类对象走同一套节拍：`srs/*.json` 里的规则集（标识字段 `name`）和
//! `adguard/config.json` 里的 AdGuard 订阅（标识字段 `id`）。它们的下载、校验、
//! 落盘完全不同，但「该不该更新」「失败怎么退避」是同一件事，所以放在一起。
//!
//! 几条刻意的取舍：
//!
//! - **不在启动时立刻跑。** 启动阶段正在解析全部 `.srs`、建 trie、连上游，
//!   这时再压几条下载过去只会互相拖慢。先等 [`WARMUP`]。
//! - **失败退避。** 代理没起来时每个 tick 都重试会刷满日志、也白费流量。
//!   退避从 [`BACKOFF_BASE`] 起翻倍，封顶 [`MAX_BACKOFF`]。
//! - **失败不写 `last_updated`。** 那个字段的语义是「上次**成功**更新的时间」，
//!   失败还刷新它会让下一轮误判为「已是最新」，等于永久放弃这个集合。
//! - **批量 reload。** 每次 `reload_rules` 都要重新解析全部 `.srs`（25–30ms），
//!   六个集合各 reload 一次就是六倍代价。
//! - **条数骤降就拒收。** 没人盯着的时候，宁可保留旧文件报错，也不把一份被
//!   换掉的残缺清单落上去（见 `api::shrink_guard`）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::api::Origin;
use crate::engine::Engine;

/// 多久扫一次。规则集的粒度是「小时」，扫描只读几个小 json，成本可忽略。
const TICK: Duration = Duration::from_secs(300);
/// 启动后先等一会，别和启动时的规则加载抢 CPU 和代理连接。
const WARMUP: Duration = Duration::from_secs(120);
/// 首次失败的等待时间。
const BACKOFF_BASE: u64 = 30 * 60;
/// 退避上限。到顶之后仍然每小时试一次，不会彻底放弃。
const MAX_BACKOFF: u64 = 6 * 3600;

/// 两类可在线更新的对象。
///
/// 差别只在「在描述文件里叫什么字段」和「用哪个函数更新」，其余逻辑（到期判定、
/// 退避、批量 reload）完全共用 —— 所以用一个枚举区分，而不是抄两遍循环。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Srs,
    Adguard,
}

impl Kind {
    /// 描述文件里标识这条记录的字段名。
    fn field(self) -> &'static str {
        match self {
            Kind::Srs => "name",
            Kind::Adguard => "id",
        }
    }

    /// 退避表的键前缀。两边的值域可能撞车（理论上一个 srs 集合可以叫
    /// `259df415-…`），加前缀就永远不会互相顶掉。
    fn tag(self) -> &'static str {
        match self {
            Kind::Srs => "srs",
            Kind::Adguard => "adguard",
        }
    }
}

/// 失败次数 → 下次可重试的时刻（unix 秒）。
fn next_attempt(now: i64, fails: u32) -> i64 {
    let shift = fails.saturating_sub(1).min(8);
    let wait = (BACKOFF_BASE << shift).min(MAX_BACKOFF);
    now + wait as i64
}

/// 把 `2026-12-12T01:14:04+08:00` 解析成 unix 秒。
///
/// 按 `timegm`（把字段当 UTC 解释）再减掉尾部的时区偏移，所以结果与本机时区
/// 无关 —— 描述文件是 mosdns 时代写的，不保证和本机同一个 zone。
/// 只接受 `now_iso8601()` 写出的那种格式；解析不了就当作「没有时间」，由调用方
/// 按「从没更新过」处理。
fn parse_iso8601(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i32> { s.get(r)?.parse::<i32>().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo - 1;
    tm.tm_mday = d;
    tm.tm_hour = h;
    tm.tm_min = mi;
    tm.tm_sec = se;
    tm.tm_isdst = 0;
    let utc = unsafe { libc::timegm(&mut tm) };
    if utc < 0 {
        return None;
    }
    Some(utc as i64 - offset_secs(s) as i64)
}

/// `+08:00` / `-05:30` / `Z` → 秒。没有时区后缀就当 0。
///
/// **从尾部读，不假设固定位置。** `last_updated` 里不止一种格式：`now_iso8601()`
/// 写的是 `2026-12-12T01:14:04+08:00`，而 mosdns 时代留下的是带纳秒的
/// `2025-12-19T16:32:42.281233973+08:00`。按「第 19 字节起就是时区」读，第 19
/// 字节是 `.`，小数位会被当成小时数：上面那串会被算成 `+28:23`，比真实值早 20
/// 小时；`…15:41:53.50139+08:00` 更狠，算成 `+50:39`，早 42 小时。
///
/// 偏差方向是「解析出的时刻更早」，于是这些条目会被判定为「早就该更新了」——
/// 本来一天一次的会提前一天动，而且每次失败后下一轮又立刻重试。
fn offset_secs(s: &str) -> i32 {
    let b = s.as_bytes();
    if b.last() == Some(&b'Z') {
        return 0;
    }
    // 两种写法：`+08:00`（6 字节）与 `+0800`（5 字节）。冒号在倒数第 3 位就按 6
    // 字节读，否则退到 5 字节 —— 不能一律读 6，`…04+0800` 的最后 6 字节是
    // `4+0800`，首字符不是符号，会被当成「没有时区」。
    let (tail, colon) = if b.len() >= 6 && b[b.len() - 3] == b':' {
        (&b[b.len() - 6..], true)
    } else if b.len() >= 5 {
        (&b[b.len() - 5..], false)
    } else {
        return 0;
    };
    let sign = match tail[0] {
        b'+' => 1,
        b'-' => -1,
        // 没有时区后缀（或尾部根本不是偏移）当 UTC。
        _ => return 0,
    };
    let two = |a: usize| -> Option<i32> {
        let d = &tail[a..a + 2];
        if d.iter().all(u8::is_ascii_digit) {
            Some((d[0] - b'0') as i32 * 10 + (d[1] - b'0') as i32)
        } else {
            None
        }
    };
    // `+08:00` 与 `+0800` 两种写法都认。
    let pair = if colon {
        (two(1), two(4))
    } else {
        (two(1), two(3))
    };
    let (h, m) = match pair {
        (Some(h), Some(m)) => (h, m),
        _ => return 0,
    };
    // 越界就当没写：`+99:99` 会把时间推到几十年外，比「当作 UTC」危险得多。
    if h > 23 || m > 59 {
        return 0;
    }
    sign * (h * 3600 + m * 60)
}

/// 这个集合该不该现在更新。
///
/// 抽成纯函数是为了能测：`last_updated` 缺失或格式不对时按「从没成功过」处理，
/// 这个行为是定时更新的兜底路径，最容易被改坏。
fn is_due(last_updated: &str, interval_hours: u64, now: i64) -> bool {
    // `saturating_mul` + 夹到 i64 上限：`update_interval_hours` 是描述文件里的
    // 裸 u64，手改成 `u64::MAX` 时 `* 3600` 会在 release 下回绕成一个很小的数，
    // 于是「永不到期」变成「每轮都到期」。
    let secs = interval_hours
        .max(1)
        .saturating_mul(3600)
        .min(i64::MAX as u64) as i64;
    match parse_iso8601(last_updated) {
        Some(t) => now.saturating_sub(t) >= secs,
        None => true,
    }
}

/// 从一份描述文件的内容里挑出本轮该更新的记录。
///
/// 和 [`due_all`] 拆开是为了能测：这里不碰 `Engine`、不碰文件系统，喂一段
/// JSON 就能断言。选择逻辑（四个条件 + 退避）是这功能里最容易写错的部分。
///
/// `kind` 只影响两件事：从哪个字段取标识（`name` / `id`）、退避表用哪个前缀。
fn due_in(
    arr: &[serde_json::Value],
    kind: Kind,
    now: i64,
    blocked_until: &HashMap<String, i64>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in arr {
        if item.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        if item.get("auto_update").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let key = match item.get(kind.field()).and_then(|v| v.as_str()) {
            Some(n) if !n.is_empty() => n,
            _ => continue,
        };
        // 没 URL 就更新不了；面板允许这种条目（纯本地规则集），跳过即可。
        if item.get("url").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            continue;
        }
        let bkey = format!("{}:{key}", kind.tag());
        if blocked_until.get(&bkey).is_some_and(|t| now < *t) {
            continue;
        }
        let iv = item
            .get("update_interval_hours")
            .and_then(|v| v.as_u64())
            .unwrap_or(24);
        let last = item.get("last_updated").and_then(|v| v.as_str()).unwrap_or("");
        if is_due(last, iv, now) && !out.iter().any(|n| n == key) {
            out.push(key.to_string());
        }
    }
    out
}

/// 扫一遍所有描述文件，返回本轮该更新的对象。
///
/// 只读、纯计算，不发网络请求 —— 先把名单算出来，再逐个更新，这样即使中间
/// 某个集合卡住也不会影响「还有哪些该更新」的判断。
///
/// `warned` 是「已经报过读失败的描述文件」：这个函数每 5 分钟跑一次，一个
/// 永久坏掉的文件会刷出 288 条 WARN/天，而它其实只要被看见一次就够了。
fn due_all(
    engine: &Arc<Engine>,
    blocked_until: &HashMap<String, i64>,
    warned: &mut std::collections::HashSet<String>,
) -> Vec<(Kind, String)> {
    let cfg = &engine.cfg.rules;
    let now = crate::engine::now_secs() as i64;
    let mut out: Vec<(Kind, String)> = Vec::new();
    for rel in &cfg.srs_config {
        let arr = match crate::api::read_desc(cfg, rel) {
            Ok(a) => a,
            Err(e) => {
                if warned.insert(rel.clone()) {
                    crate::log_warn!("auto update: 读不了 {rel}（后续不再重复）: {e}");
                }
                continue;
            }
        };
        for key in due_in(&arr, Kind::Srs, now, blocked_until) {
            if !out.iter().any(|(_, n)| *n == key) {
                out.push((Kind::Srs, key));
            }
        }
    }
    // `adguard_dir` 为空说明这台机器没启用 AdGuard 规则，别去根目录碰运气。
    if !cfg.adguard_dir.trim().is_empty() {
        match crate::api::read_adguard_desc(cfg) {
            Ok(arr) => {
                for key in due_in(&arr, Kind::Adguard, now, blocked_until) {
                    if !out.iter().any(|(_, n)| *n == key) {
                        out.push((Kind::Adguard, key));
                    }
                }
            }
            Err(e) => {
                let rel = format!("{}/config.json", cfg.adguard_dir);
                if warned.insert(rel.clone()) {
                    crate::log_warn!("auto update: 读不了 {rel}（后续不再重复）: {e}");
                }
            }
        }
    }
    out
}

/// 后台任务主体。由 `main` spawn 一次，跟随进程生命周期。
pub async fn run(engine: Arc<Engine>) {
    tokio::time::sleep(WARMUP).await;
    // "srs:名字" / "adguard:id" → 下次可重试的时刻。只放内存：重启后立刻重试
    // 一次是合理的。
    let mut blocked_until: HashMap<String, i64> = HashMap::new();
    let mut fails: HashMap<String, u32> = HashMap::new();
    // 读不出来的描述文件，只报一次。
    let mut warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 「磁盘上已经是新规则，但内存里还是旧的」。`update_one` 成功时已经写了
    // `last_updated`，下一轮不会再选中这些集合 —— 不靠这个标志重试，两边就要
    // 一直分叉到下一个间隔到期（默认 24 小时）。
    let mut dirty = false;
    let mut reload_fails = 0u32;
    loop {
        let due = due_all(&engine, &blocked_until, &mut warned);
        if !due.is_empty() {
            let names: Vec<String> = due
                .iter()
                .map(|(k, n)| format!("{}:{n}", k.tag()))
                .collect();
            crate::log_info!("auto update: {} set(s) due: {}", due.len(), names.join(", "));
        }
        let mut updated = 0usize;
        for (kind, key) in due {
            let bkey = format!("{}:{key}", kind.tag());
            let r = match kind {
                Kind::Srs => crate::api::update_one(&engine, None, &key, Origin::Auto).await,
                Kind::Adguard => {
                    crate::api::update_adguard_one(&engine, &key, Origin::Auto).await
                }
            };
            match r {
                Ok(n) => {
                    blocked_until.remove(&bkey);
                    fails.remove(&bkey);
                    updated += 1;
                    crate::log_info!("auto update: {}:{key} -> {n} rules", kind.tag());
                }
                Err(e) => {
                    let f = fails.entry(bkey.clone()).or_insert(0);
                    *f += 1;
                    let now = crate::engine::now_secs() as i64;
                    let at = next_attempt(now, *f);
                    blocked_until.insert(bkey, at);
                    let wait_min = (at - now).max(0) / 60;
                    crate::log_warn!(
                        "auto update: {}:{key} 失败（{e}），{wait_min} 分钟后再试",
                        kind.tag()
                    );
                }
            }
        }
        // 只 reload 一次：每更新一个集合就重解析全部 .srs，代价是六倍。
        // `dirty` 也要在这里兜一次：上一轮重载失败的话，这一轮即使没有集合到期
        // 也得重试，否则新文件躺在磁盘上、匹配还在用旧 trie。
        if updated > 0 || dirty {
            match crate::api::reload_rules(&engine).await {
                Ok(_) => {
                    if reload_fails > 0 {
                        crate::log_info!("auto update: 重载规则恢复正常");
                        reload_fails = 0;
                    }
                    dirty = false;
                }
                Err(e) => {
                    dirty = true;
                    reload_fails += 1;
                    // 每 5 分钟一条会刷满日志，重载失败又往往是持续状态（目录
                    // 权限、文件损坏）。第一次必报，之后约每小时提一次。
                    if reload_fails == 1 || reload_fails.is_multiple_of(12) {
                        crate::log_error!(
                            "auto update: 落地后重载规则失败（第 {reload_fails} 次，\
                             每 {} 分钟重试一次）: {e}",
                            TICK.as_secs() / 60
                        );
                    }
                }
            }
        }
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `now_iso8601()` 写出来的格式必须能被自己解析回去（差两秒以内）。
    #[test]
    fn iso8601_roundtrips_through_parser() {
        let s = crate::api::now_iso8601();
        let got = parse_iso8601(&s).unwrap_or_else(|| panic!("解析不了 {s}"));
        let now = crate::engine::now_secs() as i64;
        assert!(
            (now - got).abs() <= 2,
            "{s} 解析成 {got}，与当前 {now} 差太多"
        );
    }

    #[test]
    fn iso8601_rejects_junk() {
        for s in ["", "2026-12-12", "not a date", "2026-13-01T00:00:00+08:00"] {
            assert!(parse_iso8601(s).is_none(), "{s} 不该被解析成功");
        }
    }

    /// 时区后缀要真的生效：同一串本地时间，`+08:00` 比 `Z` 早 8 小时。
    #[test]
    fn offset_changes_the_instant() {
        let a = parse_iso8601("2026-12-12T08:00:00+08:00").unwrap();
        let b = parse_iso8601("2026-12-12T08:00:00Z").unwrap();
        assert_eq!(b - a, 8 * 3600);
    }

    /// 偏移必须从**尾部**读。带小数秒时第 19 字节是 `.`，按固定位置读会把小数
    /// 当成小时数（真实踩过：`…42.281233973+08:00` 被算成 +28:23）。
    #[test]
    fn offset_is_read_from_the_tail_not_a_fixed_column() {
        for s in [
            "2025-12-19T16:32:42.281233973+08:00",
            "2026-11-11T15:41:53.50139+08:00",
            "2026-10-15T07:08:34.086079+08:00",
            "2026-12-12T01:14:04+08:00",
        ] {
            assert_eq!(offset_secs(s), 8 * 3600, "{s} 的偏移应恒为 +8 小时");
        }
        assert_eq!(offset_secs("2026-12-12T01:14:04Z"), 0);
        assert_eq!(offset_secs("2026-12-12T01:14:04"), 0, "无后缀当 UTC");
        assert_eq!(
            offset_secs("2026-12-12T01:14:04-05:30"),
            -(5 * 3600 + 30 * 60)
        );
        assert_eq!(offset_secs("2026-12-12T01:14:04+0800"), 8 * 3600, "无冒号写法");
        // 越界不能把时间推到几十年外 —— 当作 UTC 比当 +99 小时安全。
        assert_eq!(offset_secs("2026-12-12T01:14:04+99:99"), 0);
        assert_eq!(offset_secs("2026-12-12T01:14:04+08:99"), 0);
    }

    /// 拿 mosdns 写下的真实纳秒时间戳钉死。这三条都来自生产描述文件。
    #[test]
    fn parses_the_nanosecond_stamps_mosdns_left_behind() {
        assert_eq!(
            parse_iso8601("2025-12-19T16:32:42.281233973+08:00"),
            Some(1_766_133_162)
        );
        assert_eq!(
            parse_iso8601("2026-11-11T15:41:53.50139+08:00"),
            Some(1_794_382_913)
        );
        assert_eq!(
            parse_iso8601("2026-10-15T07:08:34.086079+08:00"),
            Some(1_792_019_314)
        );
    }

    /// 带小数秒的时间戳必须和「同一时刻的无小数写法」解析成同一个值。
    #[test]
    fn fractional_seconds_do_not_shift_the_instant() {
        let a = parse_iso8601("2025-12-19T16:32:42.281233973+08:00").unwrap();
        let b = parse_iso8601("2025-12-19T16:32:42+08:00").unwrap();
        assert_eq!(a, b, "小数秒只该被丢掉，不该改变时刻");
    }

    /// 间隔字段被手改成天文数字时不能回绕成「每轮都到期」。
    #[test]
    fn absurd_interval_never_wraps_to_always_due() {
        let now = 1_800_000_000i64;
        let stamp = crate::api::iso8601_of(now);
        assert!(!is_due(&stamp, u64::MAX, now), "u64::MAX 小时 = 永不到期");
        assert!(!is_due(&stamp, 1_000_000, now));
    }

    /// 拿描述文件里的真实值钉死：`2026-12-09T01:45:52+08:00` 必须等于
    /// 1796751952（用 Python `datetime.fromisoformat().timestamp()` 算出来的）。
    /// 这条能抓住「timegm 写成了 mktime」这种只在非 UTC 机器上才暴露的错误。
    #[test]
    fn parses_a_real_descriptor_timestamp() {
        assert_eq!(
            parse_iso8601("2026-12-09T01:45:52+08:00"),
            Some(1_796_751_952)
        );
    }

    /// 没写过时间（空串 / 格式不对）要当作「从没成功更新过」—— 这是升级上来的
    /// 老描述文件的兜底路径。
    #[test]
    fn missing_stamp_counts_as_never_updated() {
        let now = 1_800_000_000i64;
        assert!(is_due("", 24, now));
        assert!(is_due("昨天", 24, now));
    }

    /// 刚更新过不该动，过了间隔才该动。
    #[test]
    fn due_window_opens_only_after_the_interval() {
        let now = 1_800_000_000i64;
        let stamp = crate::api::iso8601_of(now);
        assert!(!is_due(&stamp, 24, now), "刚更新过不该再更新");
        assert!(!is_due(&stamp, 24, now + 23 * 3600), "差一小时还不该更新");
        assert!(is_due(&stamp, 24, now + 24 * 3600), "满 24 小时该更新");
    }

    #[test]
    fn backoff_grows_and_caps() {
        let now = 1_000_000i64;
        assert_eq!(next_attempt(now, 1) - now, BACKOFF_BASE as i64);
        assert_eq!(next_attempt(now, 2) - now, (BACKOFF_BASE * 2) as i64);
        assert_eq!(next_attempt(now, 99) - now, MAX_BACKOFF as i64, "退避要封顶");
    }

    /// 用真实描述文件的内容跑一遍选择逻辑。
    ///
    /// 这份 JSON 抄自 `/Applications/dnsdk/data/srs/geositecn.json`，时间戳固定为
    /// 2026-12-12T01:14:04+08:00（= 1797009244）。
    #[test]
    fn picks_the_real_overdue_set_and_skips_the_fresh_one() {
        let arr: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{
                "auto_update": true, "enabled": true, "files": "srs/geosite-cn.srs",
                "last_updated": "2026-12-12T01:14:04+08:00", "name": "geosite_cn",
                "rule_count": 110177, "type": "geositecn", "update_interval_hours": 24,
                "url": "https://example.com/cn.srs"
            }]"#,
        )
        .unwrap();
        let stamp = 1_797_009_244i64; // 2026-12-12T01:14:04+08:00
        let none = HashMap::new();

        // 刚更新完 1 小时：不该动。
        assert!(due_in(&arr, Kind::Srs, stamp + 3600, &none).is_empty());
        // 过了 24 小时：该动。
        assert_eq!(
            due_in(&arr, Kind::Srs, stamp + 24 * 3600, &none),
            vec!["geosite_cn"]
        );
        // 退避期内：即使过期也不动。
        let blocked = HashMap::from([("srs:geosite_cn".to_string(), stamp + 48 * 3600)]);
        assert!(due_in(&arr, Kind::Srs, stamp + 24 * 3600, &blocked).is_empty());
        // 退避到期后恢复。
        assert_eq!(
            due_in(&arr, Kind::Srs, stamp + 49 * 3600, &blocked),
            vec!["geosite_cn"]
        );
    }

    /// 四个条件缺一个就不该选：没启用、没开自动、没 URL。
    #[test]
    fn respects_enabled_auto_and_url() {
        let base = r#"{"name":"x","last_updated":"","url":"u","enabled":true,"auto_update":true}"#;
        let v: serde_json::Value = serde_json::from_str(base).unwrap();
        let none = HashMap::new();
        let now = 1_800_000_000i64;
        assert_eq!(
            due_in(std::slice::from_ref(&v), Kind::Srs, now, &none),
            vec!["x"]
        );

        for (k, val) in [("enabled", false), ("auto_update", false)] {
            let mut m = v.clone();
            m[k] = serde_json::json!(val);
            assert!(
                due_in(&[m], Kind::Srs, now, &none).is_empty(),
                "{k}=false 时不该被选中"
            );
        }
        let mut m = v.clone();
        m["url"] = serde_json::json!("");
        assert!(
            due_in(&[m], Kind::Srs, now, &none).is_empty(),
            "没 URL 不该被选中"
        );
    }

    /// AdGuard 条目的标识字段是 `id`，不是 `name`：本地文件叫 `{id}.rules`，
    /// `update_adguard_one` 也是按 `id` 找条目。用错 kind 会得到 `httpdns`
    /// 这种显示名，后端只会回一句「没有 id 为 httpdns 的规则」。
    ///
    /// JSON 抄自 `data/adguard/config.json` 的第一条，时间戳 2026-10-15T07:08:34+08:00
    /// （= 1791932914）。
    #[test]
    fn adguard_entries_are_keyed_by_id() {
        let arr: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{
                "id": "259df415-c0c9-402d-844e-37eec627e1c7", "name": "httpdns",
                "url": "https://example.com/httpdns.txt", "enabled": true,
                "auto_update": true, "update_interval_hours": 24,
                "rule_count": 95, "last_updated": "2026-10-15T07:08:34+08:00"
            }]"#,
        )
        .unwrap();
        let stamp = 1_791_932_914i64;
        let none = HashMap::new();

        assert_eq!(
            due_in(&arr, Kind::Adguard, stamp + 48 * 3600, &none),
            vec!["259df415-c0c9-402d-844e-37eec627e1c7"],
            "AdGuard 要用 id 当标识"
        );
        assert_eq!(
            due_in(&arr, Kind::Srs, stamp + 48 * 3600, &none),
            vec!["httpdns"],
            "用 name 取到的是显示名，拿它去找文件必然落空"
        );
    }

    /// 两边的退避键带不同前缀，同名的记录不会互相顶掉。
    #[test]
    fn backoff_keys_do_not_collide_across_kinds() {
        let srs: serde_json::Value = serde_json::from_str(
            r#"{"name":"same","url":"u","enabled":true,"auto_update":true,"last_updated":""}"#,
        )
        .unwrap();
        let adg: serde_json::Value = serde_json::from_str(
            r#"{"id":"same","url":"u","enabled":true,"auto_update":true,"last_updated":""}"#,
        )
        .unwrap();
        let now = 1_800_000_000i64;
        let blocked = HashMap::from([("adguard:same".to_string(), now + 3600)]);

        assert_eq!(
            due_in(std::slice::from_ref(&srs), Kind::Srs, now, &blocked),
            vec!["same"],
            "adguard 的退避不该挡住同名的 srs 集合"
        );
        assert!(
            due_in(std::slice::from_ref(&adg), Kind::Adguard, now, &blocked).is_empty(),
            "自己的退避要生效"
        );
    }

    /// 面板传来的 id 会拼进文件名，路径分隔符必须在入口就被挡掉。
    #[test]
    fn rejects_unsafe_adguard_ids() {
        for bad in ["", "../x", "a/b", ".hidden", "a b", &"x".repeat(65)] {
            assert!(
                !crate::api::is_safe_id(bad),
                "{bad:?} 不该被当成合法 id"
            );
        }
        for ok in ["259df415-c0c9-402d-844e-37eec627e1c7", "pcdn1", "a_b-c"] {
            assert!(crate::api::is_safe_id(ok), "{ok} 应该合法");
        }
    }
}
