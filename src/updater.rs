//! 规则集定时更新。
//!
//! 面板上的 `auto_update` / `update_interval_hours` 从 mosdns 的 `srs/*.json`
//! 继承而来，但在这之前**没有任何代码读它** —— 开关能点、能存，就是不生效。
//! 这个模块把它接上：每 [`TICK`] 扫一遍描述文件，把「启用 + 开了自动更新 +
//! 已过期」的集合交给 `api::update_one`，全部更新完再 reload 一次。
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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::engine::Engine;

/// 多久扫一次。规则集的粒度是「小时」，扫描只读几个小 json，成本可忽略。
const TICK: Duration = Duration::from_secs(300);
/// 启动后先等一会，别和启动时的规则加载抢 CPU 和代理连接。
const WARMUP: Duration = Duration::from_secs(120);
/// 首次失败的等待时间。
const BACKOFF_BASE: u64 = 30 * 60;
/// 退避上限。到顶之后仍然每小时试一次，不会彻底放弃。
const MAX_BACKOFF: u64 = 6 * 3600;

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
fn offset_secs(s: &str) -> i32 {
    let rest = match s.get(19..) {
        Some(r) => r,
        None => return 0,
    };
    if rest.starts_with('Z') {
        return 0;
    }
    let sign = if rest.starts_with('-') { -1 } else { 1 };
    let h: i32 = rest.get(1..3).and_then(|x| x.parse().ok()).unwrap_or(0);
    let m: i32 = rest.get(4..6).and_then(|x| x.parse().ok()).unwrap_or(0);
    sign * (h * 3600 + m * 60)
}

/// 这个集合该不该现在更新。
///
/// 抽成纯函数是为了能测：`last_updated` 缺失或格式不对时按「从没成功过」处理，
/// 这个行为是定时更新的兜底路径，最容易被改坏。
fn is_due(last_updated: &str, interval_hours: u64, now: i64) -> bool {
    match parse_iso8601(last_updated) {
        Some(t) => now.saturating_sub(t) >= (interval_hours.max(1) * 3600) as i64,
        None => true,
    }
}

/// 从一份描述文件的内容里挑出本轮该更新的名字。
///
/// 和 [`due_sets`] 拆开是为了能测：这里不碰 `Engine`、不碰文件系统，喂一段
/// JSON 就能断言。选择逻辑（四个条件 + 退避）是这功能里最容易写错的部分。
fn due_in(arr: &[serde_json::Value], now: i64, blocked_until: &HashMap<String, i64>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in arr {
        if item.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        if item.get("auto_update").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let name = match item.get("name").and_then(|v| v.as_str()) {
            Some(n) if !n.is_empty() => n,
            _ => continue,
        };
        // 没 URL 就更新不了；面板允许这种条目（纯本地规则集），跳过即可。
        if item.get("url").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            continue;
        }
        if blocked_until.get(name).is_some_and(|t| now < *t) {
            continue;
        }
        let iv = item
            .get("update_interval_hours")
            .and_then(|v| v.as_u64())
            .unwrap_or(24);
        let last = item.get("last_updated").and_then(|v| v.as_str()).unwrap_or("");
        if is_due(last, iv, now) && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// 扫一遍所有描述文件，返回本轮该更新的规则集名字。
///
/// 只读、纯计算，不发网络请求 —— 先把名单算出来，再逐个更新，这样即使中间
/// 某个集合卡住也不会影响「还有哪些该更新」的判断。
///
/// `warned` 是「已经报过读失败的描述文件」：这个函数每 5 分钟跑一次，一个
/// 永久坏掉的文件会刷出 288 条 WARN/天，而它其实只要被看见一次就够了。
fn due_sets(
    engine: &Arc<Engine>,
    blocked_until: &HashMap<String, i64>,
    warned: &mut std::collections::HashSet<String>,
) -> Vec<String> {
    let cfg = &engine.cfg.rules;
    let now = crate::engine::now_secs() as i64;
    let mut out: Vec<String> = Vec::new();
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
        for name in due_in(&arr, now, blocked_until) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// 后台任务主体。由 `main` spawn 一次，跟随进程生命周期。
pub async fn run(engine: Arc<Engine>) {
    tokio::time::sleep(WARMUP).await;
    // name → 下次可重试的时刻。只放内存：重启后立刻重试一次是合理的。
    let mut blocked_until: HashMap<String, i64> = HashMap::new();
    let mut fails: HashMap<String, u32> = HashMap::new();
    // 读不出来的描述文件，只报一次。
    let mut warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let due = due_sets(&engine, &blocked_until, &mut warned);
        if !due.is_empty() {
            crate::log_info!("auto update: {} set(s) due: {}", due.len(), due.join(", "));
        }
        let mut updated = 0usize;
        for name in due {
            match crate::api::update_one(&engine, None, &name).await {
                Ok(n) => {
                    blocked_until.remove(&name);
                    fails.remove(&name);
                    updated += 1;
                    crate::log_info!("auto update: {name} -> {n} rules");
                }
                Err(e) => {
                    let f = fails.entry(name.clone()).or_insert(0);
                    *f += 1;
                    let now = crate::engine::now_secs() as i64;
                    let at = next_attempt(now, *f);
                    blocked_until.insert(name.clone(), at);
                    let wait_min = (at - now).max(0) / 60;
                    crate::log_warn!("auto update: {name} 失败（{e}），{wait_min} 分钟后再试");
                }
            }
        }
        // 只 reload 一次：每更新一个集合就重解析全部 .srs，代价是六倍。
        if updated > 0 {
            match crate::api::reload_rules(&engine).await {
                Ok(_) => {}
                Err(e) => crate::log_error!("auto update: 落地后重载规则失败: {e}"),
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
        assert!(due_in(&arr, stamp + 3600, &none).is_empty());
        // 过了 24 小时：该动。
        assert_eq!(due_in(&arr, stamp + 24 * 3600, &none), vec!["geosite_cn"]);
        // 退避期内：即使过期也不动。
        let blocked = HashMap::from([("geosite_cn".to_string(), stamp + 48 * 3600)]);
        assert!(due_in(&arr, stamp + 24 * 3600, &blocked).is_empty());
        // 退避到期后恢复。
        assert_eq!(
            due_in(&arr, stamp + 49 * 3600, &blocked),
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
        assert_eq!(due_in(std::slice::from_ref(&v), now, &none), vec!["x"]);

        for (k, val) in [("enabled", false), ("auto_update", false)] {
            let mut m = v.clone();
            m[k] = serde_json::json!(val);
            assert!(
                due_in(&[m], now, &none).is_empty(),
                "{k}=false 时不该被选中"
            );
        }
        let mut m = v.clone();
        m["url"] = serde_json::json!("");
        assert!(due_in(&[m], now, &none).is_empty(), "没 URL 不该被选中");
    }
}
