//! Minimal HTTP/1.1 control API + embedded dashboard (127.0.0.1 only).

use crate::engine::Engine;
use crate::rules;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const LOGS_HTML: &str = include_str!("../assets/logs.html");

/// Ring-buffer depth scanned by `/api/logs` and `/api/domains`. Single source of
/// truth lives next to the ring itself.
const LOG_SCAN_CAP: usize = crate::engine::LOG_CAP;

/// 在线更新规则集时允许的最大响应体。
///
/// 正常最大的 `geosite-cn.srs` 约 44 万字节，128 MB 留足了余量；再往上就不是
/// 规则集了。这个上限挡的是"畸形 URL / 被劫持到无限流"把 root 进程内存吃光。
const MAX_DOWNLOAD: usize = 128 * 1024 * 1024;

pub async fn serve(addr: String, engine: Arc<Engine>) -> Result<(), String> {
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("api bind {addr}: {e}"))?;
    crate::log_info!("api listening on http://{addr}");
    loop {
        match listener.accept().await {
            Ok((sock, _)) => {
                let e = engine.clone();
                tokio::spawn(async move {
                    let _ = handle_conn(sock, e).await;
                });
            }
            Err(e) => crate::log_warn!("api accept: {e}"),
        }
    }
}

async fn handle_conn(mut sock: TcpStream, engine: Arc<Engine>) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = match tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => return Ok(()),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = find_header_end(&buf) {
            break p;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }

    // The only body-carrying endpoint takes a small JSON blob. Without a cap a
    // client can claim `Content-Length: 10GB` and make this task buffer until
    // the process dies — the resolver dies with it.
    const MAX_BODY: usize = 64 * 1024;
    if content_length > MAX_BODY {
        return Ok(());
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        // Same 5 s budget as the header read: a client that opens a socket and
        // then goes quiet must not pin a task forever.
        let n = match tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        body.extend_from_slice(&tmp[..n]);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    let (status, ctype, payload) = route(&method, &path, &query, &body, &engine).await;
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    sock.write_all(header.as_bytes()).await?;
    sock.write_all(&payload).await?;
    sock.flush().await?;
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// One query-string parameter, still percent-encoded.
fn qparam<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        if k == key {
            Some(v)
        } else {
            None
        }
    })
}

/// Minimal `application/x-www-form-urlencoded` decoder (`%XX` and `+`).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hi = (b[i + 1] as char).to_digit(16);
                let lo = (b[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn route(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    engine: &Arc<Engine>,
) -> (&'static str, &'static str, Vec<u8>) {
    let limit = qparam(query, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(200);
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            ("200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes().to_vec())
        }
        ("GET", "/logs") | ("GET", "/logs.html") => {
            ("200 OK", "text/html; charset=utf-8", LOGS_HTML.as_bytes().to_vec())
        }
        ("GET", "/api/stats") => ("200 OK", "application/json", stats_json(engine)),
        ("GET", "/api/logs") => {
            let q = qparam(query, "q").map(percent_decode).unwrap_or_default();
            ("200 OK", "application/json", logs_json(engine, limit, &q))
        }
        ("GET", "/api/top") => ("200 OK", "application/json", top_json(engine, limit)),
        ("GET", "/api/slow") => ("200 OK", "application/json", slow_json(engine, limit)),
        ("GET", "/api/domains") => {
            let kind = qparam(query, "kind").unwrap_or("proxy");
            ("200 OK", "application/json", domains_json(engine, kind, limit))
        }
        ("GET", "/api/cache/list") => {
            ("200 OK", "application/json", cache_list_json(engine, limit))
        }
        ("GET", "/api/rules") => ("200 OK", "application/json", rules_json(engine)),
        ("POST", "/api/rules/reload") => match reload_rules(engine).await {
            Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
            Err(e) => (
                "500 Internal Server Error",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        ("POST", "/api/rules/toggle") => match set_srs_enabled(&engine.cfg.rules, body) {
            Ok(()) => match reload_rules(engine).await {
                Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
                Err(e) => (
                    "500 Internal Server Error",
                    "application/json",
                    json!({"error": e}).to_string().into_bytes(),
                ),
            },
            Err(e) => (
                "400 Bad Request",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        ("POST", "/api/rules/update") => match update_srs_set(engine, body).await {
            Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
            Err(e) => (
                "500 Internal Server Error",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        // Add / edit / delete one rule set. Separate from `/toggle` because it
        // may have to fetch the file before the entry is worth writing.
        ("POST", "/api/rules/set") => match edit_srs_set(engine, body).await {
            Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
            Err(e) => (
                "400 Bad Request",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        // AdGuard 订阅：标识字段是 id 而不是 name，所以单独一个入口。
        ("POST", "/api/adguard") => match adguard_action(engine, body).await {
            Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
            Err(e) => (
                "500 Internal Server Error",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        ("GET", "/api/lists") => {
            let name = qparam(query, "name").unwrap_or("");
            match read_list(&engine.cfg.rules, name) {
                Ok(v) => ("200 OK", "application/json", v.to_string().into_bytes()),
                Err(e) => (
                    "400 Bad Request",
                    "application/json",
                    json!({"error": e}).to_string().into_bytes(),
                ),
            }
        }
        ("PUT", "/api/lists") => {
            let name = qparam(query, "name").unwrap_or("");
            match write_list(&engine.cfg.rules, name, body) {
                Ok(v) => match reload_rules(engine).await {
                    Ok(r) => {
                        let mut o = v;
                        o["reload"] = r;
                        ("200 OK", "application/json", o.to_string().into_bytes())
                    }
                    Err(e) => (
                        "500 Internal Server Error",
                        "application/json",
                        json!({"error": e}).to_string().into_bytes(),
                    ),
                },
                Err(e) => (
                    "400 Bad Request",
                    "application/json",
                    json!({"error": e}).to_string().into_bytes(),
                ),
            }
        }
        ("GET", "/api/switches") => ("200 OK", "application/json", switches_json(engine)),
        ("POST", "/api/switches") => match set_switch(engine, body) {
            Ok(()) => ("200 OK", "application/json", switches_json(engine)),
            Err(e) => ("400 Bad Request", "application/json", json!({"error": e}).to_string().into_bytes()),
        },
        ("POST", "/api/cache/flush") => {
            let n = engine.cache.flush();
            ("200 OK", "application/json", json!({"flushed": n}).to_string().into_bytes())
        }
        ("POST", "/api/cache/save") => {
            let e = engine.clone();
            let p = std::path::PathBuf::from(&engine.cfg.cache.dump_file);
            // Blocking file I/O off the runtime: a 100k-entry dump would
            // otherwise stall DNS for every listener while the panel waits.
            match tokio::task::spawn_blocking(move || e.cache.dump(&p)).await {
                Ok(Ok(n)) => (
                    "200 OK",
                    "application/json",
                    json!({"saved": n}).to_string().into_bytes(),
                ),
                Ok(Err(e)) => (
                    "500 Internal Server Error",
                    "application/json",
                    json!({"error": e}).to_string().into_bytes(),
                ),
                Err(e) => (
                    "500 Internal Server Error",
                    "application/json",
                    json!({"error": format!("dump task: {e}")}).to_string().into_bytes(),
                ),
            }
        }
        ("GET", "/api/upstreams") => ("200 OK", "application/json", upstreams_json(engine)),
        // SOCKS5 / ECS of the foreign groups. Kept in `state/*.txt` rather than
        // `config.toml` so a redeploy (`install.sh` overwrites the config) keeps
        // whatever the operator typed here.
        ("GET", "/api/group-settings") => (
            "200 OK",
            "application/json",
            json!({
                "socks5": engine.socks5(),
                "ecs": engine.ecs(),
                "files": {
                    "socks5": engine.settings_file("socks5").display().to_string(),
                    "ecs": engine.settings_file("ecs").display().to_string(),
                },
            })
            .to_string()
            .into_bytes(),
        ),
        ("POST", "/api/group-settings") => match set_group_settings(engine, body) {
            Ok(()) => (
                "200 OK",
                "application/json",
                json!({"socks5": engine.socks5(), "ecs": engine.ecs()})
                    .to_string()
                    .into_bytes(),
            ),
            Err(e) => (
                "400 Bad Request",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        ("POST", "/api/upstreams") => match edit_upstreams(engine, body) {
            Ok(()) => ("200 OK", "application/json", upstreams_json(engine)),
            Err(e) => (
                "400 Bad Request",
                "application/json",
                json!({"error": e}).to_string().into_bytes(),
            ),
        },
        ("POST", "/api/upstreams/reset") => {
            engine.reset_upstreams_now();
            ("200 OK", "application/json", b"{\"reset\":true}".to_vec())
        }
        // On-demand latency probe. Never scheduled: each call sends one real
        // query per member (three of them pay a cross-border TLS handshake),
        // so it only runs when the operator clicks 「测试延迟」.
        ("POST", "/api/upstreams/probe") => {
            let n = engine.probe_all_upstreams().await;
            crate::log_info!("upstream probe: {n} members answered");
            ("200 OK", "application/json", upstreams_json(engine))
        }
        ("GET", "/api/match") => ("200 OK", "application/json", match_json(engine, query)),
        _ => ("404 Not Found", "application/json", b"{\"error\":\"not found\"}".to_vec()),
    }
}

fn stats_json(engine: &Arc<Engine>) -> Vec<u8> {
    let s = &engine.stats;
    let total = s.total.load(Ordering::Relaxed);
    let up = engine.uptime().as_secs().max(1);
    let lat_n = s.latency_n.load(Ordering::Relaxed).max(1);
    // 降级状态。`sets` 非空表示有强制集合是空的，面板要挂红条：这时
    // 「直连 / 代理」的比例不可信，不能让人看着一张错的饼图去排查网络。
    let (deg_sets, geoip_broken) = {
        let r = engine.rules.load_full();
        (r.degraded.clone(), r.geoip_cn_broken)
    };
    let v = json!({
        "total": total,
        "qps": (total as f64 / up as f64 * 100.0).round() / 100.0,
        "cache_hit": s.cache_hit.load(Ordering::Relaxed),
        "cache_size": engine.cache.len(),
        "blocked": s.blocked.load(Ordering::Relaxed),
        // 「代理」= FakeIP 应答 + 经 socks5 取回真实地址的应答；两者对用户都是"走了代理"。
        "proxy": s.fakeip.load(Ordering::Relaxed) + s.realip_proxy.load(Ordering::Relaxed),
        "fakeip": s.fakeip.load(Ordering::Relaxed),
        "realip": s.realip.load(Ordering::Relaxed),
        "realip_proxy": s.realip_proxy.load(Ordering::Relaxed),
        "noanswer": s.noanswer.load(Ordering::Relaxed),
        // 本地空应答（动作 = 记忆无记录）：客户端拿到 NODATA，但什么都没被拦。
        // 以前混在 blocked 里，「屏蔽」虚高十倍以上。
        "local_empty": s.local_empty.load(Ordering::Relaxed),
        "errors": s.errors.load(Ordering::Relaxed),
        "avg_ms": s.latency_ms.load(Ordering::Relaxed) as f64 / lat_n as f64,
        "uptime_secs": up,
        "started_at": engine.started_wall,
        "version": env!("CARGO_PKG_VERSION"),
        "rss_mb": rss_mb(),
        "switches": (*engine.sw.load_full()).clone(),
        "learned": engine.learner.counts(),
        // Per-mark tallies for the routing pie. Only non-zero marks are worth
        // shipping; the dashboard filters again anyway.
        "by_mark": (1u8..=17)
            .map(|m| json!({
                "mark": m,
                "tag": rules::mark_tag(m),
                "count": s.by_mark[m as usize].load(Ordering::Relaxed),
            }))
            .collect::<Vec<_>>(),
        // 降级状态。非空的 `sets` 表示有强制集合是空的。
        "degraded": { "sets": deg_sets, "geoip_cn_broken": geoip_broken },
    });
    v.to_string().into_bytes()
}

/// Peak resident set size of this process, in MiB (`ru_maxrss` is bytes on macOS).
fn rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return 0.0;
    }
    let bytes = if cfg!(target_os = "macos") {
        ru.ru_maxrss as f64
    } else {
        ru.ru_maxrss as f64 * 1024.0
    };
    (bytes / 1_048_576.0 * 10.0).round() / 10.0
}

/// Case-insensitive match of one log row against the search box.
///
/// Domains are the main use case, but matching the rule sets / action /
/// upstream too means "代理", "缓存", "阿里" all work as ad-hoc filters.
/// The answer addresses are included as well: "250.0.27" finds every FakeIP
/// row, which is the quickest way to check whether a domain is being faked.
fn log_matches(
    name: &str,
    tags: &str,
    action: &str,
    upstream: &str,
    answers: &str,
    needle: &str,
) -> bool {
    if needle.is_empty() {
        return true;
    }
    name.to_lowercase().contains(needle)
        || tags.to_lowercase().contains(needle)
        || action.to_lowercase().contains(needle)
        || upstream.to_lowercase().contains(needle)
        || answers.to_lowercase().contains(needle)
}

/// `GET /api/logs?limit=N&q=text` — newest-first slice of the query ring.
///
/// `q` is matched server-side because the ring holds 5000 rows and the page
/// should be able to search all of them, not just the visible window.
fn logs_json(engine: &Arc<Engine>, limit: usize, q: &str) -> Vec<u8> {
    let total = engine.logs.len();
    let needle = q.trim().to_lowercase();
    let mut matched = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for (t, name, qtype, mark, tags, action, upstream, answers, ms) in engine.logs.snapshot(LOG_SCAN_CAP) {
        if !log_matches(&name, &tags, action, &upstream, &answers, &needle) {
            continue;
        }
        matched += 1;
        if rows.len() >= limit {
            continue;
        }
        rows.push(json!({
            "t": t,
            "name": name,
            "qtype": qtype,
            "mark": mark,
            "mark_tag": rules::mark_tag(mark),
            "tag": tags,
            "action": action,
            "upstream": upstream,
            "answers": answers,
            "ms": ms,
        }));
    }
    json!({ "total": total, "matched": matched, "rows": rows }).to_string().into_bytes()
}

/// Bucket an action label into the five card categories. Kept in sync with
/// `actClass()` in `assets/index.html`; the order matters because labels overlap
/// ("代理(真实IP)" is a proxy, "缓存(过期)" is a cache hit).
fn action_kind(action: &str) -> &'static str {
    if action.starts_with("缓存") {
        "cache"
    } else if action.contains("代理") {
        "proxy"
    } else if action.contains("直连") {
        "direct"
    } else if action == "无应答" {
        "noanswer"
    } else if action == "记忆无记录" {
        // 本地空应答：学到了「没有这个类型的记录」，直接回 NODATA。
        // 它不是拦截，别和黑名单/广告一起算进「屏蔽」。
        "empty"
    } else if action.contains("屏蔽") || action.contains("黑名单") {
        "block"
    } else {
        "other"
    }
}

/// `GET /api/slow` — queries at or above `SLOW_MS`, longest first.
fn slow_json(engine: &Arc<Engine>, limit: usize) -> Vec<u8> {
    let rows: Vec<Value> = engine
        .slow
        .rows(limit.min(crate::engine::SLOW_CAP))
        .into_iter()
        .map(|e| {
            json!({
                "t": e.t,
                "name": e.name,
                "qtype": e.qtype,
                "mark": e.mark,
                "mark_tag": rules::mark_tag(e.mark),
                "tag": e.tags,
                "action": e.action,
                "upstream": e.upstream,
                "answers": e.answers,
                "ms": e.ms,
            })
        })
        .collect();
    json!({
        "min_ms": crate::engine::SLOW_MS,
        "kept": engine.slow.len(),
        "rows": rows,
    })
    .to_string()
    .into_bytes()
}

/// `GET /api/domains?kind=proxy|direct|block|noanswer|empty|cache` — domains behind one
/// of the dashboard cards, aggregated over the audit ring.
///
/// The ring holds the most recent `LOG_CAP` queries, so `scanned` can be smaller
/// than the lifetime counter `total`; the page shows both.
fn domains_json(engine: &Arc<Engine>, kind: &str, limit: usize) -> Vec<u8> {
    struct Dom {
        name: String,
        qtype: &'static str,
        count: u64,
        last_t: u64,
        action: &'static str,
        upstream: String,
        answers: String,
    }

    let mut rows: Vec<Dom> = Vec::new();
    let mut idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut scanned = 0u64;
    // Grouped by name **and** qtype: a name blocked as HTTPS for one reason and
    // as A for another has to show up twice, otherwise the 类型 column lies.
    // `rows()` is newest-first, so the first hit for a key carries the latest
    // action / upstream / answer; only the counter needs accumulating.
    for e in engine.logs.rows(LOG_SCAN_CAP) {
        if action_kind(e.action) != kind {
            continue;
        }
        scanned += 1;
        let key = format!("{}\u{1}{}", e.name, e.qtype);
        match idx.get(&key) {
            Some(&i) => rows[i].count += 1,
            None => {
                idx.insert(key, rows.len());
                rows.push(Dom {
                    name: e.name,
                    qtype: e.qtype,
                    count: 1,
                    last_t: e.t,
                    action: e.action,
                    upstream: e.upstream,
                    answers: e.answers,
                });
            }
        }
    }
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| b.last_t.cmp(&a.last_t)));
    rows.truncate(limit);

    let s = &engine.stats;
    let total = match kind {
        "proxy" => s.fakeip.load(Ordering::Relaxed) + s.realip_proxy.load(Ordering::Relaxed),
        "direct" => s.realip.load(Ordering::Relaxed),
        "block" => s.blocked.load(Ordering::Relaxed),
        "noanswer" => s.noanswer.load(Ordering::Relaxed),
        "empty" => s.local_empty.load(Ordering::Relaxed),
        "cache" => s.cache_hit.load(Ordering::Relaxed),
        _ => 0,
    };

    let out: Vec<Value> = rows
        .into_iter()
        .map(|d| {
            json!({
                "name": d.name,
                "qtype": d.qtype,
                "count": d.count,
                "last_t": d.last_t,
                "action": d.action,
                "upstream": d.upstream,
                "answers": d.answers,
            })
        })
        .collect();
    json!({
        "kind": kind,
        "total": total,
        "scanned": scanned,
        "domains": idx.len(),
        "rows": out,
    })
    .to_string()
    .into_bytes()
}

/// `GET /api/cache/list` — what is currently in the cache, newest first.
fn cache_list_json(engine: &Arc<Engine>, limit: usize) -> Vec<u8> {
    let rows: Vec<Value> = engine
        .cache
        .rows(limit.min(1000))
        .into_iter()
        .map(|r| {
            json!({
                "name": r.name,
                "qtype": crate::dnsmsg::qtype_name(hickory_proto::rr::RecordType::from(r.qtype)),
                "ttl": r.ttl_left,
                "stale": r.stale,
                "upstream": r.label,
                "fakeip": r.fakeip,
                "answers": r.answers,
            })
        })
        .collect();
    json!({ "total": engine.cache.len(), "rows": rows }).to_string().into_bytes()
}

fn top_json(engine: &Arc<Engine>, limit: usize) -> Vec<u8> {
    let rows: Vec<Value> = engine
        .top_domains(limit.min(200))
        .into_iter()
        .map(|(name, n)| json!({"name": name, "count": n}))
        .collect();
    Value::Array(rows).to_string().into_bytes()
}

fn rules_json(engine: &Arc<Engine>) -> Vec<u8> {
    let store = engine.rules.load_full();
    let cfg = &engine.cfg.rules;
    let mut entries: Vec<Value> = store
        .stats
        .iter()
        .map(|(k, v)| {
            let mut o = rule_meta(k, cfg);
            o["name"] = json!(k);
            o["count"] = json!(v);
            o
        })
        .collect();
    for (k, v) in engine.learner.counts() {
        entries.push(json!({
            "name": k,
            "count": v,
            "source": "learned",
            "source_label": "自学习",
            "path": "",
            "bytes": 0,
            "mtime": 0,
            "sample": [],
        }));
    }
    json!({
        "rules": entries,
        "srs_sets": srs_sets_json(cfg),
        "adguard_sets": adguard_sets_json(cfg),
        "learned_dir": engine.cfg.rules.learn_dir,
        "mark_tags": (1u8..=17).map(|m| json!({"mark": m, "tag": rules::mark_tag(m)})).collect::<Vec<_>>(),
    })
    .to_string()
    .into_bytes()
}

/// `data/adguard/config.json` 的条目，面板用它渲染「AdGuard 订阅」那一块。
///
/// 读不出来就返回空数组而不是报错：这一块是可选功能，AdGuard 目录不存在时
/// 面板该安静地少一块，不该整页 500。
fn adguard_sets_json(cfg: &crate::config::RulesCfg) -> Value {
    let arr = read_adguard_desc(cfg).unwrap_or_default();
    Value::Array(
        arr.iter()
            .map(|item| {
                json!({
                    "id": item.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    "name": item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    "url": item.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                    "enabled": item.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                    "auto_update": item.get("auto_update").and_then(|v| v.as_bool()).unwrap_or(false),
                    "update_interval_hours": item.get("update_interval_hours").and_then(|v| v.as_u64()).unwrap_or(24),
                    "rule_count": item.get("rule_count").and_then(|v| v.as_u64()).unwrap_or(0),
                    "last_updated": item.get("last_updated").and_then(|v| v.as_str()).unwrap_or(""),
                })
            })
            .collect(),
    )
}

/// One entry per rule set declared in `srs/*.json`.
///
/// The dashboard used to show only the aggregated load stats, which cannot tell
/// a disabled set from an empty one and offers no way to switch a set on/off or
/// refresh it. This is the raw descriptor the UI edits, so `file` + `name`
/// together identify exactly one JSON element to rewrite.
fn srs_sets_json(cfg: &crate::config::RulesCfg) -> Value {
    let dir = std::path::Path::new(&cfg.dir);
    let mut out: Vec<Value> = Vec::new();
    for rel in &cfg.srs_config {
        let path = dir.join(rel);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(arr) = serde_json::from_str::<Vec<Value>>(&text) else { continue };
        for item in arr.iter() {
            out.push(json!({
                "file": rel,
                "name": item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                "type": item.get("type").and_then(|v| v.as_str()).unwrap_or(""),
                "files": item.get("files").cloned().unwrap_or(Value::Null),
                "url": item.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                "enabled": item.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                "auto_update": item.get("auto_update").and_then(|v| v.as_bool()).unwrap_or(false),
                "update_interval_hours": item.get("update_interval_hours").and_then(|v| v.as_u64()).unwrap_or(24),
                "rule_count": item.get("rule_count").and_then(|v| v.as_u64()).unwrap_or(0),
                "last_updated": item.get("last_updated").and_then(|v| v.as_str()).unwrap_or(""),
            }));
        }
    }
    Value::Array(out)
}

/// Reload every rule set and drop the cache. Shared by `/reload`, `/toggle`
/// and `/update` so all three report identical numbers.
/// 把一段纯 CPU / 文件 IO 的工作挪到 blocking 线程池。
///
/// 规则集解析（`.srs` 解压 + 建 trie）完全是同步的：单个 `geosite-cn.srs`
/// 44 万字节就要 25–30ms。直接放在 async task 里跑会占住一个 worker，这段时间
/// 所有 DNS 查询都排队 —— 而"重载规则"恰恰是用户最可能在看面板、同时在刷网页的时刻。
async fn blocking<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("blocking task failed: {e}"))?
}

pub(crate) async fn reload_rules(engine: &Arc<Engine>) -> Result<Value, String> {
    let cfg = engine.cfg.rules.clone();
    let (store, report) = blocking(move || rules::load_store(&cfg)).await?;
    let n = store.stats.len();
    engine.rules.store(Arc::new(store));
    // Answers already in the cache were produced by the old rules; without this
    // an edited list keeps being ignored for the remaining TTL plus the whole
    // lazy window.
    let flushed = engine.cache.flush();
    crate::log_info!(
        "rules reloaded: {n} sets in {}ms, {flushed} cache entries dropped",
        report.elapsed_ms
    );
    if !report.degraded.is_empty() {
        crate::log_error!(
            "reload 后仍处于降级状态，空集合: {}",
            report.degraded.join(", ")
        );
    }
    Ok(json!({"reloaded": n, "elapsed_ms": report.elapsed_ms, "flushed": flushed,
              "degraded": report.degraded}))
}

/// 把请求里的 `file` 收敛到 `srs_config` 声明过的那个相对路径上。
///
/// 这些接口会**写回**描述文件，而 `file` 是客户端给的：直接 `join` 等于允许
/// 把 `../config.toml`、`srs/../config.toml` 当成描述文件读一遍再写一遍。只
/// 接受配置里列出的原文（面板回传的就是这个值），多一个字都不认。
fn desc_rel(cfg: &crate::config::RulesCfg, file: &str) -> Result<String, String> {
    let f = file.trim();
    if f.is_empty() {
        return Err("file 不能为空".into());
    }
    if cfg.srs_config.iter().any(|r| r == f) {
        return Ok(f.to_string());
    }
    Err(format!("{f} 不是 config.toml 的 srs_config 里声明的描述文件，拒绝读写"))
}

/// `POST /api/rules/toggle` — `{file, name, enabled}`.
///
/// Rewrites one element of the `srs/*.json` descriptor. The descriptor is the
/// authority at boot (`only enabled:true is loaded`), so flipping the flag here
/// survives a restart exactly like the original mosdns panel.
fn set_srs_enabled(cfg: &crate::config::RulesCfg, body: &[u8]) -> Result<(), String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let file = v.get("file").and_then(|x| x.as_str()).ok_or("缺少 file")?;
    let file = desc_rel(cfg, file)?;
    let name = v.get("name").and_then(|x| x.as_str()).ok_or("缺少 name")?;
    let enabled = v.get("enabled").and_then(|x| x.as_bool()).ok_or("缺少 enabled")?;
    let path = std::path::Path::new(&cfg.dir).join(&file);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read {file}: {e}"))?;
    let mut arr: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("parse {file}: {e}"))?;
    let mut hit = false;
    for item in &mut arr {
        if item.get("name").and_then(|x| x.as_str()) == Some(name) {
            item["enabled"] = json!(enabled);
            hit = true;
        }
    }
    if !hit {
        return Err(format!("{file} 中没有名为 {name} 的规则集"));
    }
    write_json_pretty(&path, &arr)
}

/// Write `arr` as 2-space pretty JSON through a temp file + rename, so a crash
/// mid-write cannot leave a truncated descriptor that the next boot rejects.
fn write_json_pretty(path: &std::path::Path, arr: &[Value]) -> Result<(), String> {
    let mut s = serde_json::to_string_pretty(arr).map_err(|e| e.to_string())?;
    s.push('\n');
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, s.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    // rename 之后是新 inode，权限来自 umask；改回 0644 见 relax_data_perm 的说明。
    relax_data_perm(path);
    Ok(())
}

/// 这次更新是谁发起的。只影响一件事：自动更新会拒绝「条数骤降」的清单。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    /// 定时任务。没人在电脑前看着，宁可保留旧文件、报错让人来看。
    Auto,
    /// 面板上点「更新」。人已经做了决定，缩水也是他要的。
    Manual,
}

/// 旧条数少于这个值时不做体量检查：小清单本来就会合法地上下浮动几条。
const SHRINK_MIN_OLD: u64 = 20;

/// 自动更新的体量兜底：新清单条数不到旧的一半就拒收。
///
/// 为什么只拦自动路径：手动点「更新」是人在电脑前做的决定（常见情形就是上游
/// 换成了一份精简清单），拦下来只会碍事。
///
/// 代价说清楚：上游**合法地**把清单缩掉一半以上时，自动更新会一直拒收，
/// `last_updated` 也不再前进，面板上能看到失败原因；手动点一次「更新」即放行。
/// 这个取舍是有意的 —— 静默换成一份残缺清单，比一直报错难发现得多。
fn shrink_guard(origin: Origin, old: u64, new: usize) -> Result<(), String> {
    if origin != Origin::Auto || old < SHRINK_MIN_OLD {
        return Ok(());
    }
    if (new as u64).saturating_mul(2) >= old {
        return Ok(());
    }
    Err(format!(
        "新清单只有 {new} 条，上次是 {old} 条（不到一半），已保留原文件。\
         若确认上游确实换成了精简清单，在面板上手动点一次「更新」即可放行"
    ))
}

/// `POST /api/rules/update` — `{file, name}`: download the set's `url` over the
/// configured socks5, overwrite its local file, refresh `rule_count` /
/// `last_updated`, then reload.
async fn update_srs_set(engine: &Arc<Engine>, body: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let name = v.get("name").and_then(|x| x.as_str()).ok_or("缺少 name")?;
    let file = v.get("file").and_then(|x| x.as_str());
    let count = update_one(engine, file, name, Origin::Manual).await?;
    let report = reload_rules(engine).await?;
    Ok(json!({"updated": name, "rule_count": count, "reload": report}))
}

/// 找到 `name` 所在的描述文件并返回 `(路径, 解析后的数组, 下标)`。
///
/// `file_hint` 是面板传来的文件名，正常情况下直接用；但定时更新只拿得到
/// 规则集名字，所以留了一条「扫 `srs_config` 找」的后路。
fn locate_set(
    cfg: &crate::config::RulesCfg,
    file_hint: Option<&str>,
    name: &str,
) -> Result<(std::path::PathBuf, Vec<Value>, usize), String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(f) = file_hint {
        candidates.push(f.to_string());
    }
    for rel in &cfg.srs_config {
        if !candidates.iter().any(|c| c == rel) {
            candidates.push(rel.clone());
        }
    }
    let mut first_err: Option<String> = None;
    for rel in &candidates {
        match read_desc(cfg, rel) {
            Ok(arr) => {
                if let Some(idx) = arr
                    .iter()
                    .position(|x| x.get("name").and_then(|v| v.as_str()) == Some(name))
                {
                    let path = std::path::Path::new(&cfg.dir).join(rel);
                    return Ok((path, arr, idx));
                }
            }
            Err(e) => {
                // 描述文件本身坏了：记下第一条错误，但继续找别的文件。
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| format!("没有名为 {name} 的规则集")))
}

/// 下载并落地一个规则集，**不 reload**。
///
/// 抽出来是因为定时更新要批量做：先全部更新完，再统一 reload 一次，
/// 否则每更新一个集合就要重新解析全部 `.srs`（每次 25–30ms）。
/// 成功后才写 `last_updated` —— 失败时保持旧值，下一轮还会重试。
pub(crate) async fn update_one(
    engine: &Arc<Engine>,
    file_hint: Option<&str>,
    name: &str,
    origin: Origin,
) -> Result<usize, String> {
    let cfg = &engine.cfg.rules;
    let (path, mut arr, idx) = locate_set(cfg, file_hint, name)?;
    let url = arr[idx].get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if url.is_empty() {
        return Err("该规则集没有 URL，无法在线更新".into());
    }
    let old = arr[idx].get("rule_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let files: Vec<String> = match arr[idx].get("files") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect(),
        _ => Vec::new(),
    };
    if files.is_empty() {
        return Err("该规则集没有本地文件路径".into());
    }
    // Use the *live* socks5, not the `config.toml` baseline: if the operator
    // changed the proxy port in the panel, rule downloads must follow it or the
    // update button silently stops working.
    let socks5 = engine.socks5();
    let bytes = download(&url, &socks5).await?;
    let dir = std::path::Path::new(&cfg.dir);
    // 一次更新里可能有多个 files：全部校验通过才统一覆盖，避免半新半旧。
    // 校验要对每个文件跑一次完整 `srs::load`，属于纯 CPU + 文件 IO，挪出 worker。
    // `bytes` / `files` 后面不再用到，直接 move 进闭包，不 clone（一份 .srs 几 MB）。
    let count = {
        let dir = dir.to_path_buf();
        blocking(move || {
            install_downloaded_all(&dir, &files, &bytes, |n| shrink_guard(origin, old, n))
        })
        .await?
    };
    arr[idx]["rule_count"] = json!(count);
    arr[idx]["last_updated"] = json!(now_iso8601());
    write_json_pretty(&path, &arr)?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// AdGuard 订阅（data/adguard/config.json + {id}.rules）
//
// 和 srs 是两套完全不同的描述文件：这里用 `id`（uuid）标识条目，本地文件
// 固定叫 `{id}.rules`，内容是纯文本 AdGuard 语法而不是压缩过的 `.srs`。
// 定时更新要同时照顾两边，所以更新逻辑单独一份。
// ---------------------------------------------------------------------------

/// `data/adguard/config.json` 的完整路径。
///
/// `adguard_dir` 为空时返回 `None`：空串 join 出来是规则根目录，去那里找
/// `config.json` 会误读别的文件（`rules.rs` 里 `dir.join("")` 就是这个坑）。
fn adguard_cfg_path(cfg: &crate::config::RulesCfg) -> Option<std::path::PathBuf> {
    if cfg.adguard_dir.trim().is_empty() {
        return None;
    }
    Some(
        std::path::Path::new(&cfg.dir)
            .join(&cfg.adguard_dir)
            .join("config.json"),
    )
}

/// 读 AdGuard 描述文件。定时更新要拿它算「哪些到期」，所以开放到 crate 内。
pub(crate) fn read_adguard_desc(cfg: &crate::config::RulesCfg) -> Result<Vec<Value>, String> {
    let p = adguard_cfg_path(cfg).ok_or("未配置 adguard_dir")?;
    let text = std::fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", p.display()))
}

/// id 会被拼进文件名，先排掉路径分隔符和 `..`。
///
/// 正常路径上 id 必须先在上游描述文件里存在才会走到这里，所以这是纵深防御：
/// 万一描述文件被改坏成 `../../etc/passwd`，也不至于写穿目录。
pub(crate) fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 把下载到的 AdGuard 规则写到 `{dir}/{id}.rules`，**校验通过才覆盖**。
///
/// 与 `stage_downloaded` 分开：那边按「非空行数」校验，对 AdGuard 语法太宽松
/// （一整份全是 `@@||` 例外规则也是「有内容」），这里用真正的解析器计数。
fn install_adguard_rules(dir: &std::path::Path, id: &str, bytes: &[u8]) -> Result<Staged, String> {
    if bytes.is_empty() {
        return Err("下载内容为空，已保留原文件".into());
    }
    if looks_like_html(bytes) {
        return Err("下载内容看起来是 HTML 错误页，已保留原文件".into());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| format!("下载的规则不是有效 UTF-8 文本（已保留原文件）: {e}"))?;
    let count = crate::rules::count_adguard_rules(text);
    if count == 0 {
        return Err(adguard_zero_reason(text));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    relax_data_dir(dir);
    let dst = dir.join(format!("{id}.rules"));
    let tmp = tmp_path(&dst);
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    Ok(Staged { tmp, dst, count })
}

/// 一条规则都解析不出来时，尽量说清「为什么」。
///
/// 最常见的两种错法，光说「没有一条能解析」会让人以为是网络问题：
///
/// - 把 **mosdns 格式**的清单（`domain:xxx` / `full:xxx`）填进 URL。AdGuard
///   解析器只认 `||domain^`、`/正则/` 和裸域名，`domain:` 这种前缀一行都收不进去。
/// - 整份都是 `@@||` 例外规则。这个解析器只建黑名单，没有「减去」的概念。
fn adguard_zero_reason(text: &str) -> String {
    let (mut mosdns, mut except, mut other) = (0usize, 0usize, 0usize);
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('!') || l.starts_with('#') {
            continue;
        }
        if l.starts_with("@@") {
            except += 1;
        } else if ["domain:", "full:", "keyword:", "regexp:"]
            .iter()
            .any(|p| l.starts_with(p))
        {
            mosdns += 1;
        } else {
            other += 1;
        }
    }
    if mosdns > 0 && mosdns >= other {
        format!(
            "下载的是 mosdns 规则格式（{mosdns} 行 domain:/full: 之类），\
             AdGuard 解析器只认 ||domain^、/正则/ 和裸域名，一条都收不进去。已保留原文件"
        )
    } else if except > 0 && other == 0 {
        format!(
            "下载的内容全是 @@ 例外规则（{except} 行），这里只建黑名单、没有「减去」的语义，\
             一条都用不上。已保留原文件"
        )
    } else {
        "下载的规则里没有一条能解析（已保留原文件）".into()
    }
}

/// 下载并落地一条 AdGuard 订阅，**不 reload**。
///
/// 成功才写 `last_updated`，与 `update_one` 同一套语义：失败保持旧值，下一轮
/// 定时更新还会重试。
pub(crate) async fn update_adguard_one(
    engine: &Arc<Engine>,
    id: &str,
    origin: Origin,
) -> Result<usize, String> {
    if !is_safe_id(id) {
        return Err(format!("非法的规则 id: {id}"));
    }
    let cfg = &engine.cfg.rules;
    let path = adguard_cfg_path(cfg).ok_or("未配置 adguard_dir，无法更新 AdGuard 规则")?;
    let mut arr = read_adguard_desc(cfg)?;
    let idx = arr
        .iter()
        .position(|x| x.get("id").and_then(|v| v.as_str()) == Some(id))
        .ok_or_else(|| format!("没有 id 为 {id} 的 AdGuard 规则"))?;
    let old = arr[idx].get("rule_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let url = arr[idx]
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if url.is_empty() {
        return Err("该 AdGuard 规则没有 URL，无法在线更新".into());
    }
    let socks5 = engine.socks5();
    let bytes = download(&url, &socks5).await?;
    let dir = path.parent().map(|p| p.to_path_buf()).ok_or("adguard 目录路径异常")?;
    // 解析一整份规则是纯 CPU 活（大清单上万行），挪出 async worker。
    let staged = {
        let dir = dir.clone();
        let id = id.to_string();
        blocking(move || install_adguard_rules(&dir, &id, &bytes)).await?
    };
    // 体量兜底要放在 commit 之前：拒收时原文件一个字节都不该动。
    if let Err(e) = shrink_guard(origin, old, staged.count) {
        staged.discard();
        return Err(e);
    }
    let count = staged.commit()?;
    arr[idx]["rule_count"] = json!(count);
    arr[idx]["last_updated"] = json!(now_iso8601());
    write_json_pretty(&path, &arr)?;
    Ok(count)
}

/// `POST /api/adguard` — `{op:"update", id}` 或 `{op:"set", id, enabled?, auto_update?,
/// update_interval_hours?}`。
///
/// 和 `/api/rules/toggle` 分开，是因为 AdGuard 条目的标识字段是 `id` 而不是
/// `name`，混在一个接口里要靠猜字段判断类型，错一次就写坏描述文件。
async fn adguard_action(engine: &Arc<Engine>, body: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("update");
    let id = v.get("id").and_then(|x| x.as_str()).ok_or("缺少 id")?;
    match op {
        "update" => {
            let count = update_adguard_one(engine, id, Origin::Manual).await?;
            let report = reload_rules(engine).await?;
            Ok(json!({"id": id, "rule_count": count, "reload": report}))
        }
        "set" => {
            // 只有 `enabled` 会改变匹配结果，才值得重载（重载会清空整个 DNS
            // 缓存）。改间隔只是写个数字，没必要让所有人的缓存重来一遍。
            let touched_enabled = v.get("enabled").and_then(|x| x.as_bool()).is_some();
            set_adguard_flags(&engine.cfg.rules, id, &v)?;
            if touched_enabled {
                let report = reload_rules(engine).await?;
                Ok(json!({"id": id, "reload": report}))
            } else {
                Ok(json!({"id": id}))
            }
        }
        other => Err(format!("未知操作: {other}")),
    }
}

/// 改写一条 AdGuard 条目的名称 / URL / 开关 / 自动更新 / 间隔，其余字段原样保留。
///
/// `id` 不在可改范围内：它同时是本地文件名（`{id}.rules`），改它等于把已有文件
/// 丢在半路。要「换一个规则源」就改 `url`，别新建 id。
fn set_adguard_flags(cfg: &crate::config::RulesCfg, id: &str, v: &Value) -> Result<(), String> {
    let path = adguard_cfg_path(cfg).ok_or("未配置 adguard_dir")?;
    let mut arr = read_adguard_desc(cfg)?;
    let mut hit = false;
    for item in &mut arr {
        if item.get("id").and_then(|x| x.as_str()) != Some(id) {
            continue;
        }
        hit = true;
        // 名称与 URL 是编辑表单能改的字段。`id` 永远不动 —— 它同时是本地
        // 文件名（`{id}.rules`），改它等于把已有文件丢在半路。
        if let Some(n) = v.get("name").and_then(|x| x.as_str()) {
            let n = n.trim();
            if n.is_empty() {
                return Err("名称不能为空".into());
            }
            item["name"] = json!(n);
        }
        if let Some(u) = v.get("url").and_then(|x| x.as_str()) {
            let u = u.trim();
            // 空 = 只用本地文件（面板允许）。非空必须是 http(s)：
            // 这里只做粗筛，真正的可达性由「更新」时那次下载回答。
            if !u.is_empty() && !(u.starts_with("https://") || u.starts_with("http://")) {
                return Err(format!("URL 只支持 http(s)：{u}"));
            }
            item["url"] = json!(u);
        }
        for k in ["enabled", "auto_update"] {
            if let Some(b) = v.get(k).and_then(|x| x.as_bool()) {
                item[k] = json!(b);
            }
        }
        if let Some(n) = v.get("update_interval_hours").and_then(|x| x.as_u64()) {
            item["update_interval_hours"] = json!(n.clamp(1, 720));
        }
    }
    if !hit {
        return Err(format!("没有 id 为 {id} 的 AdGuard 规则"));
    }
    write_json_pretty(&path, &arr)
}

/// Type key → panel label → the descriptor file shipped for it.
///
/// The key is what `rules.rs` matches on; the label is what the edit form shows.
/// "订阅直连 / 订阅代理" is the distinction the operator actually thinks in, so it
/// leads the label instead of the raw `cuscn` / `cusnocn`.
const SRS_TYPES: &[(&str, &str, &str)] = &[
    ("geositecn", "中国域名 → 直连", "srs/geositecn.json"),
    ("geositenocn", "非中国域名 → 代理", "srs/geositenocn.json"),
    ("geoipcn", "中国 IP → 直连", "srs/geoipcn.json"),
    ("cuscn", "订阅直连", "srs/cuscn.json"),
    ("cusnocn", "订阅代理", "srs/cusnocn.json"),
];

/// The three the split cannot work without: `geosite_cn` says "this is a Chinese
/// domain", `geosite_nocn` the opposite, `geoip_cn` decides whether an answer may
/// be served directly. Removing the last one of these turns every unknown answer
/// into "cannot classify", which in leak mode means it never reaches a proxy.
const SRS_MANDATORY: &[&str] = &["geositecn", "geositenocn", "geoipcn"];

fn srs_default_file(ty: &str) -> Option<&'static str> {
    SRS_TYPES.iter().find(|(k, _, _)| *k == ty).map(|(_, _, f)| *f)
}

/// 读一个 `srs/*.json` 描述文件。定时更新也要用，所以开放到 crate 内。
pub(crate) fn read_desc(cfg: &crate::config::RulesCfg, rel: &str) -> Result<Vec<Value>, String> {
    // 单点收口：所有描述文件读取都经过这里，`file_hint` 这种客户端来的路径
    // 也就一并被限制在 `srs_config` 内。
    let rel = desc_rel(cfg, rel)?;
    let path = std::path::Path::new(&cfg.dir).join(&rel);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read {rel}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {rel}: {e}"))
}

/// Every `(descriptor file, entry)` pair across the declared descriptors.
fn all_srs_entries(cfg: &crate::config::RulesCfg) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for rel in &cfg.srs_config {
        if let Ok(arr) = read_desc(cfg, rel) {
            for e in arr {
                out.push((rel.clone(), e));
            }
        }
    }
    out
}

fn count_srs_type(cfg: &crate::config::RulesCfg, ty: &str) -> usize {
    all_srs_entries(cfg)
        .iter()
        .filter(|(_, e)| e.get("type").and_then(|x| x.as_str()) == Some(ty))
        .count()
}

/// Which descriptor file should hold a set of this type.
///
/// Preferred: a declared file that already holds one of this type — that is
/// where `load_store` will look, and where the operator expects it. Falls back to
/// the shipped filename, but only when `config.toml` declares it: an entry
/// written into an undeclared file would show up in the panel and never load.
fn srs_file_for_type(cfg: &crate::config::RulesCfg, ty: &str) -> Result<String, String> {
    for rel in &cfg.srs_config {
        if let Ok(arr) = read_desc(cfg, rel) {
            if arr.iter().any(|e| e.get("type").and_then(|x| x.as_str()) == Some(ty)) {
                return Ok(rel.clone());
            }
        }
    }
    let def = srs_default_file(ty).ok_or_else(|| format!("未知类型: {ty}"))?;
    if cfg.srs_config.iter().any(|r| r == def) {
        return Ok(def.to_string());
    }
    Err(format!("config.toml 的 srs_config 未声明 {def}，写进去不会被加载"))
}

/// `files` is either a string or an array of strings in the mosdns schema.
fn srs_files_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

/// Count the rules in a local file, whichever format it is.
fn count_rules(p: &std::path::Path) -> usize {
    match p.extension().and_then(|e| e.to_str()) {
        Some("srs") => crate::srs::load(p).map(|d| d.rule_count()).unwrap_or(0),
        _ => std::fs::read_to_string(p)
            .map(|t| {
                t.lines()
                    .filter(|l| {
                        let l = l.trim();
                        !l.is_empty() && !l.starts_with('#')
                    })
                    .count()
            })
            .unwrap_or(0),
    }
}

/// The editable shape of one rule set, already validated.
struct SetForm {
    name: String,
    ty: String,
    files: Vec<String>,
    url: String,
    auto_update: bool,
    enabled: bool,
    interval: u64,
}

impl SetForm {
    fn parse(v: &Value) -> Result<Self, String> {
        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() {
            return Err("名称不能为空".into());
        }
        if name.chars().count() > 64 {
            return Err("名称最长 64 个字符".into());
        }
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if srs_default_file(&ty).is_none() {
            let list: Vec<&str> = SRS_TYPES.iter().map(|(k, _, _)| *k).collect();
            return Err(format!("类型必须是 {} 之一", list.join(" / ")));
        }
        let files: Vec<String> = srs_files_string(v.get("files"))
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if files.is_empty() {
            return Err("本地文件路径不能为空".into());
        }
        for f in &files {
            // The path is joined onto `rules.dir`; anything that can climb out of
            // it is a bug or an attack, not a configuration.
            if f.starts_with('/') || f.contains("..") || f.contains('\\') {
                return Err(format!("本地文件路径必须是 data 目录下的相对路径: {f}"));
            }
            // 在线更新会直接覆盖目标文件。限定在 `srs/` 下，避免一次误配
            // （或恶意请求）把手工维护的 `rule/whitelist.txt` 冲掉 ——
            // 那是拦广告和分流的关键名单，丢了不会报错，只会静默走错线路。
            if !f.starts_with("srs/") {
                return Err(format!("本地文件路径必须位于 srs/ 目录下: {f}"));
            }
        }
        let url = v.get("url").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("清单网址必须 http:// 或 https:// 开头".into());
        }
        let interval = v
            .get("update_interval_hours")
            .and_then(|x| x.as_u64())
            .unwrap_or(24);
        if !(1..=720).contains(&interval) {
            return Err("更新间隔要在 1 ~ 720 小时之间".into());
        }
        Ok(Self {
            name,
            ty,
            files,
            url,
            auto_update: v.get("auto_update").and_then(|x| x.as_bool()).unwrap_or(false),
            enabled: v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true),
            interval,
        })
    }
}

/// `POST /api/rules/set` — add / edit / delete one rule set.
///
/// `{op:"add"|"update"|"delete", file?, name?, set:{name,type,files,url,
/// auto_update,update_interval_hours,enabled}}`
///
/// `file` + `name` identify the *original* entry and are required for `update`
/// and `delete`. Everything else comes from `set`, so renaming and retyping are
/// the same operation: remove the old element, insert the new one.
///
/// Adding fetches the URL when the local file is missing. An entry whose file
/// does not exist loads as zero rules, which in the panel is indistinguishable
/// from a broken set — better to fail the save than to leave that behind.
async fn edit_srs_set(engine: &Arc<Engine>, body: &[u8]) -> Result<Value, String> {
    let cfg = &engine.cfg.rules;
    let dir = std::path::Path::new(&cfg.dir);
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("add");
    let orig_file = v.get("file").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let orig_name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();

    if op == "delete" {
        if orig_file.is_empty() || orig_name.is_empty() {
            return Err("缺少 file / name".into());
        }
        let mut arr = read_desc(cfg, &orig_file)?;
        let idx = arr
            .iter()
            .position(|e| e.get("name").and_then(|x| x.as_str()) == Some(orig_name.as_str()))
            .ok_or_else(|| format!("{orig_file} 中没有名为 {orig_name} 的规则集"))?;
        let ty = arr[idx].get("type").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if SRS_MANDATORY.contains(&ty.as_str()) && count_srs_type(cfg, &ty) <= 1 {
            return Err(format!("「{orig_name}」是必需的规则集（{ty}），删掉后分流会失效"));
        }
        arr.remove(idx);
        write_json_pretty(&dir.join(&orig_file), &arr)?;
        let report = reload_rules(engine).await?;
        crate::log_info!("srs deleted: {orig_name} ({orig_file})");
        // The local `.srs` is left on disk on purpose: deleting a 20 MB rule set
        // because someone clicked × is not something a panel should do quietly.
        return Ok(json!({"op": "delete", "name": orig_name, "reload": report}));
    }

    if op != "add" && op != "update" {
        return Err(format!("未知操作: {op}"));
    }
    let form = SetForm::parse(v.get("set").ok_or("缺少 set")?)?;

    // Locate the original element (update only) before any name check, so
    // "rename to itself" is not reported as a duplicate.
    let orig = if op == "update" {
        if orig_file.is_empty() || orig_name.is_empty() {
            return Err("缺少 file / name".into());
        }
        let arr = read_desc(cfg, &orig_file)?;
        let idx = arr
            .iter()
            .position(|e| e.get("name").and_then(|x| x.as_str()) == Some(orig_name.as_str()))
            .ok_or_else(|| format!("{orig_file} 中没有名为 {orig_name} 的规则集"))?;
        let old = arr[idx].clone();
        let old_ty = old.get("type").and_then(|x| x.as_str()).unwrap_or("").to_string();
        // Retyping a mandatory set is the same as deleting it.
        if old_ty != form.ty
            && SRS_MANDATORY.contains(&old_ty.as_str())
            && count_srs_type(cfg, &old_ty) <= 1
        {
            return Err(format!("「{orig_name}」是必需的规则集（{old_ty}），不能改类型"));
        }
        Some((idx, old))
    } else {
        None
    };

    // Names identify a set in the panel (`file` + `name`), so a duplicate
    // anywhere would make the row ambiguous.
    for (f, e) in all_srs_entries(cfg) {
        if e.get("name").and_then(|x| x.as_str()) != Some(form.name.as_str()) {
            continue;
        }
        let is_self = f == orig_file && e.get("name").and_then(|x| x.as_str()) == Some(orig_name.as_str());
        if !is_self {
            return Err(format!("已存在同名规则集「{}」（在 {f}）", form.name));
        }
    }

    let target = srs_file_for_type(cfg, &form.ty)?;

    let mut rule_count = orig
        .as_ref()
        .and_then(|(_, e)| e.get("rule_count"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let mut last_updated = orig
        .as_ref()
        .and_then(|(_, e)| e.get("last_updated"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    // Fetch immediately when a file is missing and a URL is known.
    let missing: Vec<&String> = form.files.iter().filter(|f| !dir.join(f).exists()).collect();
    if !missing.is_empty() {
        if form.url.is_empty() {
            return Err(format!(
                "本地文件 {} 不存在，又没有填清单网址，无法下载",
                missing[0]
            ));
        }
        let socks5 = engine.socks5();
        let bytes = download(&form.url, &socks5).await?;
        // 同 update_srs_set：全部校验通过才统一覆盖，坏内容一律保留原文件。
        // 这是「新建规则集」的首次下载，本地本来就没有可比对的旧文件，所以不做
        // 体量兜底（`|_| Ok(())`）。
        let nbytes = bytes.len();
        {
            let dir = dir.to_path_buf();
            let files = form.files.clone();
            blocking(move || install_downloaded_all(&dir, &files, &bytes, |_| Ok(()))).await?;
        }
        rule_count = form.files.iter().map(|f| count_rules(&dir.join(f))).sum::<usize>() as u64;
        last_updated = now_iso8601();
        crate::log_info!("srs {op}: downloaded {} ({} bytes)", form.url, nbytes);
    } else {
        // Files are already on disk: recount only when the path changed (a new
        // set, or an edit that points elsewhere). Reparsing a 20 MB `.srs` on
        // every rename would be pointless.
        let files_changed = orig
            .as_ref()
            .map(|(_, e)| srs_files_string(e.get("files")) != form.files.join(", "))
            .unwrap_or(true);
        if files_changed {
            rule_count = form.files.iter().map(|f| count_rules(&dir.join(f))).sum::<usize>() as u64;
        }
    }

    let files_value = if form.files.len() == 1 {
        json!(form.files[0])
    } else {
        json!(form.files)
    };
    let entry = json!({
        "name": form.name,
        "type": form.ty,
        "files": files_value,
        "url": form.url,
        "enabled": form.enabled,
        "auto_update": form.auto_update,
        "update_interval_hours": form.interval,
        "rule_count": rule_count,
        "last_updated": last_updated,
    });

    if let Some((idx, _)) = orig.as_ref() {
        if target == orig_file {
            let mut arr = read_desc(cfg, &orig_file)?;
            arr[*idx] = entry;
            write_json_pretty(&dir.join(&orig_file), &arr)?;
        } else {
            // Moving between descriptors: drop it from the old one first, so a
            // failure here leaves the original untouched instead of duplicated.
            let mut old = read_desc(cfg, &orig_file)?;
            old.remove(*idx);
            write_json_pretty(&dir.join(&orig_file), &old)?;
            let mut arr = read_desc(cfg, &target)?;
            arr.push(entry);
            write_json_pretty(&dir.join(&target), &arr)?;
        }
    } else {
        let mut arr = read_desc(cfg, &target)?;
        arr.push(entry);
        write_json_pretty(&dir.join(&target), &arr)?;
    }

    let report = reload_rules(engine).await?;
    crate::log_info!("srs {op}: {} -> {target}", form.name);
    Ok(json!({"op": op, "name": form.name, "file": target, "rule_count": rule_count, "reload": report}))
}

/// Fetch `url`, optionally through the same socks5 the foreign group uses
/// (GitHub raw is unreachable from the mainland without it).
///
/// 响应体上限 [`MAX_DOWNLOAD`]：这里跑在 root 进程里，一个畸形 URL（或者被
/// 劫持到"无限流"的地址）足以把内存吃光。`content_length` 只是先手粗判，
/// 服务端不给长度时靠逐块累计兜住。
async fn download(url: &str, socks5: &str) -> Result<Vec<u8>, String> {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .user_agent(concat!("dnsdk/", env!("CARGO_PKG_VERSION")));
    if !socks5.is_empty() {
        let p = reqwest::Proxy::all(format!("socks5h://{socks5}"))
            .map_err(|e| format!("代理 {socks5}: {e}"))?;
        b = b.proxy(p);
    }
    let c = b.build().map_err(|e| format!("http client: {e}"))?;
    let mut r = c.get(url).send().await.map_err(|e| format!("下载失败: {e}"))?;
    let status = r.status();
    if !status.is_success() {
        return Err(format!("下载失败: HTTP {status}"));
    }
    if let Some(len) = r.content_length() {
        if len as usize > MAX_DOWNLOAD {
            return Err(format!(
                "下载内容过大（{len} 字节，上限 {MAX_DOWNLOAD}），已放弃"
            ));
        }
    }
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| format!("读取响应: {e}"))? {
        if out.len() + chunk.len() > MAX_DOWNLOAD {
            return Err(format!("下载内容超过 {MAX_DOWNLOAD} 字节上限，已放弃"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 一个已经通过校验、但还没覆盖目标文件的下载产物（落在同目录的临时文件里）。
///
/// 分成「校验」和「落盘」两步，是为了让一次更新里的多个 `files` 具备原子性：
/// 全部校验通过才逐个 rename。否则第一个文件已覆盖、第二个失败时，规则集会
/// 处于半新半旧的状态，而面板只会显示一条错误。
struct Staged {
    tmp: std::path::PathBuf,
    dst: std::path::PathBuf,
    count: usize,
}

/// 给目标文件配一个**独一份**的临时路径：`<p>.<pid>-<序号>.new`。
///
/// 早先用的是固定 `<p>.new`，而「手动点更新」和「定时更新」是两条独立的任务
/// 流，同一个集合完全可能被两边同时选中：两次 `fs::write` 落在同一个路径上，
/// 后写的把先写的盖掉，先写完的那个随后 rename，就把「另一半还在写的内容」
/// 搬进了正式路径 —— 校验是在写完以后做的，所以这时校验的是别人写了一半的
/// 文件。加 pid + 进程内自增序号之后，每次调用独占一个名字，各自 rename 各自
/// 的产物。
fn tmp_path(p: &std::path::Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut s = p.as_os_str().to_os_string();
    s.push(format!(".{}-{}.new", std::process::id(), n));
    std::path::PathBuf::from(s)
}

/// 目录里还剩下哪些临时文件。临时名带 pid 与序号，断言具体文件名没有意义，
/// 只能扫一遍目录。
#[cfg(test)]
fn tmp_files_left(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".new") {
                out.push(n);
            }
        }
    }
    out.sort();
    out
}

impl Staged {
    fn commit(self) -> Result<usize, String> {
        std::fs::rename(&self.tmp, &self.dst).map_err(|e| {
            let _ = std::fs::remove_file(&self.tmp);
            format!("rename {}: {e}", self.dst.display())
        })?;
        // 新 inode 的权限来自 umask(077)，改回 0644 见 relax_data_perm。
        relax_data_perm(&self.dst);
        Ok(self.count)
    }

    fn discard(self) {
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// 下载内容像不像一张 HTML 错误页（CDN 502、运营商劫持页、GitHub 404 页面）。
///
/// 只看头 512 字节：真正的清单哪怕带 BOM 或者注释头，也不会在开头写
/// `<!DOCTYPE`。`.srs` 是二进制格式，不走这条判断。
fn looks_like_html(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(512)];
    let low = String::from_utf8_lossy(head).to_ascii_lowercase();
    low.contains("<html") || low.contains("<!doctype")
}

/// 把下载到的内容写到同目录的临时文件（见 [`tmp_path`]）并校验，**不碰原文件**。
///
/// 旧实现是下载完直接 `fs::write(目标)`，随后才去解析、失败只 `unwrap_or(0)`。
/// 于是上游返回 502 页面、CDN 劫持页或半截文件时，好文件被永久覆盖；更糟的是
/// `load_store` 会在下次启动时让进程 `exit(3)`，launchd 反复拉起反复退出，
/// 整机没有解析器。
///
/// 返回的 [`Staged`] 要么 `commit()` 覆盖原文件，要么 `discard()` 丢掉。
fn stage_downloaded(p: &std::path::Path, bytes: &[u8]) -> Result<Staged, String> {
    if bytes.is_empty() {
        return Err("下载内容为空，已保留原文件".into());
    }
    let is_srs = p.extension().and_then(|e| e.to_str()) == Some("srs");
    // 文本清单的粗判：错误页几乎都是 HTML，先花 512 字节排掉。
    if !is_srs && looks_like_html(bytes) {
        return Err("下载内容看起来是 HTML 错误页，已保留原文件".into());
    }
    let tmp = tmp_path(p);
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;

    let count = if is_srs {
        match crate::srs::load(&tmp) {
            Ok(d) => d.rule_count(),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("下载的 .srs 无法解析（已保留原文件）: {e}"));
            }
        }
    } else {
        // 区分「读不出」和「读出来是空的」：前者多半是编码问题，笼统报
        // 「没有有效条目」会把人引向错误方向。
        let text = match std::fs::read_to_string(&tmp) {
            Ok(t) => t,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("下载的清单不是有效 UTF-8 文本（已保留原文件）: {e}"));
            }
        };
        let n = text
            .lines()
            .filter(|l| {
                let l = l.trim();
                !l.is_empty() && !l.starts_with('#')
            })
            .count();
        if n == 0 {
            let _ = std::fs::remove_file(&tmp);
            return Err("下载的清单没有任何有效条目，已保留原文件".into());
        }
        n
    };

    Ok(Staged {
        tmp,
        dst: p.to_path_buf(),
        count,
    })
}

/// 单文件版本：校验通过就立刻覆盖。生产路径统一走 `install_downloaded_all`
/// （多文件要原子），这里只给单元测试用，省得每个用例都写一遍 stage + commit。
#[cfg(test)]
fn install_downloaded(p: &std::path::Path, bytes: &[u8]) -> Result<usize, String> {
    stage_downloaded(p, bytes)?.commit()
}
/// 一次更新里可能有多个 `files`。先把它们**全部**校验到临时文件，再跑一遍
/// `check`（体量兜底），全部通过才逐个 rename —— 任何一步失败都会丢弃全部临时
/// 文件，原文件一个字节不动。
fn install_downloaded_all(
    dir: &std::path::Path,
    files: &[String],
    bytes: &[u8],
    check: impl FnOnce(usize) -> Result<(), String>,
) -> Result<usize, String> {
    let mut staged = Vec::new();
    for rel in files {
        let p = dir.join(rel);
        // 建目录也要走「失败就丢弃已 staged」这条路：早先这里是 `?` 直接返回，
        // 前面几个文件留在磁盘上的临时文件没人清，`data/` 里就会攒下一堆
        // `*.new`。
        let one = (|| -> Result<Staged, String> {
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                relax_data_dir(parent);
            }
            stage_downloaded(&p, bytes)
        })();
        match one {
            Ok(s) => staged.push(s),
            Err(e) => {
                for s in staged {
                    s.discard();
                }
                return Err(e);
            }
        }
    }
    // 全部 staged 之后再跑体量检查：这一步还没 rename，拒收就是「什么都没发生」。
    let staged_total: usize = staged.iter().map(|s| s.count).sum();
    if let Err(e) = check(staged_total) {
        for s in staged {
            s.discard();
        }
        return Err(e);
    }
    // 到这里每个文件都已成功写入同目录的临时文件，rename 只是换名字。同一目录
    // 内 rename 是原子的，且能写临时文件就说明目录可写，所以这一步失败的概率
    // 可以忽略；真失败时前面已 rename 的会留下，但不会出现「半截文件」——要么
    // 是旧内容，要么是完整的新内容。
    let mut total = 0usize;
    for s in staged {
        total += s.commit()?;
    }
    Ok(total)
}

/// Local ISO-8601 with the machine's offset, matching what mosdns wrote.
pub(crate) fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    iso8601_of(secs)
}

/// 把 unix 秒格式化成本机时区的 ISO-8601。
///
/// 拆出来是为了让 `updater` 的测试能造任意时刻的字符串，不用去改系统时间。
pub(crate) fn iso8601_of(secs: i64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let off = tm.tm_gmtoff;
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        sign,
        a / 3600,
        (a % 3600) / 60
    )
}

/// Map a hand-maintained list name to its file. Only names declared in the
/// config are accepted — the API must never become an arbitrary file writer.
fn list_path(cfg: &crate::config::RulesCfg, name: &str) -> Option<std::path::PathBuf> {
    let files = match name {
        "whitelist" => &cfg.txt_whitelist,
        "greylist" => &cfg.txt_greylist,
        "blocklist" => &cfg.txt_blocklist,
        "realiplist" => &cfg.txt_realiplist,
        "ddnslist" => &cfg.txt_ddnslist,
        "direct_ip" => &cfg.txt_direct_ip,
        _ => return None,
    };
    files.first().map(|f| std::path::Path::new(&cfg.dir).join(f))
}

fn count_lines(text: &str) -> usize {
    text.lines()
        .filter(|l| {
            let l = l.trim();
            !l.is_empty() && !l.starts_with('#')
        })
        .count()
}

/// `GET /api/lists?name=whitelist` — raw text for the in-page editor.
fn read_list(cfg: &crate::config::RulesCfg, name: &str) -> Result<Value, String> {
    let p = list_path(cfg, name).ok_or_else(|| format!("未知名单: {name}"))?;
    let text = std::fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
    Ok(json!({
        "name": name,
        "path": p.display().to_string(),
        "text": text,
        "lines": count_lines(&text),
    }))
}

/// `PUT /api/lists?name=whitelist` — body is the new text. A timestamped
/// `.bak` copy is left next to the original so a bad paste can be undone.
/// 把 `data/` 下文件的权限显式设回 `0644`。
///
/// `main` 里的 `umask(0o077)` 是给 `state/` 准备的（缓存、学习列表、日志里有真实
/// 浏览记录），但 umask 是**进程级**的：面板写 `data/` 时新建的 inode 也会变成
/// `0600`。`data/srs/*.json` 和在线更新的 `.srs` 都走「tmp + rename」，必然是新建
/// inode，于是点一次「更新」用户就得 `sudo` 才能 `cat` —— 而这个项目的工作流恰恰
/// 依赖手工查看这些文件。所以写完显式改回来。
///
/// 失败只忽略：权限收不回来不该让一次成功的更新报错。
fn relax_data_perm(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644));
}

/// 同上，但针对目录：`create_dir_all` 建出来的子目录也受 umask 影响，会变成
/// `0700`，于是 `data/srs/sub/` 用户自己都 `ls` 不了。
fn relax_data_dir(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
}

fn write_list(cfg: &crate::config::RulesCfg, name: &str, body: &[u8]) -> Result<Value, String> {
    let p = list_path(cfg, name).ok_or_else(|| format!("未知名单: {name}"))?;
    let text = String::from_utf8(body.to_vec()).map_err(|_| "内容不是合法 UTF-8".to_string())?;
    if p.exists() {
        let stamp = crate::engine::now_secs();
        let bak = p.with_extension(format!("txt.bak.{stamp}"));
        let _ = std::fs::copy(&p, &bak);
    }
    std::fs::write(&p, text.as_bytes()).map_err(|e| format!("write {}: {e}", p.display()))?;
    // 文件已存在时 `fs::write` 只截断、mode 不变；只有新建才受 umask 影响。
    relax_data_perm(&p);
    Ok(json!({"name": name, "lines": count_lines(&text), "path": p.display().to_string()}))
}

fn unix_secs(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where one rule set comes from, how big its backing file is, when it was last
/// written, and a short sample of what is inside.
///
/// The panel used to show a bare count, which cannot tell a hand-maintained
/// whitelist from a 27k-entry `srs` dump. Paths come from the config, never
/// hard-coded, so a relocated data dir keeps working.
fn rule_meta(name: &str, cfg: &crate::config::RulesCfg) -> Value {
    // (source id, label, backing files relative to `rules.dir`, sample it?)
    let (source, label, files, sampled): (&str, &str, Vec<String>, bool) = match name {
        "whitelist" => ("txt", "本地文本", cfg.txt_whitelist.clone(), true),
        "greylist" => ("txt", "本地文本", cfg.txt_greylist.clone(), true),
        "blocklist" => ("txt", "本地文本", cfg.txt_blocklist.clone(), true),
        "realiplist" => ("txt", "本地文本", cfg.txt_realiplist.clone(), true),
        "ddnslist" => ("txt", "本地文本", cfg.txt_ddnslist.clone(), true),
        "direct_ip" => ("txt", "本地文本", cfg.txt_direct_ip.clone(), true),
        "adguard" => ("adguard", "AdGuard", vec![cfg.adguard_dir.clone()], false),
        "geosite_cn" | "geosite_nocn" | "geoip_cn" | "cuscn" | "cusnocn" => {
            ("srs", "订阅集", vec!["srs".to_string()], false)
        }
        _ => ("learned", "自学习", Vec::new(), false),
    };

    let root = std::path::Path::new(&cfg.dir);
    let mut bytes = 0u64;
    let mut mtime = 0u64;
    let mut sample: Vec<String> = Vec::new();
    let mut shown_path = String::new();

    for rel in &files {
        let p = root.join(rel);
        let md = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if shown_path.is_empty() {
            shown_path = rel.clone();
        }
        if md.is_dir() {
            // Directories (`adguard/`, `srs/`) are reported as a whole: the
            // panel only needs "how much and how fresh", not a file breakdown.
            if let Ok(rd) = std::fs::read_dir(&p) {
                for e in rd.flatten() {
                    if let Ok(m) = e.metadata() {
                        bytes += m.len();
                        if let Ok(t) = m.modified() {
                            mtime = mtime.max(unix_secs(t));
                        }
                    }
                }
            }
        } else {
            bytes += md.len();
            if let Ok(t) = md.modified() {
                mtime = mtime.max(unix_secs(t));
            }
            // Small hand-maintained lists only. Reading a 1 MB geosite dump on
            // every 30 s poll would be pointless work.
            if sampled && sample.len() < 20 && md.len() < 256 * 1024 {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    for line in txt.lines() {
                        let l = line.trim();
                        if l.is_empty() || l.starts_with('#') {
                            continue;
                        }
                        if sample.len() >= 20 {
                            break;
                        }
                        sample.push(l.to_string());
                    }
                }
            }
        }
    }

    json!({
        "source": source,
        "source_label": label,
        "path": shown_path,
        "bytes": bytes,
        "mtime": mtime,
        "sample": sample,
    })
}

fn switches_json(engine: &Arc<Engine>) -> Vec<u8> {
    let sw = engine.sw.load_full();
    // Only the switches something actually reads. `prefer_ipv4` / `prefer_ipv6`
    // still exist in the struct so an old config keeps parsing, but no code
    // consults them — publishing them here is how you get "I flipped it and
    // nothing happened" reports from the panel or a third-party script.
    json!({
        "block_invalid": sw.block_invalid,
        "leak_mode": sw.leak_mode,
        "block_soa_ptr_https": sw.block_soa_ptr_https,
        "block_aaaa": sw.block_aaaa,
        "adguard": sw.adguard,
        "cache": sw.cache,
        "route_learning": sw.route_learning,
    })
    .to_string()
    .into_bytes()
}

fn set_switch(engine: &Arc<Engine>, body: &[u8]) -> Result<(), String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let name = v.get("name").and_then(|x| x.as_str()).ok_or("missing name")?;
    let value = v.get("value").and_then(|x| x.as_bool()).ok_or("missing value")?;
    let mut sw = (*engine.sw.load_full()).clone();
    sw.set(name, value)?;
    engine.sw.store(Arc::new(sw));
    // Cached packets were produced under the old policy. `leak_mode` decides
    // which side an unknown name goes to; `block_invalid`, `block_aaaa` and
    // `block_soa_ptr_https` decide whether an answer is suppressed at all;
    // `adguard` changes the marks a name carries. Serving the old packet after
    // the switch flips makes the panel look broken for a full TTL — plus the
    // 3-day lazy window. Everything else (cache, route_learning, prefer_*) does
    // not invalidate an answer that is already stored.
    const POLICY: [&str; 5] = [
        "leak_mode",
        "block_invalid",
        "block_aaaa",
        "block_soa_ptr_https",
        "adguard",
    ];
    if POLICY.contains(&name) {
        let n = engine.cache.flush();
        crate::log_info!("switch {name}={value}, cache flushed ({n} entries)");
    }
    Ok(())
}

fn match_json(engine: &Arc<Engine>, query: &str) -> Vec<u8> {
    let name = qparam(query, "name").map(percent_decode).unwrap_or_default();
    let ins = engine.inspect(&name);
    // A pre-route branch answers before `route_v4` is ever consulted, so the
    // highlighted set has to be that branch's mark, not the route's — a plain
    // blacklisted name would otherwise light up "未命中".
    let mark = match ins.gate {
        Some((m, _)) => m,
        None => crate::engine::driving_mark(ins.marks),
    };
    json!({
        "name": name,
        "marks": ins.marks,
        "tags": ins.tags,
        "route_v4": ins.route,
        "mark": mark,
        "mark_tag": rules::mark_tag(mark),
        "gate": ins.gate.map(|(_, label)| label).unwrap_or(""),
    })
    .to_string()
    .into_bytes()
}

const GROUP_NAMES: [&str; 4] = ["domestic", "foreign", "foreign_ecs", "fakeip"];

fn group_label(name: &str) -> &'static str {
    match name {
        "domestic" => "国内",
        "foreign" => "国外",
        "foreign_ecs" => "国外 ECS",
        "fakeip" => "FakeIP",
        _ => "未知",
    }
}

fn upstreams_json(engine: &Arc<Engine>) -> Vec<u8> {
    let mut members = Vec::new();
    for gname in GROUP_NAMES {
        let Some(g) = engine.group(gname) else { continue };
        for m in &g.members {
            let tries = m.tries.load(Ordering::Relaxed);
            let ok = m.ok.load(Ordering::Relaxed);
            let fail = m.fail.load(Ordering::Relaxed);
            let adopted = m.adopted.load(Ordering::Relaxed);
            let ms = m.total_ms.load(Ordering::Relaxed);
            let probe_us = m.probe_ms.load(Ordering::Relaxed);
            members.push(json!({
                "group": gname,
                "label": group_label(gname),
                "addr": m.target.label(),
                "tries": tries,
                "ok": ok,
                "fail": fail,
                // 0 = never failed. Lets the panel separate "broken now" from
                // "broke once, nine hours ago" — `fail` alone never decays.
                "last_fail": m.last_fail.load(Ordering::Relaxed),
                "adopted": adopted,
                "avg_ms": if ok > 0 { ms as f64 / ok as f64 / 1000.0 } else { 0.0 },
                // 0 = not probed yet; the UI shows "—" instead of "0 ms".
                "probe_ms": if probe_us > 0 { json!(probe_us as f64 / 1000.0) } else { Value::Null },
                "probe_ok": m.probe_ok.load(Ordering::Relaxed),
                "probe_at": m.probe_at.load(Ordering::Relaxed),
            }));
        }
    }
    let overridden = engine
        .up_overrides
        .lock()
        .map(|o| o.groups.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let groups: Vec<Value> = GROUP_NAMES
        .iter()
        .map(|n| {
            json!({
                "name": n,
                "label": group_label(n),
                "concurrent": engine.group(n).map(|g| g.concurrent()).unwrap_or(0),
                "enabled": engine.group(n).is_some(),
                "overridden": overridden.iter().any(|x| x == n),
            })
        })
        .collect();
    json!({
        "members": members,
        "groups": groups,
        "override_file": engine.cfg.upstream.override_file,
        "overridden": !overridden.is_empty(),
    })
    .to_string()
    .into_bytes()
}

/// `POST /api/upstreams` — `{op:"add"|"delete"|"restore", group?, addr?}`.
///
/// Addresses are normalised through `parse_target` before being stored, so the
/// value the UI shows is exactly the value that gets deleted later.
fn edit_upstreams(engine: &Arc<Engine>, body: &[u8]) -> Result<(), String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("add");
    if op == "restore" {
        return engine.clear_overrides();
    }
    let group = v.get("group").and_then(|x| x.as_str()).ok_or("缺少 group")?;
    if !GROUP_NAMES.contains(&group) {
        return Err(format!("未知上游组: {group}"));
    }
    let addr = v.get("addr").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if addr.is_empty() {
        return Err("地址不能为空".into());
    }
    let mut addrs: Vec<String> = engine
        .group(group)
        .map(|g| g.labels())
        .unwrap_or_default();
    match op {
        "add" => {
            let normalized = crate::upstream::parse_target(&addr)
                .map_err(|e| format!("地址格式无法识别: {e}"))?
                .label();
            if addrs.iter().any(|a| a == &normalized) {
                return Err("该地址已存在".into());
            }
            addrs.push(normalized);
        }
        "delete" => {
            let before = addrs.len();
            addrs.retain(|a| a != &addr);
            if addrs.len() == before {
                return Err("未找到该地址".into());
            }
        }
        other => return Err(format!("未知操作: {other}")),
    }
    engine.set_group_addrs(group, addrs)
}

/// `POST /api/group-settings` — `{"socks5":"127.0.0.1:7887","ecs":"240e:0:0:1::1"}`.
///
/// A **missing key keeps the current value**; an empty string clears it. The
/// panel always sends both, but a partial update must not silently wipe the
/// field it did not mention — that is exactly how a script would lose the proxy.
/// Both values are validated before either is applied, so a typo in one box
/// cannot half-apply the other.
fn set_group_settings(engine: &Arc<Engine>, body: &[u8]) -> Result<(), String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let pick = |key: &str, current: String| -> String {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or(current)
    };
    let socks5 = pick("socks5", engine.socks5());
    let ecs = pick("ecs", engine.ecs());
    engine.set_group_settings(&socks5, &ecs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule-set form is the only place a hand-typed path reaches `rules.dir`,
    /// so the guards here are what keeps `../../etc/passwd` out of the loader.
    #[test]
    fn srs_form_rejects_bad_input() {
        let ok = json!({
            "name": "测试集", "type": "cusnocn", "files": "srs/a.srs",
            "url": "https://example.com/a.srs", "auto_update": true,
            "enabled": true, "update_interval_hours": 12
        });
        let f = SetForm::parse(&ok).expect("valid form");
        assert_eq!(f.name, "测试集");
        assert_eq!(f.files, vec!["srs/a.srs".to_string()]);
        assert_eq!(f.interval, 12);
        assert!(f.auto_update && f.enabled);

        let bad = |patch: Value| -> bool {
            let mut v = ok.clone();
            for (k, x) in patch.as_object().unwrap() {
                v[k] = x.clone();
            }
            SetForm::parse(&v).is_err()
        };
        assert!(bad(json!({"name": "  "})));
        assert!(bad(json!({"type": "bogus"})));
        assert!(bad(json!({"files": ""})));
        assert!(bad(json!({"files": "/etc/passwd"})));
        assert!(bad(json!({"files": "srs/../../etc/passwd"})));
        assert!(bad(json!({"files": "srs\\a.srs"})));
        assert!(bad(json!({"url": "ftp://x"})));
        assert!(bad(json!({"update_interval_hours": 0})));
        assert!(bad(json!({"update_interval_hours": 721})));

        // An array of paths is legal in the mosdns schema and must round-trip
        // through the single text box the panel shows.
        let multi = json!({"name": "m", "type": "cusnocn", "files": ["srs/a.srs", "srs/b.srs"]});
        assert_eq!(srs_files_string(multi.get("files")), "srs/a.srs, srs/b.srs");
        let f = SetForm::parse(&multi).expect("array files");
        assert_eq!(f.files.len(), 2);
    }

    #[test]
    fn percent_decode_handles_escapes_and_plus() {
        assert_eq!(percent_decode("bag.itunes.apple.com"), "bag.itunes.apple.com");
        assert_eq!(percent_decode("a%2Eb"), "a.b");
        assert_eq!(percent_decode("%E4%BB%A3%E7%90%86"), "代理");
        assert_eq!(percent_decode("x+y"), "x y");
        // Truncated / invalid escapes must pass through instead of panicking.
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn qparam_reads_only_the_exact_key() {
        let q = "limit=300&q=apple&x=1";
        assert_eq!(qparam(q, "limit"), Some("300"));
        assert_eq!(qparam(q, "q"), Some("apple"));
        assert_eq!(qparam(q, "qq"), None);
        assert_eq!(qparam("", "q"), None);
    }

    #[test]
    fn embedded_pages_are_wired_up() {
        // The log page moved out of the dashboard: it must be embedded, carry its
        // own search box, and the dashboard must link to it.
        assert!(LOGS_HTML.contains("id=\"q\""));
        assert!(LOGS_HTML.contains("/api/logs"));
        assert!(INDEX_HTML.contains("href=\"/logs\""));
        assert!(!INDEX_HTML.contains("id=\"logs\""), "index still renders a log table");
    }

    #[test]
    fn log_match_covers_domain_and_meta_columns() {
        assert!(log_matches("bag.itunes.apple.com", "geosite_cn", "直连", "223.5.5.5", "", ""));
        assert!(log_matches("bag.itunes.apple.com", "", "直连", "", "", "itunes"));
        // Case-insensitive on the host name.
        assert!(log_matches("Bag.iTunes.Apple.com", "", "直连", "", "", "itunes"));
        // Action and rule-set names are searchable too.
        assert!(log_matches("a.com", "", "代理", "", "", "代理"));
        assert!(log_matches("a.com", "geosite_nocn", "直连", "", "", "nocn"));
        assert!(log_matches("a.com", "", "直连", "https://dns.google/dns-query", "", "google"));
        assert!(!log_matches("a.com", "geosite_cn", "直连", "223.5.5.5", "", "itunes"));
    }

    #[test]
    fn log_match_also_covers_answer_addresses() {
        // Typing an address fragment finds every row that returned it — the
        // fastest way to see whether a domain is being FakeIP'd.
        assert!(log_matches("a.com", "", "代理", "", "250.0.27.21", "250.0.27"));
        assert!(log_matches("a.com", "", "代理", "", "250.0.27.21 (+2)", "27.21"));
        assert!(log_matches("a.com", "", "直连", "", "3000:8888:7777::b7", "::b7"));
        // Empty answers must not match arbitrary needles.
        assert!(!log_matches("a.com", "", "无应答", "", "", "250."));
    }
}

#[cfg(test)]
mod kind_tests {
    use super::action_kind;

    #[test]
    fn action_labels_map_to_the_right_card() {
        assert_eq!(action_kind("代理"), "proxy");
        assert_eq!(action_kind("代理(真实IP)"), "proxy");
        assert_eq!(action_kind("直连"), "direct");
        assert_eq!(action_kind("缓存"), "cache");
        assert_eq!(action_kind("缓存(过期)"), "cache");
        assert_eq!(action_kind("屏蔽类型"), "block");
        assert_eq!(action_kind("广告屏蔽"), "block");
        assert_eq!(action_kind("黑名单"), "block");
        assert_eq!(action_kind("记忆无记录"), "empty");
        assert_eq!(action_kind("无应答"), "noanswer");
        assert_eq!(action_kind("上游失败"), "other");
        assert_eq!(action_kind("hosts"), "other");
        // "代理" must win over "直连" only when it is really there — the label
        // "代理(真实IP)" contains neither 直连 nor 缓存, so order is unambiguous.
        assert_eq!(action_kind(""), "other");
    }
}

#[cfg(test)]
mod download_tests {
    use super::{install_downloaded, tmp_files_left, tmp_path};

    /// 同一个目标的两次暂存必须各用各的临时文件。
    ///
    /// 固定 `<p>.new` 时，手动更新与定时更新同时命中一个集合，后写的会盖掉先
    /// 写的，先写完的那次 rename 就把别人写了一半的内容搬进正式路径 —— 而校验
    /// 发生在写完之后，等于校验了一个别人正在写的文件。
    #[test]
    fn concurrent_stages_never_share_a_temp_path() {
        let p = std::path::Path::new("/data/srs/x.srs");
        let a = tmp_path(p);
        let b = tmp_path(p);
        assert_ne!(a, b, "两次调用必须拿到不同的临时路径");
        let name = a.to_string_lossy().into_owned();
        assert!(name.ends_with(".new"), "{name}");
        assert!(
            name.contains(&format!(".{}-", std::process::id())),
            "名字里要带 pid，重启后不会撞到上一轮的残留: {name}"
        );
        // 目标文件名要完整保留在临时名前面，出事时能一眼看出是谁的。
        assert!(name.starts_with("/data/srs/x.srs."), "{name}");
    }

    /// 坏内容绝不能覆盖能用的那份 —— 这是"下次启动 exit(3) → 整机没 DNS"的源头。
    #[test]
    fn install_downloaded_keeps_original_on_bad_content() {
        let dir = std::env::temp_dir().join(format!("dnsdk-dl-txt-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("whitelist.txt");
        let good = "domain:keep.example\n";
        std::fs::write(&p, good).unwrap();

        assert!(install_downloaded(&p, b"").is_err(), "空内容应拒绝");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), good);

        assert!(
            install_downloaded(&p, b"<html><body>502 Bad Gateway</body></html>").is_err(),
            "HTML 错误页应拒绝"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), good);

        assert!(
            install_downloaded(&p, b"# only comments\n\n").is_err(),
            "零有效条目应拒绝"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), good);

        // 合法内容才覆盖，并返回有效行数。
        let n = install_downloaded(&p, b"domain:a.example\ndomain:b.example\n").unwrap();
        assert_eq!(n, 2);
        assert!(std::fs::read_to_string(&p).unwrap().contains("a.example"));
        assert!(
            tmp_files_left(&dir).is_empty(),
            "成功路径不该留下临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 损坏的 `.srs` 同样保留原文件，且清理掉临时文件。
    #[test]
    fn install_downloaded_rejects_broken_srs() {
        let dir = std::env::temp_dir().join(format!("dnsdk-dl-srs-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("geosite-cn.srs");
        std::fs::write(&p, b"ORIGINAL-CONTENT").unwrap();

        let e = install_downloaded(&p, b"<html>502</html>").unwrap_err();
        assert!(e.contains("无法解析"), "错误信息应说明是解析失败: {e}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "ORIGINAL-CONTENT",
            "原文件必须原封不动"
        );
        assert!(
            tmp_files_left(&dir).is_empty(),
            "失败路径应清理临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod adguard_desc_tests {
    use super::{adguard_cfg_path, read_adguard_desc, set_adguard_flags};
    use crate::config::RulesCfg;

    fn cfg_in(dir: &std::path::Path) -> RulesCfg {
        RulesCfg {
            dir: dir.display().to_string(),
            adguard_dir: "adguard".into(),
            ..Default::default()
        }
    }

    /// `adguard_dir` 为空时不能退化成「规则根目录」——那会去读 `data/config.json`，
    /// 也就是把别的文件当成 AdGuard 描述文件。
    #[test]
    fn empty_adguard_dir_resolves_to_nothing() {
        let c = RulesCfg::default();
        assert!(adguard_cfg_path(&c).is_none());
        assert!(read_adguard_desc(&c).is_err());
    }

    /// 改开关只动被点的那一个字段，`url` / `name` / `rule_count` 原样保留；
    /// 间隔要夹在 1–720 之间。
    #[test]
    fn set_flags_touches_only_the_requested_fields() {
        let dir = std::env::temp_dir().join(format!("dnsdk-adgcfg-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("adguard")).unwrap();
        let cfg = cfg_in(&dir);
        let path = dir.join("adguard/config.json");
        let id = "60f0c53b-0000-0000-0000-000000000000";
        std::fs::write(
            &path,
            format!(
                r#"[{{"id":"{id}","name":"pcdn1","url":"https://example.com/p.txt",
                     "enabled":false,"auto_update":false,"update_interval_hours":24,
                     "rule_count":23,"last_updated":"2026-10-15T07:08:34+08:00"}}]"#
            ),
        )
        .unwrap();

        set_adguard_flags(&cfg, id, &serde_json::json!({"auto_update": true}))
            .expect("开自动更新");
        let got = read_adguard_desc(&cfg).unwrap();
        assert_eq!(got[0]["auto_update"], serde_json::json!(true));
        assert_eq!(got[0]["enabled"], serde_json::json!(false), "别的开关不该被碰");
        assert_eq!(got[0]["url"], serde_json::json!("https://example.com/p.txt"));
        assert_eq!(got[0]["last_updated"], serde_json::json!("2026-10-15T07:08:34+08:00"));

        // 间隔越界要夹住，不是原样写进去。
        set_adguard_flags(&cfg, id, &serde_json::json!({"update_interval_hours": 9999}))
            .expect("改间隔");
        assert_eq!(read_adguard_desc(&cfg).unwrap()[0]["update_interval_hours"], serde_json::json!(720));
        set_adguard_flags(&cfg, id, &serde_json::json!({"update_interval_hours": 0}))
            .expect("改间隔");
        assert_eq!(read_adguard_desc(&cfg).unwrap()[0]["update_interval_hours"], serde_json::json!(1));

        // 不存在的 id 要报错，而不是静默写一遍。
        assert!(set_adguard_flags(&cfg, "nope", &serde_json::json!({"enabled": true})).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 编辑表单能改名称与 URL，但 `id` 永远不动（它同时是本地文件名）。
    #[test]
    fn edit_accepts_name_and_url_but_never_id() {
        let dir = std::env::temp_dir().join(format!("dnsdk-adgedit-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("adguard")).unwrap();
        let cfg = cfg_in(&dir);
        let path = dir.join("adguard/config.json");
        let id = "259df415-0000-0000-0000-000000000000";
        std::fs::write(
            &path,
            format!(
                r#"[{{"id":"{id}","name":"httpdns","url":"https://old.example/a.txt",
                     "enabled":true,"auto_update":false,"update_interval_hours":24,
                     "rule_count":95,"last_updated":"2026-10-15T07:08:34+08:00"}}]"#
            ),
        )
        .unwrap();

        set_adguard_flags(
            &cfg,
            id,
            &serde_json::json!({
                "name": " 我的 httpdns ",
                "url": " https://raw.example.com/custom/httpdns.txt ",
                // 想改 id 也不认：字段被忽略，条目 id 保持不变。
                "id": "evil",
            }),
        )
        .expect("改名改 url");
        let got = read_adguard_desc(&cfg).unwrap();
        assert_eq!(got[0]["name"], serde_json::json!("我的 httpdns"), "名称要去首尾空白");
        assert_eq!(
            got[0]["url"],
            serde_json::json!("https://raw.example.com/custom/httpdns.txt")
        );
        assert_eq!(got[0]["id"], serde_json::json!(id), "id 不该被改掉");
        assert_eq!(got[0]["rule_count"], serde_json::json!(95), "别的字段不该被碰");

        // 空名称、非 http(s) 的 URL 都要在落盘前拒掉，原文件保持不动。
        for bad in [
            serde_json::json!({"name": "   "}),
            serde_json::json!({"url": "ftp://x/y.txt"}),
            serde_json::json!({"url": "raw.example.com/x.txt"}),
        ] {
            assert!(set_adguard_flags(&cfg, id, &bad).is_err(), "{bad} 该被拒绝");
        }
        let after = read_adguard_desc(&cfg).unwrap();
        assert_eq!(after[0]["name"], serde_json::json!("我的 httpdns"));
        assert_eq!(
            after[0]["url"],
            serde_json::json!("https://raw.example.com/custom/httpdns.txt")
        );

        // 空 URL 是合法的：只用本地文件，不再下载。
        set_adguard_flags(&cfg, id, &serde_json::json!({"url": ""})).expect("清空 url");
        assert_eq!(read_adguard_desc(&cfg).unwrap()[0]["url"], serde_json::json!(""));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 一条都解析不出来时，错误信息要点明「格式不对」，别让人以为是网络问题。
    #[test]
    fn zero_rule_reason_names_the_likely_cause() {
        use super::adguard_zero_reason;

        let mosdns = "domain:httpdns.bilivideo.com\nfull:api.example.com\n";
        let msg = adguard_zero_reason(mosdns);
        assert!(msg.contains("mosdns 规则格式"), "{msg}");
        assert!(msg.contains("||domain^"), "要给出正确写法: {msg}");

        let except = "@@||a.example^\n@@||b.example^\n";
        let msg = adguard_zero_reason(except);
        assert!(msg.contains("@@ 例外"), "{msg}");

        // 说不清就退回通用文案，别瞎猜。
        assert!(adguard_zero_reason("garbage\n").contains("没有一条能解析"));
    }
}

#[cfg(test)]
mod adguard_install_tests {
    use super::{install_adguard_rules, tmp_files_left};

    /// 坏内容绝不能覆盖能用的那份；「全是例外规则」也算坏内容。
    ///
    /// 最后一条是这个函数存在的理由：`stage_downloaded` 按非空行数校验，
    /// 一份全是 `@@||domain^` 的清单在那边是「有 3 条」，实际一条都进不了
    /// blocklist —— 覆盖上去等于悄悄把拦截关掉。
    #[test]
    fn adguard_install_keeps_original_on_bad_content() {
        let dir = std::env::temp_dir().join(format!("dnsdk-adg-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let id = "259df415-c0c9-402d-844e-37eec627e1c7";
        let p = dir.join(format!("{id}.rules"));
        let good = "||keep.example^\n";
        std::fs::write(&p, good).unwrap();

        for (bad, why) in [
            (&b""[..], "空内容应拒绝"),
            (b"<html><body>502 Bad Gateway</body></html>", "HTML 错误页应拒绝"),
            (b"! title\n! updated: 2026-12-12\n", "零有效规则应拒绝"),
            (b"@@||a.example^\n@@||b.example^\n", "全是例外规则应拒绝"),
            (b"\xff\xfe\x00bad", "非 UTF-8 应拒绝"),
        ] {
            assert!(
                install_adguard_rules(&dir, id, bad).is_err(),
                "{why}"
            );
            assert_eq!(
                std::fs::read_to_string(&p).unwrap(),
                good,
                "{why}：原文件必须原封不动"
            );
            assert!(
                tmp_files_left(&dir).is_empty(),
                "{why}：失败路径不该留下临时文件: {:?}",
                tmp_files_left(&dir)
            );
        }

        // 合法内容才覆盖：`||x^` 记 1 条，`@@` 例外和 `!` 注释不计。
        let n = install_adguard_rules(
            &dir,
            id,
            b"! httpdns\n||httpdns.example^\n||pcdn.example^\n@@||ok.example^\n",
        )
        .unwrap()
        .commit()
        .unwrap();
        assert_eq!(n, 2, "只数真正进了 blocklist 的两条");
        assert!(std::fs::read_to_string(&p).unwrap().contains("httpdns.example"));
        assert!(
            tmp_files_left(&dir).is_empty(),
            "成功路径不该留下临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod batch_download_tests {
    use super::{install_downloaded_all, tmp_files_left};

    /// 一次更新涉及多个 files 时，任何一个失败都不能留下"半新半旧"的规则集。
    ///
    /// 构造：把第二个文件的父路径占成一个**普通文件**，`create_dir_all` 必然
    /// 失败（`ENOTDIR`，root 也一样），而第一个本来可以成功。期望是第一个也被
    /// 丢弃、原文件保持原样、临时文件一个不剩。
    ///
    /// 早先这里靠「把 `b.txt.new` 占成目录」来制造失败；临时文件名带上 pid 与
    /// 序号后那个位置已经猜不到了，所以改成从父目录下手。
    #[test]
    fn batch_install_discards_everything_when_one_file_fails() {
        let dir = std::env::temp_dir().join(format!("dnsdk-batch-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"ORIG-A").unwrap();
        // 本该是目录的位置放了普通文件
        std::fs::write(dir.join("blocked"), b"not a dir").unwrap();

        let files = vec!["a.txt".to_string(), "blocked/b.txt".to_string()];
        let e = install_downloaded_all(&dir, &files, b"domain:x.example\n", |_| Ok(())).unwrap_err();
        assert!(e.starts_with("mkdir "), "应是建目录失败: {e}");

        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "ORIG-A",
            "第一个文件不该被覆盖"
        );
        assert!(
            !dir.join("blocked/b.txt").exists(),
            "失败的那个文件不该落地"
        );
        assert!(
            tmp_files_left(&dir).is_empty(),
            "失败时应丢弃已 staged 的临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 全部合法时才统一覆盖，并返回各文件有效行数之和。
    #[test]
    fn batch_install_commits_all_when_everything_is_valid() {
        let dir = std::env::temp_dir().join(format!("dnsdk-batch-ok-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"old-a").unwrap();
        std::fs::write(dir.join("b.txt"), b"old-b").unwrap();

        let files = vec!["a.txt".to_string(), "b.txt".to_string()];
        let n = install_downloaded_all(&dir, &files, b"domain:x.example\ndomain:y.example\n", |_| Ok(()))
            .unwrap();
        assert_eq!(n, 4, "两个文件各 2 行，应累加");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "domain:x.example\ndomain:y.example\n"
        );
        assert!(
            tmp_files_left(&dir).is_empty(),
            "全部成功也不该留下临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 落地后的文件必须是 0644：`main` 的 `umask(077)` 是给 `state/` 的，
    /// 不该让 `data/` 里的规则文件变成只有 root 能读。
    #[test]
    fn installed_files_are_readable_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dnsdk-perm-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();

        let files = vec!["a.txt".to_string()];
        install_downloaded_all(&dir, &files, b"domain:x.example\n", |_| Ok(())).unwrap();

        let mode = std::fs::metadata(dir.join("a.txt")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "落地文件应是 0644，实际 {mode:o}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 体量检查没过 = 什么都没发生：原文件不动，临时文件也不留。
    #[test]
    fn batch_install_rolls_back_when_the_check_rejects() {
        let dir = std::env::temp_dir().join(format!("dnsdk-batch-shrink-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"ORIG-A").unwrap();

        let files = vec!["a.txt".to_string()];
        let e = install_downloaded_all(&dir, &files, b"domain:x.example\n", |_| {
            Err("条数骤降".to_string())
        })
        .unwrap_err();
        assert_eq!(e, "条数骤降");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "ORIG-A",
            "检查没过时原文件必须原封不动"
        );
        assert!(
            tmp_files_left(&dir).is_empty(),
            "检查没过时不该留下临时文件: {:?}",
            tmp_files_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod shrink_tests {
    use super::{shrink_guard, Origin, SHRINK_MIN_OLD};

    /// 自动更新：条数掉到一半以下就拒收。
    #[test]
    fn auto_update_rejects_a_list_that_lost_half_its_rules() {
        assert!(shrink_guard(Origin::Auto, 1000, 499).is_err(), "不到一半应拒收");
        assert!(shrink_guard(Origin::Auto, 1000, 500).is_ok(), "正好一半放行");
        assert!(shrink_guard(Origin::Auto, 1000, 1200).is_ok(), "变多当然放行");
        // 报错要说清「怎么办」，否则只能干看着面板发红。
        let msg = shrink_guard(Origin::Auto, 1000, 10).unwrap_err();
        assert!(msg.contains("10") && msg.contains("1000"), "{msg}");
        assert!(msg.contains("手动"), "要告诉人怎么放行: {msg}");
    }

    /// 小清单不做检查：几十条的清单合法地上下浮动是常态。
    #[test]
    fn tiny_lists_are_exempt() {
        assert!(shrink_guard(Origin::Auto, SHRINK_MIN_OLD - 1, 1).is_ok());
        assert!(shrink_guard(Origin::Auto, 0, 1).is_ok(), "没有旧值可比");
        assert!(shrink_guard(Origin::Auto, SHRINK_MIN_OLD, 1).is_err());
    }

    /// 手动更新一律放行：人在电脑前做的决定，缩水通常是他换成了精简清单。
    #[test]
    fn manual_update_is_never_blocked() {
        assert!(shrink_guard(Origin::Manual, 100_000, 3).is_ok());
    }
}

#[cfg(test)]
mod desc_rel_tests {
    use super::desc_rel;
    use crate::config::RulesCfg;

    fn cfg() -> RulesCfg {
        RulesCfg {
            srs_config: vec!["srs/sets.json".into(), "srs/extra.json".into()],
            ..Default::default()
        }
    }

    #[test]
    fn accepts_exactly_what_config_declares() {
        assert_eq!(desc_rel(&cfg(), "srs/sets.json").unwrap(), "srs/sets.json");
        assert_eq!(desc_rel(&cfg(), "  srs/extra.json ").unwrap(), "srs/extra.json");
    }

    /// `file` 会被拼进路径后**写回**，所以路径穿越必须在入口就拒掉 ——
    /// `../config.toml` 之类写上去等于把主配置交给面板。
    #[test]
    fn rejects_traversal_and_undeclared_files() {
        for bad in [
            "../config.toml",
            "srs/../config.toml",
            "/etc/passwd",
            "srs/other.json",
            "",
            "   ",
        ] {
            assert!(desc_rel(&cfg(), bad).is_err(), "{bad:?} 不该被接受");
        }
    }

    /// 没声明任何描述文件时，任何 `file` 都进不来（别退化成「全放行」）。
    #[test]
    fn empty_srs_config_accepts_nothing() {
        let c = RulesCfg::default();
        assert!(desc_rel(&c, "srs/sets.json").is_err());
        assert!(desc_rel(&c, "").is_err());
    }
}
