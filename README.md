# dnsdk

> ## ⚠️ 免责声明
>
> **本项目仅供娱乐与个人学习，未验证各类环境**（不同 macOS 版本、不同 sing-box 版本、不同网络与运营商），
> 目前**仅作者本人在自己的机器上测试使用**。**不建议投入安装或日常使用**。
> 若你仍然要试，请自行承担全部后果——包括但不限于 DNS 解析中断、网络不可用、系统代理配置被影响。
> 代码按 MIT 协议「按原样」提供，不附带任何担保。

本机 DNS 分流器，用 Rust 重写 [mosdns](https://github.com/IrineSistiana/mosdns) 在本机实际启用的那部分逻辑，
针对「sing-box + mosdns + FakeIP」的单机拓扑做了裁剪与固化。

> 仓库：<https://github.com/link491602/linkdnsdk>（项目名 dnsdk，仓库名 linkdnsdk）
> 许可证：MIT。macOS / launchd 部署；Linux 可编译，需要自己写 service 文件。

- 运行期**不引用** `/Applications/mosdns`：规则、订阅集、AdGuard 规则、学习列表全部来自自己的 `data/` 目录
- 自身状态（缓存、自学习列表、日志）全部写入本项目目录
- 单二进制约 4.8 MB（arm64，静态链接除系统库外无外部依赖），无运行时依赖
- 实测常驻内存 14 MB 量级，13 万条 geosite 规则加载耗时 27 ms

---

## 1. 交付物

```
dnsdk/
├── target/release/dnsdk            编译产物（约 4.8 MB, Mach-O arm64，不入库）
├── config/
│   ├── config.toml                 生产配置（:53 主入口，API 127.0.0.1:9099）
│   └── test.toml                   并行测试配置（127.0.0.1:5354，状态目录隔离）
├── deploy/
│   ├── com.dnsdk.plist             LaunchDaemon 模板
│   ├── data-template/              最小规则集描述文件（全新机器用）
│   ├── fetch-data.sh               从公开源下载规则集（无需 mosdns）
│   ├── init-data.sh                从 mosdns 单向复制数据（需 sudo）
│   ├── install.sh                  安装 / 切换脚本
│   └── uninstall.sh                回退脚本
├── assets/
│   ├── index.html                  内嵌 WebUI 面板（编译期 include_str!，无需外部文件）
│   └── logs.html                   内嵌查询日志页（同上）
├── docs/
│   ├── 审查报告-2026-12-08.md       逐行对照原版 mosdns 的审查记录
│   ├── 性能对比-mosdns.md           实测耗时/内存对比
│   └── screenshots/                界面截图（日志页、四类下钻弹窗）
└── src/                            源码（11 个模块，约 5.4k 行）
```

项目目录里**不含运行数据**。数据只存在一个地方：`/Applications/dnsdk/data/`。
首次安装时 `install.sh` 按顺序尝试两条路：

1. 机器上有 `/Applications/mosdns/cus/mosdns` → `init-data.sh` 单向复制（保留你现有的全部规则与学习列表）
2. 没有 → `fetch-data.sh` 从公开源下载最小规则集（geosite_cn / geosite_nocn / geoip_cn），
   手工列表建成空文件，之后按需自己填

两条路都只补缺失文件，**不会覆盖你改过的规则**。

---

## 2. 安装

```bash
git clone https://github.com/link491602/linkdnsdk.git
cd linkdnsdk
sudo ./deploy/install.sh
```

> **前置条件**：macOS + `:53` 可用 + 一个 sing-box（提供 FakeIP 入站 `127.0.0.1:53533`
> 与 SOCKS5 出站 `127.0.0.1:7887`）。装之前先确认这两样在跑，否则 dnsdk 能启动但解析不出结果。
> 只想要规则、不想动系统服务时，也可以 `cargo build --release` 后手工跑二进制。

> **从旧名 `dnsrouter` 升级**：脚本会自动识别并迁移，不需要手工搬数据。
> 若检测到 `/Applications/dnsrouter` 且 `/Applications/dnsdk` 尚不存在，会先
> `bootout` 并删除旧服务 `com.dnsrouter.service`，再把整个目录 `mv` 成
> `/Applications/dnsdk`（`data/`、`state/gen/` 学习列表、`state/upstreams.json`
> 上游覆盖都保留），最后装新服务。旧目录已存在且新目录也在时，脚本只清理旧服务，不动两个目录。

`install.sh` 会依次：停用旧 `com.mosdns.service` → 安装二进制与配置 →
**首次安装时自动调用 `init-data.sh` 把数据复制到 `/Applications/dnsdk/data/`** →
装 LaunchDaemon 并启动 → 轮询日志等待就绪。
**若 12 秒内未就绪，自动回退到 mosdns 并打印失败日志。**

**不需要先手动停止任何东西。** 脚本内部已经处理了两件事：

1. `launchctl bootout system /Library/LaunchDaemons/com.mosdns.service.plist` —— 停掉 mosdns；
2. `launchctl bootout system /Library/LaunchDaemons/com.dnsdk.service.plist` —— 停掉正在运行的
   dnsdk 旧实例（升级场景），随后重新 `bootstrap`。

两个程序都绑 `:53`，互斥，所以脚本必须先停后起；手动先停也不会出错（`bootout` 对未运行的服务返回非零，
脚本用 `|| true` 忽略）。

想自己确认/手动操作时：

```bash
# 看谁在跑（有输出即在跑）
sudo launchctl print system/com.dnsdk.service | grep -E "state|pid"
sudo launchctl print system/com.mosdns.service   | grep -E "state|pid"

# 手动停 dnsdk（不停 mosdns，此时 :53 无人监听）
sudo launchctl bootout system /Library/LaunchDaemons/com.dnsdk.service.plist

# 手动停 mosdns 并立刻起 dnsdk
sudo launchctl bootout system /Library/LaunchDaemons/com.mosdns.service.plist
sudo launchctl bootstrap system /Library/LaunchDaemons/com.dnsdk.service.plist
```

数据目录只在首次创建（判定依据是缺少 `data/rule/`）；已存在则原样保留，不覆盖你改过的规则。
`state/` 也不会被清空，只有 `state/cache.dump` 会被删除（旧版本产生的错误响应可能在 TTL 内被恢复）。

安装后的布局：

```
/Applications/dnsdk/
├── dnsdk                二进制
├── config/config.toml       配置（重复安装时旧的会备份为 .bak.<时间戳>）
├── data/                    自持数据，运行期只读这里，与 mosdns 无关
│   ├── rule/                文本规则（含你手工加过的条目）
│   ├── srs/                 订阅规则集（*.json + *.srs）
│   ├── adguard/             AdGuard 规则
│   └── gen-seed/            学习列表种子
└── state/
    ├── dnsdk.log        运行日志
    ├── cache.dump           缓存持久化（每 10 小时 + 退出时落盘）
    └── gen/                 自学习列表（*rule.txt，格式与 mosdns 兼容）
```

> 若只想先看效果而不动系统服务，可直接跑测试实例：
> ```bash
> ./target/release/dnsdk --config config/test.toml
> ```
> 它监听 `127.0.0.1:5354`（主入口）与 `127.0.0.1:7778`（节点解析），API 在 `127.0.0.1:9098`，
> 状态写入 `state/test-*`，与生产实例完全隔离，可与原 mosdns 并行对拍。
> 只绑定回环地址是有意为之：既不会与生产抢端口，也不会触发 macOS 应用防火墙弹窗。

---

## 3. 验证

```bash
# 国内域名 → 真实 IP
dig +short @127.0.0.1 www.baidu.com

# 国外域名 → 250.x 的 FakeIP
dig +short @127.0.0.1 www.google.com
dig +short @127.0.0.1 AAAA www.google.com      # 3000:8888:7777::x

# 黑名单 → NXDOMAIN
dig @127.0.0.1 miaozhen.com | grep status

# 灰名单 → FakeIP（不是真实 IP）
dig +short @127.0.0.1 v2core.com
```

WebUI：<http://127.0.0.1:9099/>

---

## 4. 回退

```bash
sudo ./deploy/uninstall.sh           # 停用 dnsdk，恢复 mosdns，保留 /Applications/dnsdk
sudo ./deploy/uninstall.sh --purge   # 同时删除 /Applications/dnsdk
```

手动回退（等价）：

```bash
sudo launchctl bootout system /Library/LaunchDaemons/com.dnsdk.service.plist
sudo launchctl enable system/com.mosdns.service
sudo launchctl kickstart -k system/com.mosdns.service
```

回退后原 mosdns 的 API 仍在 `127.0.0.1:9099`，两个程序的 API 端口相同但互斥运行，不冲突。

---

## 5. 拓扑

```
                    ┌──────────────────────────────┐
   系统 DNS ───────►│ dnsdk :53                    │
   127.0.0.1        │  ├─ 类型屏蔽 / 黑名单 / 广告  │
                    │  ├─ 规则匹配（四层）          │
                    │  ├─ 缓存（10 万条 / 3 天懒过期）│
                    │  └─ 自学习列表                │
                    └───┬───────────────┬──────────┘
                        │               │
          国内 realip   │               │  FakeIP
                        ▼               ▼
              domestic 组（3 路 UDP）   sing-box direct 入站 127.0.0.1:53533
              2400:3200::1              返回 250.0.0.0/8 与
              211.136.192.6             3000:8888:7777::/48
              2409:8057:2000:2::8
                        │
                        │ 国外 realip（DoH over SOCKS5 127.0.0.1:7887）
                        ▼
              foreign 组（1.1.1.1 / 8.8.8.8）

   节点解析专用入口（等价原 :7777/:8888/:2222）
     sing-box ──────► dnsdk :7777 / :8888 / :2222 ──► 仅 domestic，不查规则、不查 FakeIP

   调试入口（新增，原版没有）
     dig @127.0.0.1 -p 3333 ──► 跳过全部规则 ──► foreign 组（DoH over SOCKS5）
     dig @127.0.0.1 -p 4444 ──► 跳过全部规则 ──► foreign_ecs 组（同上 + ECS 2408:8888::8）
```

关键点：**FakeIP 由 sing-box 生成，不是 dnsdk**。dnsdk 在判定「该域名走代理」后，
把请求转发到 sing-box 的 direct 入站 `127.0.0.1:53533`，由 sing-box 分配 FakeIP 并记入映射表。

### 5.1 与 sing-box / mosdns 的关系

| 对象 | dnsdk 的动作 | 是否修改 |
|---|---|---|
| sing-box | 向 `127.0.0.1:53533` 发 DNS 查询取 FakeIP；通过 SOCKS5 `127.0.0.1:7887` 发 DoH | **完全不写**。不读也不改 `/Applications/singbox` 下任何文件 |
| mosdns | 首次安装时由 `init-data.sh` **只读**复制 `rule/ srs/ adguard/ gen/` 到自己的 `data/` | **完全不写**。之后运行期不再访问 |
| 系统 DNS 设置 | 不修改（仍指向 `127.0.0.1:53`，与 mosdns 相同） | 否 |

也就是说 dnsdk 是 mosdns 的**同位替换**：占同样的 `:53` / `:7777` / `:8888` / `:2222`，
返回同样形态的答案（国内真实 IP、国外 `250.x` FakeIP），因此 sing-box 侧的
`fakeip` 配置、`domain_resolver` 指向、路由规则都不需要改任何一行。
唯一需要 sing-box 存在的是：direct 入站的 FakeIP 服务与两个 SOCKS5 出站，这两样在你原有拓扑里已经就绪。

### 5.2 四个入口与「怎么从终端验证分流」

dnsdk 有**四套入口**，同一份规则引擎，但走的路完全不同。理解它们的区别，
就不会再有「dig 加个端口是不是就强制走国外」的疑问：

| 入口 | 端口 | 行为 | 缓存命名空间 |
|---|---|---|---|
| 主入口 | `127.0.0.1:53`、`[::1]:53` | 完整分流：规则 → 屏蔽 / 缓存 / FakeIP / domestic / foreign | 0 |
| 节点解析 | `127.0.0.1:7777` / `:8888` / `:2222` | **跳过规则**，只查 domestic，不查 FakeIP（给 sing-box 解析节点域名用） | 1 |
| 调试（国外） | `127.0.0.1:3333` | **跳过规则**，只查 foreign（DoH over SOCKS5），拿到真实 IP | 2 |
| 调试（国外 + ECS） | `127.0.0.1:4444` | 同上，但走 foreign_ecs（8.8.8.8 + ECS `2408:8888::8`），用来对比 CDN 选点 | 3 |

```bash
dig @127.0.0.1 -p 53   example.com A +short   # 正常分流，国外域名回 250.x
dig @127.0.0.1 -p 7777 example.com A +short   # 强制国内解析，回真实 IP
dig @127.0.0.1 -p 3333 example.com A +short   # 强制国外上游，回真实 IP（经 socks5）
dig @127.0.0.1 -p 4444 example.com A +short   # 同上但带中国 ECS，CDN 可能给不同节点
dig @127.0.0.1 -p 53533 example.com A +short  # 直接问 sing-box 的 direct 入站 → 250.0.x（FakeIP）
```

最后一个不是 dnsdk 的端口，而是 sing-box 自己的 `direct` 入站：它是 dnsdk 取 FakeIP 的上游，
直接 dig 它等于「绕过 dnsdk 问 sing-box」，返回的必然是 FakeIP。很多人记忆里
「dig 加端口就直接进 sing-box 了」说的就是这个端口。

调试端口其实**是在恢复原版的行为**：mosdns 的 `sub_config/forward_nocn.yaml` 里定义过
`udp_google` / `tcp_google`，监听 `:3333`，entry 是 `sequence_google_in → $foreign`，
也就是「dig 加 `-p 3333` 就绕过全部规则直接问国外上游」。区别只有一处：原版这条链的
`socks5` 是**空的**，靠 sing-box 的 TUN 把到 `1.1.1.1:443` 的连接兜住；dnsdk 沿用
`foreign` 组的 `socks5 = 127.0.0.1:7887`，不依赖 TUN 也能通。

`:4444` 同样是恢复原版：`forward_nocn_ecs.yaml` 的 `sequence_google_node` 先 `exec: ecs 2408:8888::8`
再查 `$foreignecs`（`https://8.8.8.8/dns-query`，原版 socks5 `:7891`），dnsdk 对应 `foreign_ecs` 组。
注意：本机 sing-box 只开了 `:7887` 一个 socks 入站，所以 dnsdk 默认让 `foreign_ecs` 也走 `:7887`；
原版那条链的 `:7891` 在本机其实是不通的（mosdns 的 `:4444` 也会失败）。
这个组在「安全模式」（`leak_mode = false`）下还会参与未知域名的首查；开着兼容模式时它只被
`:4444` 使用。

它们解决的是「我想知道 1.1.1.1（或带中国 ECS 的 8.8.8.8）眼里这个域名是什么，
又不想先把它塞进 `realiplist`」这个需求。配置项：

```toml
[server]
foreign_listen = ["127.0.0.1:3333"]       # 留空 = 不开放
foreign_ecs_listen = ["127.0.0.1:4444"]   # 留空 = 不开放
```

它们不写学习列表、不写 FakeIP、不影响统计口径里的「直连」；但命中会照常记入日志
（命中集合显示 `强制国外` / `强制国外(ECS)`，动作显示 `代理(真实IP)` / `代理(真实IP·ECS)`），
也会计入「代理」卡。缓存各自占命名空间 2 / 3，因此调试端口拿到的真实 IP 不会污染主入口的 FakeIP 缓存。

---

## 6. 模块

| 文件 | 职责 |
|---|---|
| `main.rs` | 启动流程、UDP/TCP 监听、日志（含 `[log] level` 过滤）、信号处理、状态落盘 |
| `config.rs` | TOML 配置解析与默认值 |
| `rules.rs` | 规则引擎：`.srs` 订阅集 + 文本列表 + AdGuard + geoip，复刻 `domain_mapper` 语义 |
| `srs.rs` | sing-box `.srs` 二进制格式解析（LOUDS 紧凑前缀树，零拷贝查询） |
| `engine.rs` | 分流流水线：类型屏蔽 → 黑名单 → 缓存 → 按 mark 路由 → 学习 |
| `upstream.rs` | 上游客户端：UDP / TCP / DoT / DoH / SOCKS5，并发竞速取首个成功 |
| `cache.rs` | LRU 缓存，支持懒过期（stale 返回 + 后台刷新）与二进制落盘 |
| `learn.rs` | 自学习列表（记忆直连/代理/无V4/无V6/特殊域名），原子写盘 |
| `dnsmsg.rs` | 报文工具：CNAME 剥离、TTL 改写、ECS 注入、空响应构造 |
| `watch.rs` | macOS 自愈：`getifaddrs` 指纹变化 + 休眠唤醒检测 → 重置上游连接池 |
| `api.rs` | HTTP/1.1 API + 内嵌 WebUI（无框架、无外部资源） |

---

## 7. 分流语义（重要）

这一节是整个重写里最容易出错、也是与原版对齐成本最高的部分。

原版 `domain_mapper` 插件把**所有** provider（文本列表、`.srs`、AdGuard）的规则字符串收进同一个
`MixMatcher`，因此判定不是「对每个集合分别匹配再取并集」，而是：

1. **字符串级并集**：同一条规则字符串被多个列表提供时，mark 取并集，tag 用 `|` 拼接
2. **祖先继承**：`full:a.b.com` 会继承 `domain:a.b.com` / `domain:b.com` / `domain:com` 的 mark
3. **四层取首**：`full` → `domain` → `regexp` → `keyword`，**命中即返回，不跨层合并**

第 3 条解释了本机一个长期存在的现象：`itunes.apple.com` 在 `whitelist.txt` 里是通过
`keyword:itunes` 命中的，但 `domain` 层的 `geolocation-!cn` 先命中，于是它走代理而不是直连。
若按「集合并集」实现，会错误地把它判成白名单直连。

`RuleStore::marks()` 的实现即上述三条的直译：

```rust
let mut exact = self.exact.get(name).copied().unwrap_or(0);
let mut suf   = self.suffix_union(name);
// 并入五张自学习列表
if exact != 0 { return exact | suf; }   // full 层：继承全部 domain 祖先
if suf   != 0 { return suf; }           // domain 层
for re in &self.regexes  { if re.is_match(name) { return *b; } }   // regexp 层
for kw in &self.keywords { if name.contains(kw) { return *b; } }   // keyword 层
0
```

`fast_mark` 是 `uint8` 位掩码（`fast_mark 4 12` 表示「同时拥有 4 和 12」），
mark 编号与原配置 `sub_config/rule_set.yaml` 完全一致，未做重排。

路由顺序（`route_v4` / `route_v6`）逐条对应 `sequence_ipv4_cnfakeoff` / `sequence_ipv6_cnfakeoff`：

```
v4: REALIP → GREY → WHITE → (SV4 & 学习) → CUSNOCN → CUSCN → GEOSITE_NOCN → GEOSITE_CN → 学习 → Classify
v6: REALIP → GREY → WHITE → CUSNOCN → CUSCN → GEOSITE_NOCN → GEOSITE_CN → 学习 → Classify
```

开关状态读自 `rule/switch*.txt`：switch1=A、switch3=A、switch5=A、switch6=B、switch7=A、
switch9=B、switch13=A，其余按配置映射；生效分支为 `sequence_*_cnfakeoff`。

---

## 8. 与原 mosdns 的行为差异

### 8.1 已实现

| 原插件 / 机制 | 实现 |
|---|---|
| `domain_mapper` + `unified_matcher1` | `rules.rs`（字符串级并集 + 祖先继承 + 四层取首） |
| `.srs` 订阅规则集（5 个 json 描述文件） | `srs.rs`（按 `enabled` 状态加载，与原行为一致） |
| 文本列表（whitelist/greylist/blocklist/cnfakeipfilter/realiplist/ddnslist/direct_ip） | 逐行复刻，无 `type:` 前缀的行丢弃（与原 `MixMatcher.Add` 一致） |
| `adguard_rule` | 读 `adguard/config.json` 只加载 `enabled: true` 的 `<id>.rules` |
| `cache` + `cache_cn` | 统一缓存，10 万条，3 天懒过期 |
| `domain_output`（自学习） | `learn.rs`，五张表，原子写盘，格式与 mosdns `*rule.txt` 兼容 |
| `reject 0` / `reject 3` | `nodata` / `nxdomain`，逐条对应原配置的 rcode |
| `cname_remover` | `dnsmsg::strip_cname` |
| `ecs` | `upstream.foreign_ecs` 注入（仅安全模式使用） |
| `udp_server` / `tcp_server`（`:53`、`:7777`、`:8888`、`:2222`、调试口 `:3333` / `:4444`） | 同时监听 UDP+TCP，v4/v6 双栈；UDP 应答按 EDNS bufsize 截断并置 TC |
| `audit` 日志 + WebUI | 自研 API + 单页面板（见第 11 节） |

### 8.2 有意未实现

这些在原配置中**未启用或为空**，实现了也不会有任何流量经过：

| 项 | 依据 |
|---|---|
| `rewrite` 插件 | `rule/rewrite.txt` 为空（1 字节换行），且未挂载到任何入口 |
| `hosts` 插件 | `rule/hosts.txt` 存在但**没有任何插件引用**（配置里 `txt_hosts = []`） |
| 回家端口 `:3066` / `:3077` / `:3099` / `:3111` | 实测未监听，对应的 `sequence_home*` 未启用 |
| `:4444`（国外上游 + ECS，经 socks5 `:7887`） | ✅ 已恢复（0.1.9）：`foreign_ecs_listen` 调试口，跳过规则直接查 `foreign_ecs`。该组在 `leak_mode = false` 时还参与未知域名首查，见 §5.2 |
| `cnfake`（国内 FakeIP，`:1053` mihomo） | switch9=B 才启用，实际值是 A；上游 mihomo 也未启用。**配置与界面均已移除该开关** |
| 规则订阅自动更新 | 原版由 mosdns 自身定时拉取；本实现只读当前已落盘的数据 |
| AdGuard 规则在线管理与更新 | 只读取本地 `config.json` 与 `.rules` 文件 |
| `prefer_ipv4` / `prefer_ipv6` | 原版这两个开关也是 A/B 未启用；启动时会打印告警 |
| requery 夜间重查（`nov4`/`sv4` 列表生成） | 本实现改为**实时学习**，见 8.3 |

### 8.3 已知差异（需要知情）

1. **自学习是实时的，原版是定时的（差 10 小时级）。**
   原版 `domain_output` 的 `dump_interval: 36005`（≈10 小时）到点才把累积的域名整批
   POST 进在线规则集（`domain_set_url`），另外每天还有一次 `requery`
   （`interval_minutes: 1440`：save 5 层缓存 + 5 张学习表 → flush → 以 10 QPS 重查
   `gen/top_domains.txt` 里约 3700 个域名，实测一轮 6 分 14 秒）。
   本实现在判定当次即写入内存，**下一次查询立即生效**（实测：首查后立刻 `marks` 已置位），
   落盘 60 秒一次。所以不需要那个定时任务，也不会出现"每天清一次缓存"的冷启动期。
   代价见下一条。

2. **学习列表按「种子 + 自有增量」加载。**
   每次启动先导入 `/Applications/dnsdk/data/gen-seed`（出厂快照），再加载 `state/gen`
   （本程序上次运行的结果），两者取并集。因此重跑 `init-data.sh` 更新种子后重启，
   就能把 mosdns 期间学到的东西合并进来。运行期不会回写 `data/` 或 `/Applications/mosdns`。

3. **AdGuard 规则文件权限。**
   源目录里 `adguard/259df415-*.rules` 是 `0600 root`。`install.sh` 以 root 运行并调用
   `init-data.sh`，所以首次安装会自动带上全部 3 个规则文件；只有绕过 install.sh 用普通用户
   手动复制时才会漏掉那一个，此时日志会告警：
   `adguard: 0 rules parsed from .../data/adguard`。补齐后实测为 `adguard=95`，与 mosdns 一致。

4. **非法 qname 不再写入学习列表。**
   DNS 允许 label 内出现任意字节，原版会把这些畸形字符串原样写进 `*rule.txt`。
   本实现增加了主机名合法性校验（ASCII 字母数字 + `.` `-` `_`，长度 ≤ 253），非法者只响应不学习。

5. **`[log] level` 真正生效。**
   原版有该配置项但本实现最初未接入，现已按 `error/warn/info/debug/trace` 过滤。

6. **`记忆无V4`（nov4）只在「未命中分类」路径学习。**
   原版在 `sequence_local`、`forward_1` 等**所有** A 路径上都会写 `gen/nov4rule.txt`
   （条件 `qtype 1 && !resp_ip 0.0.0.0/0`）。本实现在「未命中 → 先查国外 ECS → 再查国内 → 仍然没有 A 记录」
   这条路径上写（`classify_unknown_v4`），直连路径（`local_lookup`）不写。
   差别只在于：一个 geosite_cn 域名如果国内 DNS 返回空，原版会记住，本实现下次再查一次。
   另外超时/网络错误**不会**被学成"永久无 V4"（原版同样不会，因为根本没走到那一步）。

7. **特殊域名（sv4 / `Route::Empty`）恒为空。**
   读取侧（mark 4 → 返回空 NOERROR）是完整的，但原版唯一的写入点在
   `sequence_ipv4_cnfakeon`（`forward_1.yaml:104-111`，条件是"国外有 IP 但非 CN IP"），
   而那条路径依赖未启用的 mihomo `:1053`，本实现有意没有移植。加上种子 `sv4rule.txt` 为 0 字节，
   所以 `MARK_SV4` 永远不会置位、`Route::Empty` 不可达。**不是 bug，是移除 cn_fakeip 的连带结果。**

8. **`cnfakeipfilter`（mark 10）不再加载。** 0.1.8 起 `rule/cnfakeipfilter.txt` 连读都不读了：
   没有任何路由分支读 mark 10，面板上那一行计数只是噪音。mark 编号保留（常量仍在），
   所以 mark 位图仍与原 `rule_set.yaml` 一一对应。

9. **学习条目有有效期（`[learn] ttl_days`，默认 7 天），原版靠每天重建。**
   每条记忆带一个学习日期，超过 TTL 后在**下次被访问时被忽略一次**，重新走一遍
   `Classify`（1~2 轮上游）再刷新日期。这样不需要定时任务、不需要清缓存，
   就能纠正「CDN 已搬到国内」「后来加了 IPv6」「当年没有 A 记录」这类过期判断。
   静态列表（whitelist/blocklist 等）没有日期，永不过期。
   落盘写成 `full:name #d=<day>`，`#` 后面是注释，文件仍是 mosdns 兼容格式；
   没有注释的旧文件按「今天」起算。超过 `4 × ttl_days`（且不少于 30 天）的条目在启动与落盘时清掉，
   列表不会无限膨胀。WebUI 的「记忆」计数只统计**仍然有效**的条目。

10. **UDP 应答按客户端的 EDNS bufsize 截断并置 TC=1。** 没有 OPT 记录时按 RFC 6891 用 512，
    上限卡在 4096（我们的收包缓冲）。超出时从 additional → authority → answer 依次丢记录，
    直到放得下；丢过东西就一定置 TC，让客户端改用 TCP 重试。
    0.1.7 之前不做截断，大应答（DNSSEC、多记录）会被分片甚至丢弃，客户端表现为**超时**。

---

## 9. 验证数据

对拍方法：从原版 `gen/top_domains.txt`（8572 条真实访问记录）随机抽样，
对每个域名分别向 legacy `:53` 与本实现 `:5354` 发 A / AAAA 查询，比较 rcode 与答案集合。

### 9.1 抽样对拍（400 域名 × 2 类型 = 800 条）

| 类型 | 样本 | 完全一致 | 不一致 | 一致率 |
|---|---|---|---|---|
| A | 400 | 384 | 16 | 96.00% |
| AAAA | 400 | 360 | 40 | 90.00% |
| **合计** | **800** | **744** | **56** | **93.00%** |

56 条差异的构成：

| 类别 | 条数 | 说明 |
|---|---|---|
| FakeIP 轮换 | 18 | FakeIP 每次查询分配新地址，两次结果必然不同，非差异 |
| CDN 多 IP 轮换 | 27 | 同一域名两次查询返回不同边缘节点（阿里/移动 DNS 常态） |
| rcode 不同 | 11 | 缓存状态与学习时序差异，见 8.3 第 1 条 |

**剔除 FakeIP 与 CDN 轮换后，实质差异 11/800 = 1.4%。**

### 9.2 冷缓存逻辑一致性

对从未查询过的随机子域，两边结果逐一对比（排除缓存干扰）：

| 查询 | legacy | dnsdk |
|---|---|---|
| `zz<ts>.edge.mountaintoys.cn` A | NXDOMAIN | NXDOMAIN |
| `zz<ts>.edge.mountaintoys.cn` AAAA | NXDOMAIN | NXDOMAIN |
| `zz<ts>.baidu.com` A | NXDOMAIN | NXDOMAIN |
| `zz<ts>.baidu.com` AAAA | NXDOMAIN | NXDOMAIN |
| `zz<ts>.katabump.fr` A | NXDOMAIN | NXDOMAIN |
| `zz<ts>.katabump.fr` AAAA | NOERROR | NOERROR |

6/6 一致。注意最后一行：AAAA 的 NOERROR 是原版 `process_v6.yaml` 里 `reject 0` 的显式行为
（表外域名无 v6 地址时把上游 rcode 改写为 NOERROR），本实现已按此复刻。

### 9.3 规则加载

```
rules loaded in 27ms: blocklist=52 adguard=0 ddnslist=0 greylist=94 whitelist=108
realiplist=1 cnfakeipfilter=15 cuscn=0 geosite_nocn=27411 cusnocn=1289
geosite_cn=110177 geoip_cn=3679 direct_ip=1
```

`adguard=0` 与 `ddnslist=0`、`cuscn=0` 均为数据本身为空/权限所致，与原版一致
（`ddnslist.txt` 0 字节，`cuscn` 两个来源均 `enabled: false`，adguard 见 8.3 第 3 条）。
补齐 `data/adguard/` 并以 root 运行后，实测为 `adguard=95`，与 mosdns 一致。

---

## 10. 配置

`config/config.toml` 全部字段：

```toml
[log]
level = "info"                       # error | warn | info | debug
file  = "state/dnsdk.log"        # 空字符串 = 只输出到 stderr

[api]
listen = "127.0.0.1:9099"            # 与原 mosdns API 同端口（互斥运行，不冲突）

[server]
# 只监听回环：本机解析器 = 127.0.0.1，sing-box nodedns = 127.0.0.1:7777。
# 不监听 0.0.0.0，所以 macOS 应用防火墙不会再弹「接受传入网络连接」。
listen = ["127.0.0.1:53", "[::1]:53"]
node_listen = ["127.0.0.1:7777", "127.0.0.1:8888", "127.0.0.1:2222"]  # 只查 domestic
foreign_listen = ["127.0.0.1:3333"]      # 调试口，强制走 foreign（见 §5.2），留空即关闭
foreign_ecs_listen = ["127.0.0.1:4444"]  # 调试口，强制走 foreign_ecs（带 ECS），留空即关闭
tcp_idle_secs = 60
udp_recv_buffer = 1048576

[rules]
dir = "/Applications/dnsdk/data"         # 自持数据目录，由 init-data.sh 初始化
srs_config  = ["srs/geositecn.json", ...]    # 订阅规则集描述文件（内部路径相对 dir）
txt_whitelist / txt_greylist / ...           # 手工文本列表
txt_hosts = []                               # 原配置未挂载 hosts，保持一致
adguard_dir = "adguard"
learn_dir      = "state/gen"                 # 本实现写入，重启后自动恢复
seed_learn_dir = "/Applications/dnsdk/data/gen-seed"  # 每次启动导入，用于合并外部成果

[upstream.domestic]                  # 与原 upstream_overrides.json 中 enabled 项一致
addrs = ["udp://2400:3200::1", "udp://211.136.192.6", "udp://2409:8057:2000:2::8"]

[upstream.foreign]                   # DoH over SOCKS5
socks5 = "127.0.0.1:7887"
addrs  = ["https://1.1.1.1/dns-query", "https://8.8.8.8/dns-query"]

[upstream.foreign_ecs]               # 仅 leak_mode = false 时使用
socks5 = "127.0.0.1:7887"
ecs    = "2408:8888::8"
addrs  = ["https://8.8.8.8/dns-query"]

[upstream.fakeip]
addrs = ["udp://127.0.0.1:53533"]    # sing-box direct 入站

[cache]
size = 100000
lazy_ttl_secs = 259200               # 3 天
dump_file = "state/cache.dump"
dump_interval_secs = 36000           # 10 小时

[learn]
ttl_days = 7                         # 学习条目有效期；过期后被忽略一次并重新判定

[switches]                           # 与 rule/switch*.txt 的当前值一致
block_invalid = true      # switch1
leak_mode = true          # switch3（A=兼容模式，B=安全模式）
block_soa_ptr_https = true # switch5
block_aaaa = false        # switch6
adguard = true            # switch7
prefer_ipv4 = false       # switch8（未实现，仅告警）
prefer_ipv6 = false       # switch10（未实现，仅告警）
cache = true              # switch13
route_learning = true     # 自学习总开关
```

开关可在 WebUI 上直接切换，立即生效，**但不回写配置文件**（重启后恢复配置值）。
若要持久化，改 `[switches]` 后重启，或调用 `POST /api/rules/reload` 之前先改配置。

上游的增删**会**持久化，但写在独立的 `[upstream] override_file`（默认 `state/upstreams.json`），
`config.toml` 保持原样不被改写。该文件存在时其成员列表覆盖 `addrs`；删除它即回到 `config.toml`。
（WebUI 的「恢复 config.toml」按钮等价于删除该文件。）

---

## 11. WebUI

<http://127.0.0.1:9099/>（测试实例 `:9098`）。纯原生 JS，无构建步骤、无 CDN 依赖。
界面为暖色浅灰底 + 陶土色强调的排版风格，右上角可切换亮/暗模式（默认跟随系统，
选择记在 `localStorage` 的 `dnsdk.theme`）。

| 区块 | 内容 |
|---|---|
| 顶部 | 版本、进程启动时间（墙钟）、已运行时长、内存峰值、最后刷新时间、亮/暗切换 |
| 统计卡 | 总查询、QPS、缓存命中、平均耗时、代理、直连、屏蔽、无应答、上游失败、缓存条目；数值变化时会闪一下陶土色 |
| 卡片下钻 | 代理 / 直连 / 屏蔽 / 无应答 / 缓存条目 五张卡可点，弹出明细表（域名、类型、应答、次数、最近一次、动作、上游，按类裁列），见 §11.4 |
| 开关 | **7 个**，点击即切（`POST /api/switches`） |
| 上游 | 每个成员的 总查询 / 成功 / 失败 / 平均 / **采用占比**，可直接增删 |
| 规则集 | 各集合条目数，学习列表高亮 |
| 分流调试 | 输入域名 → 命中集合 pills、v4 走向、mark 位图，附 mark 编号→标签对照 |
| 热点域名 | 本次运行累计 top 20；点域名直接跳到日志页搜它。表本身上限 **2 万条**，满了就把计数减半并丢掉计数为 1 的长尾（CDN 随机子域），所以长期运行不会无限涨 |
| 最慢查询 | 耗时 ≥ 20 ms 的查询，按耗时由高到低，保留最慢 200 条；点域名跳日志页 |

日志单独一页：<http://127.0.0.1:9099/logs>（面板顶部「查询日志」进入，见 §11.3）。

界面上只列**真正生效**的开关。`cn_fakeip`（switch9）已从配置与界面移除：
原配置里它用来在 `sequence_ipv4_cnfakeon` / `cnfakeoff` 两条路径间切换，实际值是 `A`（关闭），
`cnfakeon` 那条依赖未启用的 mihomo `:1053`，所以本实现只移植了 `cnfakeoff` 路径。
`prefer_ipv4` / `prefer_ipv6`（switch8/10）在原版也是 A/B 未启用，保留字段但启动时告警、界面不提供。

顶部「内存峰值」取的是 `getrusage(RUSAGE_SELF).ru_maxrss`（进程生命周期内的**最高**常驻内存），
不是瞬时值；DNS 服务启动加载完规则后基本就稳定在这个量级。

**刷新节奏**：整页每 **30 秒**刷新一次（这是排障面板，不是监控大屏，平时并不常开）。
切回前台标签页会立即刷一次；右侧中央的圆形按钮可以随时手动拉取。
顶部「更新 hh:mm:ss」是最后一次成功拉取统计的时间。

### 11.1 在界面上增删上游

底部一行：选组（国内 / 国外 / 国外 ECS / FakeIP）→ 填地址 → 添加；表格每行右侧「删除」
会**弹窗二次确认**（显示组名与完整地址，确认后才生效，`Esc` 或点遮罩取消）。
改动立即生效，无需重启。

- 地址写法与 `config.toml` 一致：`udp://223.5.5.5`、`tcp://8.8.8.8`、`https://dns.google/dns-query`。
  写入前会归一化（`udp://2400:3200::1` → `udp://[2400:3200::1]:53`），
  所以界面上显示什么、删除时就匹配什么。
- 每个组至少保留 1 个上游（`foreign_ecs` 例外，清空即停用该组，回落到 domestic）。
- `concurrent` / `timeout_ms` / `socks5` / `ecs` 仍取自 `config.toml`，界面只管成员列表。
- 重建组会**清零该组的成功/失败/耗时计数**（新成员从 0 开始），这是预期行为。
- 持久化文件形如：

  ```json
  { "groups": { "domestic": ["udp://[2400:3200::1]:53", "udp://211.136.192.6:53"] } }
  ```

  只记录被改动过的组；没有改动的组不出现，仍走 `config.toml`。

### 11.2 上游表格各列的含义（重要）

同组内是**并发竞速**：一次查询同时发给前 `concurrent` 个成员，谁先返回有效答案就用谁，
**其余立即中止**（`JoinSet::abort_all()`）。所以四个计数器的含义必须分清：

| 列 | 含义 | 何时 +1 |
|---|---|---|
| 总查询 | 派发次数 | 任务**开始**时（含之后被中止的） |
| 成功 | 拿到可用应答 | 应答解析成功、id 校验通过 |
| 失败 | 明确失败 | 超时 / 网络错误 / 应答非法 |
| 平均 | 成功者的平均耗时 | 仅统计成功的那部分 |
| 采用 | 被采用的占比 = 采用次数 ÷ 总查询 | 该成员的答案真的返回给了客户端 |

因此 **「成功 + 失败」小于「总查询」是正常的**，差额就是被更快成员中止的次数。

典型现象：`udp://[2400:3200::1]`（阿里 IPv6，实测 ~495 ms）在 3 路并发里永远是最慢的那个，
所以总查询一路增长、成功/失败始终为 0、采用率 0.0%，平均耗时显示 `—`。
**它并没有「没有数据」，而是一次都没跑完。** 如果不想让它白占一路并发，直接在界面删掉即可。

反过来，某一行 总查询 = 0 才是真的「从未被查询」——例如这段时间没有任何国外域名解析，
`foreign` 组的成员就一直是 0。

API 端点：

```
GET  /                     WebUI 面板
GET  /logs                 查询日志页（带搜索）
GET  /api/stats            统计 + 开关 + 学习计数 + RSS + 启动时间
GET  /api/logs?limit=N&q=  查询日志（环形缓冲 5000 条，q 为服务端过滤）
GET  /api/top?limit=N      热点域名
GET  /api/slow?limit=N     最慢查询（耗时 ≥ 20ms，已排序，最多 200 条）
GET  /api/domains?kind=    卡片下钻：proxy|direct|block|noanswer，按日志缓冲聚合
GET  /api/cache/list      缓存内容（域名 / 类型 / 剩余 TTL / 来源上游）
GET  /api/rules            规则集条目数
POST /api/rules/reload     重载全部规则（不重启进程）
GET  /api/switches         当前开关
POST /api/switches         切换开关  {"name":"adguard","value":false}
POST /api/cache/flush      清空缓存
POST /api/cache/save       立即落盘缓存
GET  /api/upstreams        上游成员统计（tries/ok/fail/adopted）+ 组信息
POST /api/upstreams        增删上游  {"op":"add|delete|restore","group":"domestic","addr":"udp://223.5.5.5"}
POST /api/upstreams/reset  重置全部上游连接池（等同自愈动作）
GET  /api/match?name=xxx   单域名分流诊断
```

```console
$ curl -s -X POST http://127.0.0.1:9099/api/upstreams \
    -H 'content-type: application/json' \
    -d '{"op":"delete","group":"domestic","addr":"udp://[2400:3200::1]:53"}'
```

`/api/match` 是排查分流问题最快的入口：

```console
$ curl -s "http://127.0.0.1:9099/api/match?name=itunes.apple.com"
{"marks":20480,"name":"itunes.apple.com","route_v4":"Fakeip/14","tags":"记忆代理|订阅代理"}
```

`marks: 20480` = `2^11 | 2^14`，即 mark 11（记忆代理）与 mark 14（订阅代理）。
`route_v4: Fakeip/14` 表示由 mark 14 驱动走 FakeIP —— 与 legacy 判定一致。

### 11.3 查询日志页（`/logs`）

面板顶部的「查询日志」进入，独立一页。日志环形缓冲 **5000 条**（约 600 KB 内存），
按时间倒序，最新在最上面。

| 元素 | 行为 |
|---|---|
| 搜索框 | 对 **域名 / 应答 IP / 命中集合 / 动作 / 上游** 做不区分大小写的子串匹配，**在服务端过滤**（所以能搜到整圈缓冲，不只是屏幕上那几十行）；输入后 220 ms 自动查询。搜 `250.0.27` 能一次列出所有被 FakeIP 的域名 |
| 高亮 | 域名里命中的片段用陶土色底标出 |
| 快捷筛选 | 全部 / 代理 / 直连 / 屏蔽 / 缓存 / 无应答 —— 纯前端过滤，点即生效，不再发请求 |
| 计数 | 右上角「匹配 M 条 / 缓冲共 N 条」 |
| 调试 | 每行右侧「调试」跳到面板的分流调试，自动带上该域名（`/?q=<域名>`） |
| 分页 | 默认 300 行，「显示更多」逐级 300 → 1000 → 5000 |
| 刷新 | 空闲时每 30 秒自动刷新；**有搜索词或选了筛选时不自动刷新**（免得正在读的行被抽走），右侧圆钮随时手动刷新 |

**「应答」列**是这次新增的重点：mosdns 的 WebUI 能看到查询回了哪些 IP，本实现原来只有
「动作 / 上游」，看不出实际返回了什么。现在每条日志都记下应答里的 **前 3 个 A/AAAA 地址**，
多出来的写成 `250.0.27.21 (+2)`；被屏蔽、无应答的行显示 `—`（不写 `(+0)`）。
这样 FakeIP（`250.x`）、真实代理地址、直连地址一眼可分：

| 看到什么 | 说明 |
|---|---|
| `250.0.27.21` | FakeIP，流量由 sing-box 接管 |
| `107.189.8.124` + 动作「代理(真实IP)」 | 经 socks5 到国外上游取回的真实地址 |
| 公网 IPv4/IPv6 + 动作「直连」 | 国内上游直接给的真实地址 |
| `—` + 动作「屏蔽类型 / 广告屏蔽 / 黑名单」 | 没有应答，按规则拒绝 |


键盘：`/` 聚焦搜索框，`Esc` 清空。URL 支持深链 `/logs?q=itunes`（面板「热点域名」点域名就是这个链接）。

`q` 走服务端的原因：缓冲 5000 行，前端只拿到 300 行的话搜索会漏掉更早的记录。

### 11.4 卡片下钻与最慢查询

**卡片下钻**：统计卡里「代理 / 直连 / 屏蔽 / 无应答 / 缓存条目」五张可点（标签后面有个 `›`），
弹出明细表。按**域名 + 类型**聚合（同一域名查 A 和 AAAA 算两行），列出 次数 / 最近一次时间 /
动作 / 上游 / 应答，按次数倒序。**每类只显示有意义的列**，空列不占地方：

| 下钻 | 列 |
|---|---|
| 代理 | 域名 · 类型 · 应答 · 动作 · 上游 · 次数 · 最近 |
| 直连 | 域名 · 类型 · 应答 · 动作 · 上游 · 次数 · 最近 |
| 屏蔽 | 域名 · **类型** · 动作 · 次数 · 最近 |
| 无应答 | 域名 · 类型 · 动作 · 次数 · 最近 |
| 缓存条目 | 域名 · 类型 · 应答 · 剩余 TTL · 来源上游 |

屏蔽类不给「应答」和「上游」：被拒的查询根本没有应答、也没问过上游，摆两列 `—` 只是噪声。
反过来它必须有**类型**列——同一个域名 `A` 走直连、`AAAA` 被记忆成「无记录」是常态，
不写类型就不知道这条屏蔽到底拦的是什么查询（典型如 `HTTPS` 类型被 `block_soa_ptr_https` 拦掉）。

「缓存条目」的剩余 TTL 过期后显示「过期 N 秒 / 过期 1.1 小时」（陶土色），这类条目仍可能被
stale 命中（`lazy_ttl_secs` 窗口内），所以不隐藏。


**计数口径**：卡片上的数字是**本次运行累计**（原子计数器，永不衰减）；弹窗里的表是
**从 5000 条日志缓冲里聚合**出来的，所以副标题会写「日志覆盖 M 次 / 本次运行累计 N 次」。
运行时间够长、查询量超过 5000 之后 M 会小于 N，这时还会追加「更早的已滚出缓冲」。

> 为什么不用累计计数器直接聚合：那需要再维护一份 `HashMap<域名, 次数> × 5 类`，
> 内存随域名数无上限增长（见 §8.2 的 `top` 问题）。日志缓冲本来就是有界的，
> 复用它既够用又不会泄漏。

**最慢查询**：只记录 `ms ≥ 20` 的查询，按耗时降序，最多保留 200 条。
它是独立于日志缓冲的一份小结构，所以即使某个慢查询已经被日志环挤出去，这里仍然留着。
满了以后**比现有最慢还快的会被直接丢弃** —— 这个面板回答的是「什么一直很慢」，
不是「刚才发生了什么」，后者去 `/logs` 看。

阈值与容量是常量（`src/engine.rs` 的 `SLOW_MS` / `SLOW_CAP`），改完重新编译即可。

---

## 12. 运维

### 12.1 数据自持与来回切换

dnsdk 运行期只读 `/Applications/dnsdk/data/`，不触碰 `/Applications/mosdns`。
两个程序各自维护自己的学习列表，互不干扰：

| | 规则与订阅集 | 学习列表 | 缓存 |
|---|---|---|---|
| mosdns | `/Applications/mosdns/cus/mosdns/{rule,srs,adguard}` | `.../gen/` | `.../cache/` |
| dnsdk | `/Applications/dnsdk/data/{rule,srs,adguard}` | `/Applications/dnsdk/state/gen/` | `/Applications/dnsdk/state/cache.dump` |

**来回切换的代价**：两边独立学习，切换期间对方新学到的域名不会自动同步。
表现是切回后个别域名首次访问会重新走一次上游判定（多几毫秒），不影响正确性。

**想把 mosdns 期间积累的成果带过来**，按顺序执行：

```bash
sudo ./deploy/init-data.sh      # 把 mosdns 当前的 rule/ srs/ gen/ 单向同步到 /Applications/dnsdk/data
sudo ./deploy/install.sh        # 重启即合并进学习列表（seed 每次启动都会导入）
```

`init-data.sh` 用的是 `rsync -a` 且**不带 `--delete`**：你在 `data/` 里新增的规则不会被删，
但**同名文件会被 mosdns 的版本覆盖**。若你在 dnsdk 侧改过 `whitelist.txt` 之类的文件，
先备份再同步。

两个程序不要同时运行（都绑 `:53`，互斥）。

### 12.2 日常运维

**日志**：`state/dnsdk.log`，按 `[log] level` 过滤，同时输出到 stderr
（LaunchDaemon 下另存于 `state/stderr.log`）。

**自愈**：`watch.rs` 每 2 秒采样一次 `getifaddrs` 指纹与系统时钟/单调时钟差值：

- 指纹变化（换 Wi-Fi、插拔网线、VPN 起停）→ 1.2 秒去抖后重置全部上游连接池
- wall clock 比 monotonic clock 多走 15 秒以上 → 判定为休眠唤醒 → 立即重置

重置只重建 socket，不清缓存、不清学习列表、不影响统计。

**状态文件**：

| 文件 | 说明 | 可删除 |
|---|---|---|
| `state/cache.dump` | 缓存快照 | 可（删了只是冷启动） |
| `state/gen/*rule.txt` | 自学习列表 | 可（删了会从 `seed_learn_dir` 重新导入） |
| `state/*.log` | 日志 | 可 |

**修改配置后**：改 `config.toml` 需重启；只改规则文件则调 `POST /api/rules/reload` 即可。

---

## 13. 故障排查

| 现象 | 排查 |
|---|---|
| 装完没网 | `sudo launchctl print system/com.dnsdk.service \| head -30` 看状态；`tail -50 /Applications/dnsdk/state/dnsdk.log`；立即回退 `sudo ./deploy/uninstall.sh` |
| 所有域名都不通 | 确认 sing-box 在跑：`nc -zvu 127.0.0.1 53533`（FakeIP 依赖它） |
| 国外域名返回真实 IP 而非 250.x | `curl ".../api/match?name=<域名>"` 看 marks；若命中 8（白名单）或 16（geosite_cn）则属正常直连 |
| 国外域名全部超时 | 检查 SOCKS5 `127.0.0.1:7887` 是否可用；`curl .../api/upstreams` 看 foreign 组 fail 计数 |
| 去广告失效 | `grep adguard /Applications/dnsdk/state/dnsdk.log`；若报 Permission denied，确认以 root 运行 |
| 部分站点打不开但 `dig` 看着正常 | 检查 answer 的 owner name 是否等于查询名（`dig A <域名> \| grep 'IN.*A'`）。owner 与查询名不符时解析器会丢弃该记录 —— 0.1.1 已修复，0.1.0 存在此缺陷 |
| 学习列表异常膨胀 | 关掉 `route_learning` 开关；或检查是否有客户端在发畸形 qname（现已默认拒绝） |

---

## 14. 二次开发

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release          # 零警告
rustup component add clippy    # 可选，装上后可跑 cargo clippy --release
./target/release/dnsdk --config config/test.toml
```

依赖全部为纯 Rust（除 `libc`），无 C 工具链要求：

`tokio`、`hickory-proto`（DNS 报文）、`reqwest`（rustls + socks）、`flate2`、
`arc-swap`、`serde`/`toml`/`serde_json`、`ipnet`、`socket2`、`regex`、`libc`、`rand`。

`[profile.release]` 已开 `lto = "thin"`、`codegen-units = 1`、`panic = "abort"`、`strip = true`。

---

## 致谢

这个项目不是从零发明的，分流规则、配置结构、乃至很多「为什么这么写」的判断，都来自别人的工作：

- [**yyysuo/mosdns**](https://github.com/yyysuo/mosdns) —— **本项目的直接来源**。本机的
  `cus/mosdns/{config_custom.yaml, sub_config/*}` 就是这套定制配置，dnsdk 的 `domain_mapper`
  语义、`sub_config` 分序、学习列表（记忆直连/代理/无V4/无V6）、`:7777/:8888/:2222` 三个节点解析口、
  乃至「表外域名先带 ECS 查 8.8.8.8」这类细节，全部是对它的逐行复刻。没有这份配置就没有 dnsdk。
- [IrineSistiana/mosdns](https://github.com/IrineSistiana/mosdns) —— 原版 DNS 转发器，插件模型与
  `sequence` / `domain_mapper` / `cache` 的设计出处。
- [SagerNet/sing-box](https://github.com/SagerNet/sing-box) —— FakeIP 服务与 SOCKS5 出站，
  dnsdk 只做 DNS 判定，真正的地址分配与出站都在它这里。
- [MetaCubeX/meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat) —— `.srs` 规则集来源，
  `deploy/fetch-data.sh` 默认就下载它的 sing 分支。
- [yyysuo/firetv](https://github.com/yyysuo/firetv) —— AdGuard 的 `httpdns` 规则列表。
- [AdGuard](https://adguard.com/kb/general/ad-filtering/create-own-filters/) —— 规则语法与过滤列表格式。

以及所有在维护 geosite / geoip / 广告过滤列表的志愿者——规则集才是这类工具真正值钱的部分。

---

## 附：变更记录

### 0.1.9（2026-12-08）

**恢复原版 `:4444` 调试口。**

1. 新增 `Entry::ForeignEcs` 与配置项 `[server] foreign_ecs_listen`（默认 `["127.0.0.1:4444"]`）。
   跳过全部规则直接查 `foreign_ecs` 组（`https://8.8.8.8/dns-query` + ECS `2408:8888::8`，
   socks5 `:7887`），对应原版 `sub_config/forward_nocn_ecs.yaml` 的 `sequence_google_node`。
   原版写的是 `:7891`（另一个 socks 入站），但本机 sing-box 只开了 `:7887`，直接照抄会一直失败。
2. 缓存命名空间 3，与 `:3333`（2）分开，调试结果不会互相覆盖，也不会污染主入口的 FakeIP。
3. 动作记为 `代理(真实IP·ECS)`、命中集合 `强制国外(ECS)`；`foreign_ecs` 组被删或禁用时
   自动退回 `foreign`，端口不会变成黑洞。
4. 测试 29 个（命名空间断言扩到 4 个入口，新增一条「仓库里的 config.toml 能被解析」）。
5. 公开前补上免责声明与致谢（yyysuo/mosdns 是本项目的直接来源）。

### 0.1.8（2026-12-08）

**按审查报告的 P1/P2 清单收尾。**

1. **锁中毒不再放大成雪崩（P1-1）。** `cache.rs` 9 处、`engine.rs` 2 处 `.lock().unwrap()`
   改为 `unwrap_or_else(|e| e.into_inner())`。此前只要有一个线程持锁时 panic，
   Mutex 就进入 poisoned 状态，**之后每个查询都会在 unwrap 处 panic**，launchd 会反复重启。
   现在一次 panic 最多影响它自己那一帧。
2. **热点域名表加上限（P1-3）。** `TOP_CAP = 20_000`。满了以后把所有计数减半、
   丢掉仍是 1 的长尾（CDN 随机子域），一次 O(n) 遍历代替全量排序。
   排名几乎不变（热门域名仍是 25 而新域名是 1），内存不再无界增长。
3. **UDP 应答按 EDNS bufsize 截断并置 TC（P1-2）。** 新增
   `dnsmsg::udp_payload_limit()`（无 OPT → 512，上限 4096）与 `encode_truncated()`
   （additional → authority → answer 依次丢，丢过就置 TC=1）。此前大应答被分片/丢弃，
   客户端只会**超时**，永远不会改用 TCP。
4. **清掉 `cnfakeipfilter` 死加载（P2-1）。** `txt_cnfakeipfilter` 配置项与
   `add_list` 调用一并删除，面板不再有那行看不懂的数字；mark 10 的常量保留，
   mark 位图仍与原 `rule_set.yaml` 对齐。sv4 读取侧保留并在 README 写明恒空（P2-2）。
5. 测试增至 28 个（截断 3 条、热点域名上限 1 条）。
6. 审查报告 P2-3/P2-4/P2-5（evict 采样、UDP 并发上限、TCP pipelining）按报告建议不做。

### 0.1.7（2026-12-08）

**界面能看到「查回了哪些 IP」了。**

1. **审计日志记录应答地址。** `LogEntry` 新增 `answers` 字段，由 `engine::answers_text(&Message)`
   生成：取应答里前 **3 个** A/AAAA，用 `, ` 连接，多于 3 个时追加 `(+N)`；无应答返回空串
   （不会写出 `(+0)`）。三个写日志点（`serve_hit` / `reject` / `finish`）统一填这个字段。
   屏蔽与无应答行为空，前端显示 `—`。
2. **查询日志页新增「应答」列**（域名右边），窄屏也保留：窄屏改为隐藏 类型 / 命中集合 / 上游。
   搜索框现在也匹配应答地址，`250.0.27` 一次列出所有 FakeIP 域名。
3. **卡片下钻新增「类型」列并按类裁列。** 屏蔽 / 无应答两类的列是
   域名 · 类型 · 动作 · 次数 · 最近（不给「应答」「上游」：被拒的查询两者都没有）；
   代理 / 直连两类多了「应答」。聚合键从 `域名` 改为 `域名 + 类型`，
   所以 `example.com A` 与 `example.com AAAA` 会分开计数。
4. **缓存列表带出应答。** `cache::Row` 增加 `answers`，`rows()` 解码快照报文后复用
   `answers_text`，于是「缓存条目」下钻能看到缓存里存的到底是哪个地址。
5. **最慢查询表**在域名下方以 11.5 px 灰字补一行应答，慢在哪、回的是什么一起看。
6. **恢复 `:3333` 调试口**（原版 `forward_nocn.yaml` 的 `udp_google`/`tcp_google`）。
   `Entry` 从两个变三个（`Main` / `Node` / `Foreign`），`foreign_listen` 为空即不 bind。
   `Entry::ns()` 统一给出缓存命名空间（0 主入口 / 1 节点 / 2 调试），
   否则调试口拿到的真实 IP 会覆盖主入口同名域名的 FakeIP 缓存。
7. 测试增至 24 个（新增应答搜索、入口命名空间各一条）。

### 0.1.6（2026-12-08）

**最慢查询面板 + 统计卡下钻。**

1. **最慢查询。** `SlowLog`（`src/engine.rs`）：只收 `ms ≥ 20` 的查询，按耗时降序插入，
   上限 200 条，满了以后更快的直接丢弃。写入点收敛到 `Engine::record()`，日志环与慢列表
   永远同源。面板放在「热点域名」下面，点域名跳 `/logs?q=`。
2. **统计卡下钻。** 代理 / 直连 / 屏蔽 / 无应答 / 缓存条目五张卡可点，弹出明细表。
   新增三个接口：`/api/domains`（按日志缓冲聚合）、`/api/cache/list`（缓存内容 + 剩余 TTL）、
   `/api/slow`。弹窗副标题同时给出「日志覆盖」与「累计」两个数，避免把有界缓冲当成全量。
3. **修正「直连」计数口径。** `foreign_lookup`（mark 9 与非 A/AAAA 的国外解析）原来累加
   `realip`，导致「直连」卡把经 socks5 取回的真实地址也算进去。现在单独计入 `realip_proxy`，
   `/api/stats` 新增 `proxy`（= FakeIP + 真实 IP 代理）与 `realip_proxy`，「代理」卡改用 `proxy`。
4. `cache::rows()` 暴露缓存快照；`LogRing::rows()` 返回 owned 行，避免调用方持锁拼 JSON。
5. 测试增至 21 个（SlowLog 四条 + `action_kind` 映射一条）。

### 0.1.5（2026-12-08）

**日志能看出「这条答案是谁给的」+ 修正 foreign 的动作标签。**

1. **缓存命中带出原始上游。** `cache::Entry` 增加 `label` 字段，`insert()` 多收一个
   `label: &str`，`Hit` 增加 `pub label: String`；`serve_hit()` 把它写进审计日志。
   于是「缓存 / 缓存(过期)」两行不再是空白，而是显示当初拿到这条记录的服务器
   （如 `udp://211.136.192.6:53`）。落盘格式升到 `DRC2`（每条记录尾部追加标签），
   旧的 `DRC1` 文件**直接忽略**：它既没有标签也没有下面的模式位，读进来只会变成
   命中不了的死条目；缓存本身几分钟就能重建。
2. **`leak_mode` 进入缓存键。** 原版靠 `cache_all` 与 `cache_all_noleak` 两个独立实例
   保证「兼容模式」与「安全模式」的答案互不串用；本实现只有一个缓存，因此把
   `leak` 作为 `Key` 的一个字段（落盘时占用 ns 字节的 bit 4，格式长度不变）。
   以前切换 switch3 后仍可能拿到另一模式下的旧答案（比如安全模式里拿到 FakeIP）。
3. **`foreign` 组的动作标签由「直连」改为「代理(真实IP)」。** 这条路径经 socks5 上游
   取回**真实地址**，既不是 FakeIP 也不是直连，原来的标签会误导分流排查。
   日志页的「代理」快捷筛选按子串匹配，仍然能筛到它。
4. 测试增至 16 个（新增缓存标签往返、`DRC1` 丢弃、leak 隔离、stale 窗口边界等）。

### 0.1.4（2026-12-08）

**学习条目带有效期 + 只监听回环 + 对齐国外上游。**

1. **学习条目有 TTL（`[learn] ttl_days`，默认 7 天）。**
   `DomainSet` 的 `exact` 由 `HashSet<Box<str>>` 改为 `HashMap<Box<str>, u32>`，值是学习日
   （自 Unix 纪元起的天数，`0` 表示静态列表、永不过期）。`marks()` 用 `fresh_exact()` 判定，
   过期条目**被忽略一次** → 域名落回 `Classify` → 重新判定后 `record()` 刷新日期。
   零定时任务、零额外查询，只在域名真的被再次访问时才复验。
   落盘写成 `full:name #d=<day>`（`#` 后是注释，文件仍与 mosdns 兼容）；
   旧文件无注释按「今天」起算。超过 `4 × ttl_days`（不少于 30 天）的条目在启动与落盘时清理。
   WebUI 的「记忆」计数改为只统计仍有效的条目（`fresh_len()`）。

2. **只监听回环。** `listen = ["127.0.0.1:53", "[::1]:53"]`，
   `node_listen` 三个端口也改回 `127.0.0.1`。依据：`scutil --dns` 的解析器是 `127.0.0.1`，
   sing-box 的 `dns.servers[nodedns]` 是 `udp 127.0.0.1:7777`。副作用是 macOS 应用防火墙
   不再弹「接受传入网络连接」；代价是局域网设备不能用本机做 DNS。

3. **国外上游对齐原配置。** 去掉 `https://dns.google/dns-query`，
   改为 `1.1.1.1` + `8.8.8.8`，与 `sub_config/forward_nocn.yaml` 的 `foreign` 组
   （aliapi, concurrent 2）逐条一致。原配置里没有 dns.google，它是从 mosdns 的
   `upstream_overrides.json`（界面里的候选池）误抄进来的。

### 0.1.3（2026-12-08）

**WebUI 重做 + 上游可在界面上增删。**

1. **界面重做**：暖色浅灰底（`#faf9f5`）+ 陶土色强调（`#c96442`）、衬线标题、
   细线分隔的统计栅格，去掉原先的深色霓虹面板。
2. **顶部信息**：新增进程启动的墙钟时间（`12-08 03:46`），与运行时长、内存并列。
   数据来自 `/api/stats` 新增的 `started_at`（unix 秒）与 `version` 字段。
3. **亮/暗双主题**：右上角一键切换，首次访问跟随系统 `prefers-color-scheme`，
   选择记在 `localStorage`；配色全部走 CSS 变量，暗色为 `#262624` 底。
4. **上游增删**：
   - `Engine` 的四个组由 `Group` 改为 `ArcSwap<Group>` / `ArcSwapOption<Group>`，
     可在运行期整体替换，查询路径用 `load_full()` 取快照，无锁无阻塞；
   - 新增 `POST /api/upstreams`（`op = add | delete | restore`）；
   - 改动写入 `state/upstreams.json`（`[upstream] override_file`），
     `config.toml` 不被改写；删掉该文件或点「恢复 config.toml」即回到基线；
   - 地址入库前统一经 `parse_target` 归一化，保证「显示什么 = 删除什么」；
   - 每组至少保留 1 个成员（`foreign_ecs` 清空即停用）。

对应你提的例子：`udp://[2400:3200::1]` 平均 495 ms，在表格里点两次「删除」即可去掉，
再在底部选「国内」加一个 `udp://223.5.5.5`，即时生效并持久化。

**同日二次修订（可用性）**：

- 全站字号整体上调约 1.5 px（正文 15 px、表格 13.5 px），开关区改为每行 4 个，长标签不再截断；
- 顶部新增「更新 hh:mm:ss」与手动刷新按钮；统计数值变化时会闪一次陶土色，便于看出哪里在动；
- 顶部内存数字明确标注为「内存峰值」（`ru_maxrss` 本就是峰值，此前只写 MB 容易被误读为瞬时值）；
- 移除 `cn_fakeip` 开关（原本就没有任何代码读取它），界面只剩 7 个真开关；
- README §2 补充：`install.sh` 会自行 `bootout` 旧实例，**不需要先手动停止**。

**同日三次修订（改名 + 单位 + 脚本 bug）**：

- **项目改名为 `dnsdk`**：包名、二进制（`target/release/dnsdk`）、目录
  `/Applications/dnsdk`、服务 `com.dnsdk.service`、日志 `state/dnsdk.log`、
  界面标题与 `localStorage` 键（`dnsdk.theme`）、项目文件夹全部同步；
  `install.sh` 内置从 `/Applications/dnsrouter` 的一次性迁移，数据与学习列表不丢。
- **修复 `install.sh` 致命 bug**：`echo "… $OLD（未运行则跳过）"` 里变量后紧跟全角括号，
  macOS 自带的 bash 3.2 在 UTF-8 环境下会把括号的首字节并入变量名，
  配合 `set -u` 直接报 `OLD�: unbound variable` 并退出。
  现在脚本内所有变量一律写成 `${VAR}`；`init-data.sh` 里同类的 `$label（` 也一并修正。
  该错误发生在停用旧服务之前，所以不会造成 DNS 中断。
- **补全单位**：实时日志的耗时列由裸数字改为 `11 ms`（0 也能看出是 0 毫秒）；
  规则集标题标注「条目数」；上游平均耗时此前已是 `495.2 ms`。

**同日四次修订（刷新节奏 / 浮动按钮 / 上游计数 / 删除确认）**：

- **刷新改为 30 秒一次**（原为统计 2 s、日志 1.5 s、上游 6 s、规则 8 s）。这是排障面板，
  平时并不常开，没必要持续轮询；切回前台标签页会立即补刷一次。
- **刷新按钮改为右侧中央的浮动圆钮**（`position: fixed`），滚动时始终可见；
  为它预留了对称的 78 px 边距（≤1380 px 时生效），不会压住表格内容。
- **上游表新增「总查询」与「采用」两列**，并新增 `tries` / `adopted` 两个原子计数器：
  `tries` 在任务派发时 +1（含被中止的），`adopted` 仅在答案真正返回客户端时 +1。
  这解释了此前的疑问——阿里 IPv6 那条 `ok=0 fail=0` 不是没查，而是 495 ms 太慢，
  每次都被更快的成员中止（`abort_all`），从未跑完。详见 §11.2。
- **删除改为弹窗二次确认**：显示组名与完整地址，确认才生效，`Esc` / 点遮罩取消；
  `Enter` 不再等同于确认（避免误删）。「恢复 config.toml」同样走弹窗。

**同日五次修订（日志独立成页 + 搜索）**：

- **查询日志从面板拆出，独立成 `/logs` 一页**，面板顶部只留入口。原因是日志是排查时才看的东西，
  和统计/开关放在一起会把面板拉得很长，也没法给日志配一个够用的搜索框。
- **搜索框**：对 域名 / 命中集合 / 动作 / 上游 做不区分大小写的子串匹配，**在服务端过滤**
  （`/api/logs?q=`），所以能搜到整圈 5000 条缓冲，而不只是屏幕上那 300 行。
  配合「代理 / 直连 / 屏蔽 / 缓存 / 无应答」快捷筛选（纯前端，点即生效）与命中片段高亮。
- **缓冲由 2000 条提升到 5000 条**（约 600 KB），搜索覆盖更长的历史。
- 面板「热点域名」的域名可点，直接跳到 `/logs?q=<域名>`；日志页每行「调试」反过来跳回面板的
  分流调试（`/?q=<域名>`），两边互相打通。
- `/api/logs` 的返回结构从裸数组改为 `{total, matched, rows}`（前端只有本程序自己用，无兼容负担）。
- 顺手修掉 `match_json` 里 `%2E` 的临时替换：新增正规的 `percent_decode`，中文与空格也能正确解出。

### 0.1.2（2026-12-08）

**数据完全自持，运行期不再引用 `/Applications/mosdns`。**

此前 `[rules] dir` 直接指向 `/Applications/mosdns/cus/mosdns`，虽然只读，但两套程序
共用同一份规则目录，改一处会同时影响两边，学习列表也容易混淆。现在：

- 数据只存在一处：`/Applications/dnsdk/data/`（约 3.3 MB），
  含 `rule/` + `srs/` + `adguard/` + `gen-seed/`；**项目目录里不放运行数据**
- 新增 `deploy/init-data.sh`：从原目录**单向**复制，不修改源；不带 `--delete`，保留你新增的文件
- `install.sh` 首次安装时自动调用 `init-data.sh` 生成该目录（判定依据是缺少 `data/rule/`），
  并把归属改成调用者；重复安装时保留目标目录，不覆盖你改过的规则
- `.srs` 描述文件里的 `files` 是相对 `dir` 的路径（`srs/xxx.srs`），所以副本无需修改任何 json

**同时修复：学习列表在重启后丢失。**

`Learner` 启动时只从 `seed_learn_dir` 导入，没有加载 `learn_dir` 里本程序上次运行的结果，
导致每次重启都退回种子快照。现在按「先种子、后自有增量」的顺序加载，日志中可见：

```
seeded learned lists from /Applications/dnsdk/data/gen-seed
restored learned lists from state/gen
```

实测：学习 4 条 → 优雅退出落盘 1735 行 → 重启后仍为 1735，不再回退。

### 0.1.1（2026-12-08）

修复一处会导致**大量站点解析失败**的缺陷：

`strip_cname` 复刻 `cname_remover` 时只删除了 CNAME 记录，未把剩余 A/AAAA 记录的
owner name 改回查询名。上游对 `appinn.com` 返回
`appinn.com CNAME cn.appinn.com / cn.appinn.com A 120.55.189.186`，
剥离后剩下的是 owner 为 `cn.appinn.com` 的 A 记录；解析器认为它与查询名无关而丢弃，
表现为「域名打不开」但 `dig` 看起来正常。凡使用 CNAME 的站点（国内 CDN、云主机、
SaaS 默认域名）均受影响，因此症状是「好些网站打不开」而非全部。

现在保留记录的 owner name 会被改写成查询名，与 mosdns `cname_remover` 一致：

```
修复前： cn.appinn.com.  331  IN A 120.55.189.186     ← 解析器丢弃
修复后： appinn.com.     900  IN A 120.55.189.186     ← 与 mosdns 输出一致
```

同一版本还包含：`install.sh` 安装时清除 `state/cache.dump`（避免旧版本产生的
错误响应在 TTL 内继续被返回）、测试配置改为仅监听回环地址。

### 0.1.0

首个可运行版本。

---

## 附：与原 mosdns 的端口对照

| 端口 | 原 mosdns | dnsdk | 说明 |
|---|---|---|---|
| `:53` | mosdns 主入口 | ✅ 相同 | 系统 DNS 指向 127.0.0.1 |
| `:7777` | `sequence_local` | ✅ 相同 | sing-box 节点域名解析 |
| `:8888` | `sequence_local` | ✅ 相同 | sing-box 使用的服务器 |
| `:2222` | `sequence_local_in` | ✅ 相同 | 内部使用（`sequence_local_in` 只是包了一层 `$sequence_local`，行为一致） |
| `127.0.0.1:9099` | HTTP API + WebUI | ✅ 相同 | 互斥运行，不冲突 |
| `:3333` | 国外上游 `sequence_google_in` | ✅ 已恢复 | 原版是「国外 DNS 服务器」直通口；dnsdk 用同一端口提供调试口（区别：原版 socks5 留空、靠 TUN 兜住，dnsdk 显式走 socks5 `:7887`） |
| `:4444` | 国外 + ECS（`sequence_google_node`） | ✅ 已恢复 | 0.1.9 起作为 `foreign_ecs_listen` 调试口；与原版一致走 8.8.8.8 + ECS `2408:8888::8`，socks5 `:7887` |
| `:3066`/`:3077`/`:3099`/`:3111` | 回家（未启用） | ❌ | 未监听 |
| `127.0.0.1:53533` | 上游（sing-box direct） | ✅ 相同 | FakeIP 来源，方向是 mosdns→sing-box |
