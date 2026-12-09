# dnsdk 体检报告

日期：2026-12-09 17:00
版本：0.1.21
范围：`/Users/zhangjianlin/Documents/workbuddy/mosdns重构/dnsdk`（源码、配置、部署脚本）

---

## 0. 结论摘要

| 维度 | 结论 |
|---|---|
| 正确性 | 核心分流链与 mosdns 对齐；本轮修掉 4 处协议/安全缺陷 |
| 安全性 | 代理路径已从 fail-open 改为 fail-closed；私享 DoH 明文凭据已移除 |
| 性能 | 热路径无可做优化；缓存命中 0.13 ms，常驻内存 15.6 MB |
| 可运维性 | 唤醒自愈 4/4 实测通过；上游失败带时间戳；日志分层清晰 |
| 测试 | 50 个单元测试，`clippy --all-targets -D warnings` 干净 |

**没有发现正在发生的解析故障。** 本轮改动全部属于加固与协议正确性，不改变既有分流行为。

---

## 1. 项目概况

| 项 | 值 |
|---|---|
| 定位 | 本机 DNS 分流器，替代 mosdns，围绕本机 sing-box 拓扑裁剪 |
| 语言 / 运行时 | Rust 2021，tokio 多线程运行时 |
| 源码规模 | 10,547 行（Rust 9,092 + 内嵌 HTML 2,525） |
| 直接依赖 | 13 个（tokio / hickory-proto / reqwest / arc-swap / serde / toml / ipnet / flate2 / regex / socket2 / rand / libc） |
| 测试 | 50 个单元测试（api 7、cache 12、engine 11、upstream 8、rules 6、dnsmsg 5、config 1） |
| 部署形态 | launchd 独立服务 `com.dnsdk`，自有配置 / 状态 / 数据目录 |

### 模块划分

| 文件 | 行数 | 职责 |
|---|---:|---|
| `engine.rs` | 1,882 | 请求主链路、路由决策、统计、日志、学习 |
| `api.rs` | 1,639 | WebUI 与 REST 接口（手写 HTTP/1.1） |
| `rules.rs` | 977 | 规则集、域名映射、mark 体系、hosts |
| `upstream.rs` | 766 | 上游组、并发竞速、DoH/UDP/TCP 传输 |
| `main.rs` | 661 | 监听器、信号量背压、启动流程 |
| `cache.rs` | 655 | 响应缓存、LRU 淘汰、落盘 |
| `srs.rs` | 453 | sing-box 规则集二进制解析 |
| `config.rs` | 378 | TOML 配置 |
| `dnsmsg.rs` | 354 | DNS 报文工具（TTL、负缓存、ECS、截断） |
| `learn.rs` | 169 | 学习列表落盘 |
| `watch.rs` | 88 | 休眠唤醒 / 网卡变化自愈 |

---

## 2. 架构与数据流

```
                          ┌─────────────────────────────┐
   macOS 系统解析器 ──────▶│ 127.0.0.1:53  [::1]:53      │
   sing-box nodedns  ────▶│ 127.0.0.1:7777/8888/2222    │──┐
   调试（跳过规则）  ────▶│ 127.0.0.1:3333 / :4444      │  │
                          └─────────────────────────────┘  │
                                                           ▼
   ┌──────────────────────────────────────────────────────────────┐
   │ 1. 类型屏蔽（AAAA / HTTPS / SOA-PTR）                        │
   │ 2. hosts 本地应答（含「只写域名 = NODATA 拒绝」）            │
   │ 3. 响应缓存（TTL 递减 + 3 天 stale-while-revalidate）        │
   │ 4. 规则匹配 → marks（17 个 mark，route_v4 / route_v6 定序）  │
   │ 5. 分流：本地 / 直连 / 代理 / FakeIP / 屏蔽                  │
   └──────────────────────────────────────────────────────────────┘
                    │                    │                │
                    ▼                    ▼                ▼
          domestic 组（UDP×3）   foreign 组（DoH×2）   fakeip 组
          concurrent=3          经 socks5:7887       sing-box :53533
          timeout=1200 ms       timeout=3000 ms
```

### 三条不变量（改动分流/缓存前必读）

1. `dnsmsg::usable()` 把 `SERVFAIL/REFUSED/FORMERR/NOTIMP` 与 `NOERROR/NXDOMAIN` 分开：异常码不抢跑、不入缓存、不写 `nov4/nov6`。
2. `dnsmsg::cache_ttl()` 负责负缓存（`min(SOA.MINIMUM, SOA 记录 TTL)`，上限 300 s）。
3. 后台 stale 刷新跑在 `BG_REFRESH` task-local 里，`Engine::stat/learn/record` 会自动跳过；新增统计点必须走这三个辅助方法，否则刷新会重复计数。

---

## 3. 性能基线（实测，非估算）

| 指标 | 实测值 | 测量条件 |
|---|---|---|
| 缓存命中延迟 | **0.13 ms** | 本机 `127.0.0.1:53`，已缓存条目 |
| 吞吐上限 | 7,075 QPS | Python 客户端打满，**客户端是瓶颈，不是服务端** |
| 规则加载 | 27 ms | 冷启动，srs + gen 规则全量 |
| 常驻内存 | 15.6 MB | 稳态；峰值 22 MB（拉 5000 行日志时） |
| 首查延迟（国内） | 10–30 ms | 上游 UDP 往返 |
| 首查延迟（未知域名） | 90–104 ms | 两轮探测 |
| 连续运行 | 38,988 s 无重启 | 11 小时压测，0.1.16 |
| 失败率 | 0.27% | 5,244 次查询中 14 次，全部集中在路由器重启的 2 分钟内 |

### 已确认无优化空间的部分

| 路径 | 现状 | 为什么不动 |
|---|---|---|
| `suffix_union` | 栈上 255 字节反转缓冲 + 一次 trie 查找，零堆分配 | 已是最优形态 |
| `top_insert` | 满 2 万条整体减半 + 丢弃计数 1 的，不排序 | O(N) 扫描已够快 |
| `cache::evict` | `select_nth_unstable` 取 `u64` 时间戳，`retain` 按值删 | 0.1.15 已去掉 10 万次 Key 克隆 |
| 全局 `Mutex`（top / cache） | 7000 QPS 以下测不出争用 | 要改需分片，属重构不属优化 |
| 每查询 2–3 次字符串分配 | 占 0.13 ms 的噪声 | 改了对延迟无可测收益 |

---

## 4. 本轮加固（0.1.21）

全部落在冷路径或极低成本路径，**DNS 查询热路径零新增指令**。

### 4.1 代理改为 fail-closed

**问题**：`build_client` 里 `if let Ok(p) = reqwest::Proxy::all(...)` 会把解析不了的代理串静默跳过；末尾的 `b.build().unwrap_or_else(|_| Client::new())` 更会退化成**无代理、无固定地址**的裸客户端 —— 等于让境外 DoH 查询直接出网。

**修法**：
- `build_client` / `Upstream::new` 返回 `Result`，`Group::from_cfg` 向上传播；
- 构建失败 → 日志报错 → `Engine::new` 回退 `config.toml` 基线 → 基线也坏才 `exit(2)`；
- `reset()` 失败保留旧客户端（仍带代理，比裸客户端安全）。

### 4.2 启动时校验运行时覆盖值

`state/socks5.txt` / `state/ecs.txt` 原来只在 WebUI 保存时校验，加载时不校验。手改坏的值会绕过校验直达客户端构建器。现在加载时跑同一套 `validate_socks5` / `validate_ecs`，失败则警告并回落 `config.toml`。

### 4.3 负缓存 TTL 两处修正（RFC 2308 §5）

| 位置 | 原来 | 现在 |
|---|---|---|
| `cache_ttl` | 只取 `SOA.MINIMUM` | `min(SOA.MINIMUM, SOA 记录自身 TTL)` |
| `set_ttl_all` | 只改 Answer 区 | 同时改 Authority 区 |

第二处才是关键：NXDOMAIN / NODATA 的 Answer 区是空的，原来等于**什么都没改**，客户端每次命中的负答案都带着原始 SOA TTL 回去，可能在本机已重新验证之后仍把域名当「不存在」缓存着。

### 4.4 缓存键补 QCLASS，命中恢复问题区

- `example.com CH TXT` 与 `example.com IN TXT` 原来会命中同一条，现在 `qclass` 进 key；
- 命中时恢复本次请求的 question section。缓存里的 qname 大小写是首次查询时那个，用 0x20 随机大小写的客户端会因不匹配丢弃应答；
- **落盘格式（DRC2）刻意不变**：`save` 只写 IN 条目、`load` 按 IN 还原，升级不丢已有缓存。

---

## 5. 外部审查处置记录

2026-12-09 由第三方静态审查提出 7 条，逐条核实结果：

| # | 意见 | 核实结论 | 处置 |
|---|---|---|---|
| 1 | SOCKS5 失败退回直连 | 成立 | 已修（4.1 / 4.2） |
| 2 | 负缓存 TTL 被延长 | 成立 | 已修（4.3） |
| 3 | 缓存键缺 QCLASS、不恢复问题区 | 成立 | 已修（4.4） |
| 4 | 端口收窄不是逐项替换 | 成立，但属有意设计 | 确认不需要，不改 |
| 5 | 国外上游/ECS 与运行时不一致 | 文档有错、ECS 描述不准 | 文档已更正，配置不改 |
| 6 | UDP 并发按监听器计算 | 理论成立，实际碰不到 | 仅修正注释 |
| 7 | 旧配置含明文凭据 | 成立 | 已移除 |

### 5.1 关于「国外上游不一致」的更正

0.1.3 的变更记录原先写「原配置里没有 dns.google，它是从 `upstream_overrides.json`（界面里的候选池）误抄进来的」，**这句话是错的**。

`upstream_overrides.json` 的 `foreign[0]` 是 `enabled: true` 的 `https://dns.google/dns-query`（`dial_addr: 8.8.8.8`、`socks5: 127.0.0.1:7887`），即 mosdns **运行时真正在用**的配置，不是候选池。

实际差异只有 URL 写法：

| | mosdns | dnsdk |
|---|---|---|
| Google 上游 | `https://dns.google/dns-query`（SNI = `dns.google`） | `https://8.8.8.8/dns-query`（SNI = `8.8.8.8`） |
| Cloudflare | `https://1.1.1.1/dns-query` | `https://1.1.1.1/dns-query` |

两者指向同一套 Google Public DNS 后端，功能等价。dnsdk 用 IP URL 是为了省掉对 `dns.google` 的解析依赖，属有意简化。

### 5.2 关于 ECS

| | 值 | 说明 |
|---|---|---|
| mosdns | `14.119.195.1/32` | 电信，IPv4 |
| dnsdk | `2409:8a55:xxxx:xx00::1` | 移动，IPv6 /56（`state/ecs.txt`） |

运营商不同，CDN 选点可能不同。**已确认该值符合实际宽带**，保留现状。

---

## 6. 明确不改的决策

| 项 | 决策 | 依据 |
|---|---|---|
| **不补 `:3066` / `:3077` / `:3099` / `:3111`** | 保持只监听回环 | 这四个是原 mosdns 给**局域网其他设备回家**用的（requery / Stash / ClashMi / sing-box）。本机不使用回家功能，且这些端口现在无监听。保留回环监听同时避免了 macOS 应用防火墙弹窗 |
| **ECS 保持移动 IPv6** | 不改 | 符合实际宽带 |
| **`max_inflight` 保持 512** | 不降 | 单机实际并发个位数，理论满载（7 口 × 512，竞速最坏 10.7k fd > 4096 软限）碰不到；降低会牺牲吞吐上限 |
| **全局 Mutex 不分片** | 不改 | 7000 QPS 以下无争用，分片属重构 |
| **日志双写 `dnsdk.log` + stderr** | 保留 | 每天几十 KB，前台调试需要 |

### 已知理论风险（接受）

`max_inflight` 按监听器独立计数，7 个 UDP 口满载理论值 3584 个在途查询，国内竞速每查询最多 3 个 socket，最坏约 10.7k 个 fd，超过 plist 的 4096 软限制。**实际不可达**（单机并发个位数），且应用层背压会先让 recv 循环等待。

需要说明的是：**应用层背压不等于不丢包** —— 内核 socket 接收缓冲区满时仍会丢弃数据报，UDP 本身不保证送达。原注释里「满了不丢包」的说法已删除。

---

## 7. 剩余风险与建议

| 级别 | 项 | 建议 |
|---|---|---|
| 中 | `backup/upstream_overrides.json`（2026-05-15 归档）仍含私享 DoH 的明文密钥，且 `enabled: true` | 确认无需回滚后删除该文件，或单独脱敏 |
| 低 | `docs/screenshots/*.png` 是旧 UI 截图且含真实域名 | 重拍或从 README 摘除 |
| 低 | 上游 `fail` 是累计值 | 已加 `last_fail` 时间戳，面板按「1 小时内」标红，够用 |
| 信息 | `foreign` 组健康度未被充分检验 | 10.8 小时里只被调用 1 次（代理查询 248/250 被 FakeIP 接管），属正常 |

---

## 8. 运维手册

### 常用命令

```bash
# 版本与运行状态
/Applications/dnsdk/dnsdk --version
curl -s 127.0.0.1:9099/api/stats | python3 -m json.tool

# 上游健康度（tries 派发 / ok 成功 / fail 失败 / adopted 真正返回客户端）
curl -s 127.0.0.1:9099/api/upstreams | python3 -m json.tool

# 安装 / 升级（会备份旧 config）
cd <repo> && sudo ./deploy/install.sh

# 回退到 mosdns
sudo ./deploy/uninstall.sh
```

### 日志位置

| 文件 | 内容 | 轮转 |
|---|---|---|
| `state/dnsdk.log` | info / warn / error，不含逐条查询 | 手动 |
| `state/stderr.log` | panic 与 stderr | 手动 |
| `state/cache.dump` | 响应缓存快照 | 每 10 小时 |
| `state/gen/*rule.txt` | 学习列表 | 每 60 秒 |

### 关键日志行

```
wake detected (wall 300s vs monotonic 2s)      # 休眠唤醒，wall≈睡眠时长
upstream connection pools reset                # 连接池重建
upstream reset skipped: pools were rebuilt 6s ago   # 10 秒去抖生效
network change settled                         # 网卡指纹变化
ignoring state/socks5.txt: ...                 # 运行时覆盖值校验失败，已回落
```

### 故障排查顺序

1. `uptime_secs` 是否连续增长 —— 注意它统计的是**醒着的时间**，休眠期间不走，不能用来判断是否重启；判断重启看 `started_at`。
2. `grep -c "wake detected"` —— 与 `pmset -g log` 的 DarkWake 对账。
3. 上游页看 `tries` 是否为 0 —— 为 0 说明该成员从未被派发，不是「失败」。
4. 慢查询页看是否有稳定 >1000 ms 的域名 —— 通常是上游线路问题。

### 验证「装的是不是新包」

不要只看时间戳和版本号，直接查新代码里的字符串：

```bash
for s in "ignoring the saved override for" "分流去向"; do
  printf "%-36s %s\n" "$s" "$(grep -ac "$s" /Applications/dnsdk/dnsdk)"
done
```

---

## 附：本轮变更文件

```
CHANGELOG.md        +50   0.1.21 条目 + 0.1.3 更正块
config/config.toml  +18   dns.google 注释更正、max_inflight 注释更正
src/upstream.rs     +74   fail-closed、reset 容错、新增测试
src/dnsmsg.rs       +60   负缓存 TTL、Authority TTL、新增测试
src/engine.rs       +44   覆盖值校验、QCLASS、question 恢复
src/cache.rs        +28   Key.qclass、落盘过滤、新增测试
```
