# dnsdk vs mosdns：首查、学习与"每日刷新"实测对比

> 日期：2026-12-08
> 环境：macOS (arm64)，dnsdk 0.1.3，sing-box 提供 FakeIP（`127.0.0.1:53533`）
> 方法：dnsdk 用**只监听回环**的测试实例（`config/test.toml`，`:5354`，缓存从空开始）实测；
> mosdns 未运行（:53 由 dnsdk 占用，两者互斥），其数据来自**自身配置文件与历史日志**，
> 逐条标注来源，不做推测性数字。

---

## 1. 结论先说

| 维度 | dnsdk | mosdns | 谁更好 |
| --- | --- | --- | --- |
| 规则内域名首查 | 12 ms（国内）/ 0.5 ms（国外 FakeIP） | 同一套上游、同一条路径，量级相同 | 平 |
| 完全未知域名首查 | 90–104 ms（**2 轮上游**） | 同样 2 轮（探测 + FakeIP） | 平 |
| 学习生效延迟 | **下一次查询即生效**（实测 < 1 s） | 最长 **~10 小时**（`dump_interval: 36005`） | **dnsdk 明显更好** |
| 每日定时任务 | 无 | 每天一次：save → flush → 重查 3722 个域名（实测 6 分 14 秒） | 各有利弊 |
| 学习条目是否会过期 | **永不**（只增不减） | 每天重建一次 | **mosdns 更好** |
| 缓存命中 | 0.13–0.16 ms，单线程 7075 QPS | `lazy_cache_ttl` 同为 72 h | 平 |
| 常驻内存 | 15.3 MB（峰值） | 未运行，无实测 | — |

一句话：**首查成本两者相同，差别在"学到之后多久算数"和"学到的东西会不会变馊"。**
dnsdk 学到就立刻用，但永不复查；mosdns 学到要等批量落盘，但每天重建一次。

---

## 2. dnsdk 实测数据

测试实例：`config/test.toml`，`127.0.0.1:5354`，与生产同一份规则、同一组上游、`leak_mode = true`，
缓存从空开始；每次查询前后抓 `/api/upstreams` 的 `tries` 差值，用来数"上游往返几轮"。

| 场景 | 域名 | 首查耗时 | 缓存/已学习后 | 上游派发 | 分流结果 |
| --- | --- | --- | --- | --- | --- |
| 规则内 · 国内（geosite_cn） | `www.jd.com` | **12.01 ms** | **0.13 ms**（n=20，0.09–0.18） | 3（domestic 三路竞速，1 轮） | `LocalLearn/8` 白名单｜记忆直连｜订阅直连 |
| 规则内 · 国外（geosite_nocn） | `www.freebsd.org` | **0.50 ms** | **0.16 ms**（n=10） | 1（sing-box FakeIP，1 轮） | `Fakeip/14` 记忆代理｜订阅代理 |
| 完全未知 | `man7.org` | **103.70 ms** | **0.20 ms**（n=5） | **4（2 轮）**：domestic×3 探测 + fakeip×1 | 首查 `Fakeip/12` → 学成 `记忆代理` |
| 缓存命中吞吐 | `www.jd.com` | — | 0.141 ms / 次，**7075 QPS**（单线程，受 Python 客户端限制） | 0 | — |

### 2.1 首查到底走了几步

**规则内域名（静态规则命中）**——零探测：

```
查询 → mark 计算命中 geosite_cn/白名单 → route = LocalLearn
     → domestic 组三路并发竞速，先回者胜 → 返回
```

国外域名更省：`geosite_nocn` 命中 → 直接问 sing-box 的 FakeIP 入站，**0.5 ms**，
因为 FakeIP 是本机生成，不需要出网。

**完全未知域名**——要探一次路，这才是 100 ms 的来源：

```
查询 → 无任何 mark → route = Classify
  第 1 轮：问 domestic（三路竞速）          ← 实测 ~103 ms（国外域名国内递归慢）
  判 IP：命中 geoip_cn / direct_ip ?
      ├─ 是 → 记 Realip（记忆直连）→ 直接返回
      └─ 否 → 记 Fakeip（记忆代理）→
  第 2 轮：问 fakeip 组（sing-box）          ← 实测 0.5 ms
```

第 1 轮的 103 ms 是**买路钱**：必须拿到真实 IP 才能判断国内外。第 2 轮几乎免费。
所以未知域名首查 ≈ 一次真实的国外递归耗时，之后永久走快路。

> 无 A 记录时还会多一次"国内再问一遍"（`classify_unknown_v4` 的第二chance），
> 并把域名写进 `nov4rule.txt`（对应原 `forward_1.yaml:37-41`）。

### 2.2 学习是即时的（实测）

`man7.org` 首查返回后，**紧接着**调 `/api/match`：

```json
{"marks": 4096, "route_v4": "Fakeip/12", "tags": "记忆代理"}
```

`4096 = 2^12`，即 mark 12（记忆代理）已经进了内存。下一次查询 0.20 ms。
也就是说 dnsdk 的 `domain_output` 语义是：**先写内存集合，再异步落盘（60 s 一次）**。

---

## 3. mosdns 对应路径

同一条流水线（这是移植时逐条对齐的），首查成本与 dnsdk 同量级：

| 场景 | mosdns 走法 |
| --- | --- |
| 规则内 · 国内 | `unified_matcher1` 命中 geosite_cn → `sequence_cn` → 国内上游竞速 |
| 规则内 · 国外 | 命中 geosite_nocn → `sequence_google_node` → FakeIP 入站 |
| 完全未知 | `sequence_google`（探测）→ `resp_ip geoip_cn` 判定 → `cache_google` / FakeIP |

**真正的差别不在首查，而在"学到之后"**：

`sub_config/domain_output.yaml` 里每个学习列表长这样：

```yaml
- tag: my_realiplist
  type: domain_output
  args:
    target_mark: 11
    target_tag: "记忆直连"
    file_stat: gen/realiplist.txt
    file_rule: gen/realiprule.txt
    dump_interval: 36005                                   # ≈ 10 小时
    domain_set_url: "http://127.0.0.1:9099/plugins/my_realiprule/post"
```

关键在于 `domain_set_url`：**累积的域名是在 dump 时（每 10 小时）整批 POST 进在线规则集的**。
所以 mosdns 的"记忆"不是逐次生效，而是**每 10 小时批量刷新一次**。
这就是"刚访问过的未知域名，过一会儿再访问还是慢"的原因。

---

## 4. "每天一次刷新分流缓存"到底是什么

不是猜的，`webinfo/requeryconfig.json` 写得很清楚：

```json
"scheduler":  { "enabled": true, "interval_minutes": 1440 },      // 每天一次
"execution_settings": { "queries_per_second": 10,
                        "resolver_address": "127.0.0.1:3066" },
"status": { "last_run_start_time": "2026-12-07T17:29:15Z",
            "last_run_end_time":   "2026-12-07T17:35:29Z",
            "last_run_domain_count": 3722 }
```

它每天做三件事：

1. **save**：把 5 层缓存（`cache_all` / `cache_all_noleak` / `cache_cn` / `cache_google` /
   `cache_google_node`）和 5 个学习列表（fakeip / realip / nov4 / nov6 / sv4）落盘；
2. **flush**：把这些插件清空；
3. **重查**：读 `gen/top_domains.txt`（3722 个域名），以 **10 QPS** 逐个重查，重建缓存与分流记忆。

实测一轮耗时 **6 分 14 秒**（01:29:15 → 01:35:29），每天约 3722 次额外查询。
日志里也能看到调度器在跑：

```
[requery] Scheduler started.
[requery] Next scheduled run will be at 2026-12-08 23:32:00 +0800
```

（顺带解释了为什么实际是 01:29 才跑：23:32 时 Mac 在睡眠，唤醒后补跑。）

### 4.1 所以 dnsdk 有没有？

**没有定时重建，也不需要"每天刷新一次"这个动作**，因为设计不同：

| | mosdns | dnsdk |
| --- | --- | --- |
| 学习生效 | 批量 POST，≤10 h | 写内存，**下一次查询** |
| 落盘 | `dump_interval` ≈10 h | 60 s（脏了才写） |
| 缓存失效 | TTL + `lazy_cache_ttl` 72 h | TTL + `lazy_ttl_secs` 72 h（stale-while-revalidate） |
| 定时任务 | requery，每天 save→flush→重查 3722 域名 | 无 |
| 学习条目老化 | 每天重建 | **无，只增不减** |

dnsdk 的 `lazy_ttl` 让过期缓存在后台重新验证、先返回旧值，所以**没有"每天清缓存"的必要**：
缓存自己按 TTL 滚动。mosdns 的 requery 更多是为了**重建分流记忆**和**预热 top 域名**。

---

## 5. 缺什么，值不值得补

### 5.1 真实缺口：学习条目永不过期（**已在 0.1.4 修复**）

`src/learn.rs` 只按名字存集合，**没有任何时间戳**。后果：

- 某域名上月被判成"代理"，这月它上了国内 CDN → 仍然走代理（慢，但能用）；
- 某域名当年没有 AAAA 被记成"记忆无V6"→ 后来加了 IPv6 仍然被吞掉 AAAA；
- `nov4`/`nov6` 这类"否定型记忆"风险最高，因为它记的是**当时没查到**，而不是查到了什么。

mosdns 靠每天重建兜住了这一点，dnsdk 目前没有兜底。这是移植时**唯一一处语义上的退步**。

### 5.2 建议（按性价比排序）

> 状态：**已按方案 1 实现**（dnsdk 0.1.4，`[learn] ttl_days = 7`）。
> `DomainSet.exact` 改为 `HashMap<Box<str>, u32>` 存学习日，过期条目被忽略一次后重新判定；
> 落盘写 `full:name #d=<day>`。实测：把 `man7.org` 的 realip 记忆改成 10 天前，
> 启动后 `/api/match` 立刻返回「未命中 / Classify」，查一次即重新学成「记忆代理」。

1. **给学习条目加时间戳 + 到期复验**（推荐，改动最小）
   - `Learned` 从 `HashSet<String>` 改为 `HashMap<String, u32>`（记录首次学习的天数）；
   - 命中但超过 N 天（建议 7 天）→ 本次**忽略该 mark**，走一次 Classify 重新判定，判定后刷新时间戳；
   - 零定时任务、零额外查询，只在域名真的被再次访问时才复验；
   - 落盘格式加一列日期，旧文件按"今天"补齐，向后兼容。

2. **移植 requery（可选）**
   - 每天低 QPS（如 5）重查 `top_domains`，只预热不改判定；
   - 好处是清晨首批访问更快，代价是每天几千次额外查询 + 需要写调度器。

3. **不建议**照搬"每天 flush 缓存"：dnsdk 的 stale-while-revalidate 已经覆盖了这个需求，
   flush 只会让每天有一段冷缓存期。

---

## 6. 数据来源

| 数字 | 来源 |
| --- | --- |
| dnsdk 首查/命中耗时、上游派发次数 | 本次实测（回环测试实例 + `/api/upstreams` tries 差值） |
| dnsdk 7075 QPS | 500 次顺序查询总耗时 70.7 ms |
| dnsdk 15.3 MB / avg 4.91 ms / 1992 次 | 生产实例 `/api/stats`（运行 4 小时） |
| mosdns 每天 save→flush→重查 | `webinfo/requeryconfig.json`（含 last_run 时间戳与域名数） |
| mosdns 学习 10 小时批量生效 | `sub_config/domain_output.yaml` 的 `dump_interval: 36005` + `domain_set_url` |
| mosdns 缓存 5 层 / 72 h lazy | `sub_config/cache.yaml` |
| mosdns 重启时间点 | `mosdns.err` 的 `main config loaded` 时间戳（最近：12-08 03:57:35） |

> 未做 mosdns 的实时 A/B：两者都要独占 `:53`，mosdns 当前未运行。
> 需要严格 A/B 时，用 `deploy/install.sh` 切回 mosdns，跑同一份脚本再切回来即可（切换机制已保留）。
