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

## 目录

- [1. 交付物](#1-交付物) · [2. 安装](#2-安装) · [3. 验证](#3-验证) · [4. 回退](#4-回退)
- [5. 拓扑](#5-拓扑) · [6. 模块](#6-模块) · [7. 分流语义](#7-分流语义重要)
- [8. 与原 mosdns 的行为差异](#8-与原-mosdns-的行为差异) · [9. 验证数据](#9-验证数据)
- [10. 配置](#10-配置) · [11. WebUI](#11-webui) · [12. 运维](#12-运维)
- [13. 故障排查](#13-故障排查) · [14. 二次开发](#14-二次开发)
- [致谢](#致谢) · [端口对照](#附与原-mosdns-的端口对照) · [变更记录](CHANGELOG.md)

> WebUI 有三个标签页：**概览**（运行统计、分流去向、开关）、**分流**（结果统计、
> 规则集、热点域名、名单管理、分流调试）、**诊断**（上游、最慢查询）。
> 仓库不附带界面截图——截图里的查询日志会暴露真实的访问记录。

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
│   ├── review-2026-12-08.md        逐行对照原版 mosdns 的审查记录
│   ├── health-check-2026-12-09.md  体检报告（架构、性能基线、外部审查处置、运维手册）
│   ├── benchmark-mosdns.md         实测耗时/内存对比
│   └── CHANGELOG.md                历史版本（README 只留当前版本）
├── AGENTS.md                       给 AI 协作者的说明（约束、代码地图、验证配方）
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

`install.sh` 分六步，**所有可能失败的写操作都在停服务之前完成**：

1. 前置检查（数据目录、`:53`、plist 路径）；
2. 准备文件（写 `config.toml`、初始化数据、落地 `dnsdk.new`、装 plist）—— **此时服务仍在跑**；
3. 切换（`bootout` 旧的 mosdns / dnsdk → 等进程真的退出 → `mv` 二进制 → `bootstrap`）；
4. 等就绪（`launchctl` 里有 `pid =` **且** `dig @127.0.0.1` 能应答）；
5. 检查端口；
6. 报结果（若规则集处于降级状态，会额外打一条 `!!` 警告，见 §13.1）。

**从第 3 步起挂了 `trap ... ERR`：任何失败都会自动把 mosdns 拉回来**
（`enable` + `bootstrap` + `kickstart`，并等到真的出现 `pid =` 才敢报成功），
然后打印失败日志。二进制先落 `dnsdk.new` 再 `mv`，不会截断正在运行的 Mach-O。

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

**权限**：进程启动时设 `umask(077)`，`state/` 下的日志、缓存、学习列表都是 `0600`
（里面有真实浏览记录）；安装脚本另外把 `state/` 设为 `0700`、`config.toml` 设为 `0640`。
`data/` 是给人手工维护的，所以面板写入后会显式改回 `0644` —— 点过「更新」之后
`data/srs/*.json` 不会变成只有 root 能读。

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
    ├── dnsdk.log            运行日志（满 90 天轮转为 dnsdk.log.1）
    ├── stderr.log           仅 panic / abort 等进程级输出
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
这个组在「安全模式」（`leak_mode = false`）下还会参与未知域名的首查——`A` 和 `AAAA`
两条路径都算，因为 macOS 对每个域名都会并行发这两种查询，只管 `A` 等于什么都没管；
开着兼容模式时它只被 `:4444` 使用。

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
| `engine.rs` | 分流流水线：类型屏蔽 → 黑名单 → 广告 → DDNS → hosts → 缓存 → 按 mark 路由 → 学习 |
| `upstream.rs` | 上游客户端：UDP / TCP / DoH / SOCKS5，并发竞速取首个可用应答 |
| `cache.rs` | LRU 缓存，支持懒过期（stale 返回 + 后台刷新）与二进制落盘 |
| `learn.rs` | 自学习列表（记忆直连/代理/无V4/无V6/特殊域名），原子写盘 |
| `dnsmsg.rs` | 报文工具：CNAME 剥离、TTL 改写、ECS 注入、空响应构造 |
| `watch.rs` | macOS 自愈：`getifaddrs` 指纹变化 + 休眠唤醒检测 → 重置上游连接池 |
| `api.rs` | HTTP/1.1 API + 内嵌 WebUI（无框架、无外部资源） |
| `updater.rs` | 规则集 / AdGuard 订阅的定时更新：到期判定、失败退避、批量重载（§11.5） |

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
| 规则订阅自动更新 | ✅ 已实现：后台每 5 分钟扫一次，按每个集合的 `auto_update` + `update_interval_hours` 判断是否到期，见 §11.5 |
| AdGuard 规则在线管理与更新 | ✅ 已实现（0.1.25）：面板可启停 / 开关自动更新 / 改间隔 / 手动更新，与规则集共用定时任务，见 §11.5 |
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

   **记忆不会覆盖手工名单**（0.1.22 起）：命中 `whitelist` / `greylist` / `realiplist`
   的域名即使被记成「无 V4 / 无 V6」，也照常按手工路由解析。`push.apple.com` 同时
   存在于白名单和 `nov4rule.txt`，在 0.1.21 及之前它的 A 查询永远是 NODATA —— 白名单
   那一行等于没写。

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
rotate_days = 90                 # 超过这个天数轮转：旧文件改名 .1（只留一代）
rotate_mb   = 32                 # 体积兜底，正常用几个月也到不了，只在日志风暴时生效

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

> **`adguard` 开关拦的不是广告。** 它加载的 `data/adguard/` 是原 mosdns 的订阅，
> 实际内容是 **HTTPDNS 端点 + PCDN 节点** 两类（默认只启用 `httpdns` 那份 95 条）：
>
> - **HTTPDNS 端点**（`httpdns.*`、`dns.*`、`doh.*`、`resolver*`，约 52 条）——
>   拦掉后 App 无法再用自带 SDK 绕过本机解析，`FakeIP` 域名路由与 DNS 层拦截才成立。
>   拦错无害：App 回落系统 DNS，只是少一条捷径。
> - **PCDN / P2P 节点**（`pcdn.*`、`p2p*`、`stun*`，约 30 条）—— 拦掉可避免客户端
>   被当 CDN 用（上行被占、IP 暴露、节点质量参差）。**但这类域名有时同时是内容主源**，
>   拦错会直接拖慢播放。
>
> 判据是「**拦解析入口，不拦内容源**」。B 站是现成的例子：`httpdns.bilivideo.com`
> 该拦（它是解析入口），`mcdn.bilivideo.cn` 不该拦（`playurl` 把它当主源返回，
> 拦掉后播放器要连试多个备份 CDN，表现为首帧卡顿）。后者已在 `rule/whitelist.txt`
> 放行 —— 0.1.23 起白名单优先于广告规则，所以只需加一行，不必改规则集。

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
| 运行统计 | 总查询、QPS、缓存命中、平均耗时、上游失败 —— 纯数字，不可点 |
| 分流去向 | 代理 / 直连 / 屏蔽 / 无应答 / 本地空应答 / 缓存条目，每张右上角有一枚陶土色圆底箭头表示可点，弹出明细表（域名、类型、应答、次数、最近一次、动作、上游，按类裁列），见 §11.4 |
| 开关 | **7 个**，点击即切（`POST /api/switches`） |
| 上游 | 每个成员的 总查询 / 成功 / 失败 / 平均 / **采用占比**，可直接增删；底部一行可改 **SOCKS5 与 ECS**（存 `state/*.txt`，不写 `config.toml`，重新部署不会被覆盖） |
| 规则集 | 表格：启用开关 / 名称 / 本地文件 / 类型 / 条目数 / 上次更新 + 每行「更新 / 编辑 / 删除」，底部「＋ 添加规则集」。三个必需集合（`geosite_cn` / `geosite_nocn` / `geoip_cn`）不给删除按钮，也不能改类型。**本地文件路径必须在 `srs/` 下**（如 `srs/geositecn.srs`）：下载会覆盖目标文件，限定目录才不至于被一个手填的 `rule/whitelist.txt` 抹掉白名单 |
| 名单管理 | 左侧 6 个名单 + 右侧原文编辑器，保存后立即重载（每次保存前留 `.bak.<epoch>`） |
| 分流结果统计 | 按 mark 的饼图 + 图例，与日志行的 mark 同源，所以两处永远一致 |
| 分流调试 | 通栏。输入域名 → 命中集合 pills（**真正决定走向的那条高亮**）、v4 走向、mark 位图，附 mark 编号→标签对照 |
| 热点域名 | 本次运行累计 top 20；点域名直接跳到日志页搜它。表本身上限 **2 万条**，满了就把计数减半并丢掉计数为 1 的长尾（CDN 随机子域），所以长期运行不会无限涨 |
| 最慢查询 | 耗时 ≥ 20 ms 的查询，按耗时由高到低，保留最慢 200 条；点域名跳日志页 |

分流页是 **2×2 网格 + 通栏调试**：第一行 分流结果统计 | 规则集，第二行 热点域名 | 名单管理，
两栏等宽；行高按该行最高的那块算，矮的那块拉伸填满，所以不会出现面板底下空半屏。
窗口窄于 1560 px 退回单列（两栏各要 ~710 才放得下 8 列规则集）。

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
- `concurrent` / `timeout_ms` 仍取自 `config.toml`；`socks5` / `ecs` 可以在同一行输入框里改
  （见下），界面只管成员列表与这两项。
- 重建组会**清零该组的成功/失败/耗时计数**（新成员从 0 开始），这是预期行为。
- 持久化文件形如：

  ```json
  { "groups": { "domestic": ["udp://[2400:3200::1]:53", "udp://211.136.192.6:53"] } }
  ```

  只记录被改动过的组；没有改动的组仍走 `config.toml`。

**SOCKS5 / ECS**（诊断页「上游」面板底部，对应原版那张卡片）：

- 两者都存成独立文件 `state/socks5.txt`、`state/ecs.txt`，**不改 `config.toml`**
  —— 那个文件每次 `install.sh` 都会用仓库版本覆盖，手改的东西升级就没了。
- `socks5` 必须是 `host:port`（拒绝 `socks5://…`，否则会拼成 `socks5h://socks5://…`）；
  `ecs` 必须是纯地址（拒绝 `240e::/20` 这种带掩码写法，前缀长度由代码固定为 v4 /24、v6 /56）。
  空串对两者都合法：直连 / 不带 ECS。
- 两个值**先一起校验再一起应用**，不会出现改了一个、另一个失败的状态。
- 保存即重建 `foreign` / `foreign_ecs` 两个组（用当前活着的地址列表，不是 `config.toml` 的基线），
  所以界面上加过的上游不会被悄悄丢掉；代价是这两组的计数清零。
- `socks5` 同时作用于规则集的在线更新下载，否则在面板里改了代理端口，「更新」按钮会静默失效。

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
GET  /api/domains?kind=    卡片下钻：proxy|direct|block|noanswer|cache|empty，按日志缓冲聚合
GET  /api/cache/list      缓存内容（域名 / 类型 / 剩余 TTL / 来源上游）
GET  /api/rules            规则集条目数 + `srs_sets`（描述文件原样）+ `adguard_sets`
POST /api/rules/reload     重载全部规则（不重启进程）
POST /api/rules/toggle     启停一个规则集  {"file":"srs/sets.json","name":"...","enabled":false}
POST /api/rules/update     在线更新一个规则集  {"file":"srs/sets.json","name":"..."}
POST /api/rules/set        新增 / 编辑规则集  {"op":"add|edit","name":"...","url":"...","files":"...","type":"..."}
POST /api/adguard          AdGuard 订阅  {"op":"update","id":"..."} 或 {"op":"set","id":"...","enabled":true}
GET  /api/lists            手工清单（白 / 灰 / 黑名单）行数与文件
GET  /api/switches         当前开关
POST /api/switches         切换开关  {"name":"adguard","value":false}
POST /api/cache/flush      清空缓存
POST /api/cache/save       立即落盘缓存
GET  /api/upstreams        上游成员统计（tries/ok/fail/adopted）+ 组信息
POST /api/upstreams        增删上游  {"op":"add|delete|restore","group":"domestic","addr":"udp://223.5.5.5"}
POST /api/upstreams/reset  重置全部上游连接池（等同自愈动作）
POST /api/upstreams/probe  立即探测一轮上游可用性
GET  /api/group-settings   上游组设置（并发 / 超时 / ECS 等）
POST /api/group-settings   改上游组设置
GET  /api/match?name=xxx   单域名分流诊断
```

```console
$ curl -s -X POST http://127.0.0.1:9099/api/upstreams \
    -H 'content-type: application/json' \
    -d '{"op":"delete","group":"domestic","addr":"udp://[2400:3200::1]:53"}'
```

两条和规则相关的约束，写面板之外的工具时要知道：

- **`file` 必须是 `config.toml` 的 `srs_config` 里原样列出的那个字符串。**
  `../config.toml`、`srs/other.json` 一律 400 —— 这些接口会写回描述文件，
  不做收口等于把主配置交给面板。
- **定时更新会拒绝「条数骤降」的清单。** 新内容不到上次 `rule_count` 的一半
  （且旧值 ≥ 20）就保留原文件并报错，`last_updated` 不前进。确认上游确实精简
  了，手动点一次「更新」即放行 —— 手动路径不做这个检查。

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
| 复制 | 域名右侧一枚图标按钮，点一下把域名放进剪贴板（图标变对勾 1.2 秒）。面板常以 `http://192.168.x.x:9099` 打开，不是安全上下文，`navigator.clipboard` 不可用，所以走 `execCommand("copy")` 退路 |
| 命中集合 | 一个域名常同时命中多个集合（`灰名单\|记忆代理\|订阅代理\|订阅代理补充`）。**真正决定走向的那条**用陶土色高亮，其余保持灰色 |
| 快捷筛选 | 全部 / 代理 / 直连 / 屏蔽 / 缓存 / 未命中 / 无应答 / 本地空应答 —— 纯前端过滤，点即生效，不再发请求。其中「未命中」按**命中集合**判定（标签恰为「未命中」，即任何集合都没匹配上），不是按动作 |
| 计数 | 右上角「匹配 M 条 / 缓冲共 N 条」 |
| 调试 | 每行右侧「调试」跳到面板的分流调试，自动带上该域名（`/?q=<域名>`） |
| 分页 | 默认 300 行，「显示更多」逐级 300 → 1000 → 5000 |
| 刷新 | 空闲时每 30 秒自动刷新；**有搜索词或选了筛选时不自动刷新**（免得正在读的行被抽走），右侧圆钮随时手动刷新 |

**高亮哪一条？** 日志里的集合顺序按 **mark 编号**排（1 → 16），**不等于优先级**。
真正生效的是 §7 那条 `route_v4` 链里第一个命中的：

```
REALIP → GREY(灰名单) → WHITE → … → CUSNOCN(订阅代理补充) → CUSCN → GEOSITE_NOCN(订阅代理) → … → 学习
```

所以 `灰名单|记忆代理|订阅代理` 高亮**灰名单**；而 `记忆代理|订阅代理` 高亮**订阅代理**
—— 订阅代理（14）在链里排在记忆代理（12）之前，尽管字符串里它排在后面。
判定不在前端做：后端在日志行里多给一个 `mark_tag`（`engine::driving_mark`，就是 `route_v4`
选出来的那个 mark），前端按名字匹配高亮。前端再维护一份优先级表，两边迟早会漂。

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

**卡片下钻**：统计面板「分流去向」里代理 / 直连 / 屏蔽 / 无应答 / 本地空应答 / 缓存条目六张可点
（标签右上角有一枚陶土色圆底箭头，鼠标移上去会填实），弹出明细表。
按**域名 + 类型**聚合（同一域名查 A 和 AAAA 算两行），列出 次数 / 最近一次时间 /
动作 / 上游 / 应答，按次数倒序。**每类只显示有意义的列**，空列不占地方：

| 下钻 | 列 |
|---|---|
| 代理 | 域名 · 类型 · 应答 · 动作 · 上游 · 次数 · 最近 |
| 直连 | 域名 · 类型 · 应答 · 动作 · 上游 · 次数 · 最近 |
| 屏蔽 | 域名 · **类型** · 动作 · 次数 · 最近 |
| 无应答 | 域名 · 类型 · 动作 · 次数 · 最近 |
| 本地空应答 | 域名 · 类型 · 动作 · 次数 · 最近 |
| 缓存条目 | 域名 · 类型 · 应答 · 剩余 TTL · 来源上游 |

屏蔽类不给「应答」和「上游」：被拒的查询根本没有应答、也没问过上游，摆两列 `—` 只是噪声。
反过来它必须有**类型**列——同一个域名 `A` 走直连、`AAAA` 被记忆成「无记录」是常态，
不写类型就不知道这条屏蔽到底拦的是什么查询（典型如 `HTTPS` 类型被 `block_soa_ptr_https` 拦掉）。

**「本地空应答」和「屏蔽」为什么分开**：`记忆无记录` 是引擎学到「这个域名没有这个类型的
记录」之后，本地直接回一个 NODATA，客户端拿到的是空答案，什么都没被拦。它以前和黑名单、
广告规则一起计入「屏蔽」，导致「屏蔽」的数字被这类空应答淹没一个数量级（实测 1198 条里
1100+ 是它）。现在两者分开计数：`blocked` 只记真正的拦截，`local_empty` 记本地空应答。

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

### 11.5 规则集定时更新

规则集表格里每个条目有 `auto_update` 与 `update_interval_hours` 两个字段（来自
`srs/*.json`，面板可改）。开着的话，进程会在后台自动更新它，**不需要手动点「更新」**。

行为细节：

| 项 | 说明 |
|---|---|
| 扫描频率 | 每 5 分钟扫一次描述文件，只读几个小 json，不发网络请求 |
| 启动延迟 | 启动后等 **2 分钟**才开始，避免和启动时的规则解析、上游连接抢资源 |
| 判定条件 | `enabled: true` **且** `auto_update: true` **且** 有 `url` **且** 距 `last_updated` 已超过 `update_interval_hours` |
| 更新顺序 | 逐个下载（走当前生效的 socks5），每个都经过「临时文件 → 完整解析校验 → rename」，坏内容不会落地 |
| 重载 | 一轮里**全部更新完只 reload 一次**，不是每个集合 reload 一次 |
| 失败处理 | 不写 `last_updated`（它的语义是「上次**成功**」），退避 30 分钟起、翻倍、封顶 6 小时；日志只有 WARN 一行 |
| 关闭方式 | 把那个集合的 `auto_update` 关掉即可；没有全局开关 |

`last_updated` 为空或格式不对时按「从没成功更新过」处理 —— 所以从 mosdns 迁移过来的
老描述文件会在启动两分钟后自动补一次。

> 为什么不做成「全局每天一次」：各个集合的上游发布节奏不同，`geosite` 天天变、
> `geoip` 一周一次。按集合自己的间隔判断，既不浪费流量，也不会让某个集合长期陈旧。

#### AdGuard 订阅也走同一套

`data/adguard/config.json` 里的条目（HTTPDNS 端点、PCDN 节点那几份）字段名和
`srs/*.json` 几乎一样，所以共用同一个定时任务：同一个 5 分钟节拍、同一条退避曲线、
同一轮只 reload 一次。区别只有三处：

| | `srs/*.json` | `adguard/config.json` |
|---|---|---|
| 标识字段 | `name` | `id`（uuid） |
| 本地文件 | 描述文件里的 `files`（可多个） | 固定 `{id}.rules` |
| 校验方式 | `srs::load` 完整解析 | 用 AdGuard 解析器**真的数一遍**能进 blocklist 的条数 |

最后一条是有意的：AdGuard 清单里 `@@||domain^`（例外）、`$modifier`、装饰规则都会被
丢弃，按「非空行数」校验会放过一整份全是例外规则的清单 —— 覆盖上去等于悄悄把拦截关掉。
所以只有「解析出的条数 > 0」才允许覆盖，否则报错并保留原文件。

面板上 AdGuard 那一块（规则集面板下半部分）可以启停、开关自动更新、改间隔、点「更新」，
以及点「编辑」改**名称与 URL**（`id` 不可改：它同时是本地文件名 `{id}.rules`）。
编辑表单里「保存并更新」= 写回 `config.json` 再立刻下载一次；「保存」只写回，之后回列表
点「更新」。改间隔不触发重载（它不影响解析结果，而重载会清空整个 DNS 缓存）。

> **URL 必须是 AdGuard 语法**。把 mosdns 格式的清单（`domain:xxx` / `full:xxx`）填进去，
> 「更新」会被拒绝，错误信息会直接点名「下载的是 mosdns 规则格式」—— 因为这种行
> `parse_adguard_line` 一条都收不进去，覆盖上去等于把这份拦截清空。要用同一份清单，
> 要么把它转成 `||domain^`，要么继续走 mosdns 白名单那条路（白名单的优先级见 §7）。

> 注意：自动更新跟着 `config.json` 里的 `url` 走。`httpdns` 那条指向
> `yyysuo/firetv`，不是你自建的 `link491602/singbox` 那份 —— 想让自己维护的版本
> 生效，得先把 `url` 改掉（面板「编辑」），或者干脆别开它的自动更新。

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

`init-data.sh` 对不同类型的目录用不同的复制语义：

| 目录 | 语义 | 原因 |
|---|---|---|
| `rule/` | `--ignore-existing`，**只补不覆盖** | 白名单、黑名单、灰名单、hosts 是你手工维护的。在 dnsdk 侧加过的放行/拦截不能被一次同步静默抹掉 |
| `srs/` `adguard/` `gen-seed/` | 跟随源覆盖 | 订阅数据，以 mosdns 那边为准；dnsdk 侧的自动更新见 §11.5，重跑本脚本会把它覆盖回去 |

两边都不带 `--delete`，所以在 `data/` 里新增的文件不会被删。

两个程序不要同时运行（都绑 `:53`，互斥）。

### 12.2 日常运维

**日志**：`state/dnsdk.log`，按 `[log] level` 过滤。

- **只写一份**。0.1.24 起，日志已落盘且 stderr 不是终端时不再回显，所以 LaunchDaemon
  下 `state/stderr.log` 只会收到 panic / abort 这类进程级信息，不再是主日志的第二份副本。
  前台运行时 stderr 是终端，照旧在屏幕上回显。
- **轮转**：`rotate_days = 90`（三个月）到了就把 `dnsdk.log` 改名为 `dnsdk.log.1`，
  重新开一个空文件；只保留一代，上一代会被覆盖。`rotate_mb = 32` 是体积兜底，
  用来防止上游持续超时之类的日志风暴写满磁盘。检查每分钟最多一次，不在查询路径上。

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
| 装完没网 | `sudo launchctl print system/com.dnsdk.service \| head -30` 看状态；`sudo tail -50 /Applications/dnsdk/state/dnsdk.log`；立即回退 `sudo ./deploy/uninstall.sh` |
| 所有域名都不通 | 确认 sing-box 在跑：`nc -zvu 127.0.0.1 53533`（FakeIP 依赖它） |
| 国外域名返回真实 IP 而非 250.x | `curl ".../api/match?name=<域名>"` 看 marks；若命中 8（白名单）或 16（geosite_cn）则属正常直连 |
| 国外域名全部超时 | 检查 SOCKS5 `127.0.0.1:7887` 是否可用；`curl .../api/upstreams` 看 foreign 组 fail 计数 |
| 去广告失效 | `sudo grep adguard /Applications/dnsdk/state/dnsdk.log`。**必须加 `sudo`**：`state/` 是 `0700 root`，普通用户 `grep` 只会得到 Permission denied，不是「日志里没有这条」 |
| 部分站点打不开但 `dig` 看着正常 | 检查 answer 的 owner name 是否等于查询名（`dig A <域名> \| grep 'IN.*A'`）。owner 与查询名不符时解析器会丢弃该记录 —— 0.1.1 已修复，0.1.0 存在此缺陷 |
| 学习列表异常膨胀 | 关掉 `route_learning` 开关；或检查是否有客户端在发畸形 qname（现已默认拒绝） |
| 面板顶部出现红色「降级运行」 | 有**强制规则集**（`geosite_cn` / `geosite_nocn` / `geoip_cn`）加载出 0 条。`sudo grep DEGRADED /Applications/dnsdk/state/dnsdk.log` 看是哪一个（`state/` 是 `0700 root`，不加 `sudo` 读不到）；检查 `data/srs/` 下文件是否还在、是否被截断，然后 `POST /api/rules/reload`。降级时进程照常服务，但「直连 / 代理」的比例不可信 |

### 13.1 降级运行：为什么坏规则不退出

单个 `.srs` / 文本规则损坏时，进程**记 ERROR、跳过该文件、继续启动**，而不是 `exit`。
理由很直接：`exit` 会让 launchd 的 `KeepAlive` 反复拉起、反复退出，整机没有解析器，
只能进系统手动恢复 —— 比「少一个规则集」糟得多。所以原则是
**配置错 fail-fast，数据错降级运行**：

- 配置错（`config.toml`、`srs/*.json` 描述符读不出/解析不了）→ 直接退出，人为改动要立刻暴露；
- 数据错（某个 `.srs` 被截断、解压失败、文本是 HTML 错误页）→ 跳过 + 降级，服务不中断。

但 `geoip_cn` 为空是特殊的一档：`classify_unknown_*` 里 `ip_in` 恒为 false，
所有「未命中任何域名集合」的查询都会被判成境外。所以这种状态下引擎**停止学习
`Fakeip`**，避免把错误结论写进 7 天有效的持久列表（否则修好 `geoip_cn` 之后还要
继续错一周）。面板会挂红条，`/api/stats` 的 `degraded` 字段也会如实报出来。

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

### 发版

```bash
git tag -a v0.1.26 -m "v0.1.26"
git push origin v0.1.26
```

推 tag 会触发 `.github/workflows/release.yml`：macOS 上 `cargo build --release --locked`
→ 打 `dnsdk-<tag>-aarch64-apple-darwin.tar.gz` + `.sha256` → 挂到 GitHub Release。

**发版卡在排队怎么办**：GitHub 的 macOS arm64 runner 经常容量不足，job 排队约 15 分钟
拿不到机器就会被取消，报 `The job was not acquired by Runner of type hosted`。这不是
配置问题。失败后在 Actions 页面点 **Run workflow**，分支选 `main`，`tag` 输入框填要补发的
版本号（如 `v0.1.25`）即可重跑——**不要删 tag 重推**，那会连带删掉已经发出去的 release 资产。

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

完整历史见 [CHANGELOG.md](CHANGELOG.md)。当前版本 **0.1.26**。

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
