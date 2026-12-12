# 变更记录

按时间倒序。安装、配置、架构说明见 [README.md](README.md)。

---

## 0.1.26（2026-12-12）

**按两份外部审查（`docs/review-2026-12-11.md`、`docs/review-2026-12-12.md`）
修掉了「升级失败 → 整机断网」这条链路上的四个环节，并加固了 `.srs` 解析器与
在线更新；随后按 `docs/eval-2026-12-12.md` 的评估做了第二轮，接着补上了
规则集定时更新，最后把 AdGuard 订阅也接进同一套定时任务，再按第三轮审查
（`docs/review-2026-12-12-r3.md`）修掉 6 处必修项。** 核心解析逻辑未动，
100 个单元测试、clippy 全部通过，二进制 5,181,664 → 5,281,072 字节。

同期完成的「查询日志虚拟滚动」（见文末小节）一并随本版发布——它在 v0.1.25
之后、审查修复之前就已经写完，一直没有单独发版。

### 第一轮：修掉「升级失败 → 整机断网」（2026-12-12）

1. **回退链补上 `bootstrap`。** `install.sh` / `uninstall.sh` 恢复 mosdns 时只做了
   `enable` + `kickstart`，但 `bootout` 早已把 job 从 domain 移除，`kickstart` 报
   `Could not find service` 又被 `|| true` 吞掉，`enable` 也只清 disabled 标记、
   不会加载 job。结果脚本打印「已回退」，实际两个服务都没在跑。现在补
   `bootstrap`，并等到 `launchctl print` 里真的出现 `pid =` 才敢报成功。
   mosdns 的 plist 是 `RunAtLoad=false`，所以 `bootstrap` 后还要再 `kickstart` 一次。

2. **安装顺序重排：先准备，后切换。** 原来是「先停 mosdns、再装」，中间任何一步
   失败（磁盘满、权限错、数据下载失败）都会留下两个服务都没起来的状态。现在
   所有可能失败的准备工作（写配置、初始化数据、`dnsdk.new`、装 plist）都在停
   服务之前完成，切换阶段从 `trap ... ERR` 开始，任何失败统一走回退。

3. **就绪检测改为「进程活着 + :53 真在监听」。** 原来 grep 整份日志里的
   `api listening`，而日志跨运行追加，新进程启动失败也会立刻命中旧行，从而误判
   成功、跳过回退。而且 `api listening` 只证明控制口在听。现在用 `launchctl print`
   取 pid，再用 `dig +time=1 +tries=1 @127.0.0.1 <name>` 发一次真查询确认服务能力
   （不用 `lsof`：普通用户看不到 root 进程的 socket，判据太脆）。

4. **主入口 bind 失败不再静默降级。** `spawn_udp` / `spawn_tcp` 原来失败只打
   WARN，只有「全部端口都失败」才退出。于是存在「API 正常、面板能开、`:53`
   没绑上」的假活状态。现在主入口 UDP 全失败直接 `exit(4)`；TCP 部分失败记
   ERROR 但继续（DNS 主要走 UDP，为此拒启动反而更糟）。`ready:` 日志写明
   `udp N/M tcp N/M`。

5. **规则文件坏了不再让进程起不来。** `load_store` 对单个 `.srs` / `geoip_cn` /
   `direct_ip` / `hosts` 加载失败改为记 ERROR + 跳过该文件，汇总在
   `LoadReport::skipped` 里由启动日志再报一次。原则：**配置错 fail-fast，数据错
   降级运行**——少一个规则集远好于整机没有解析器（后者会让 launchd 反复拉起、
   反复退出，只能进系统手动恢复）。配置文件本身（`config.toml`、`srs/*.json`
   描述符）仍然致命。

6. **`cache.dump` 删除时机修正。** 原来在 `bootout` 之前删，旧进程收到 SIGTERM
   后退出时又把它写了回来，注释里「必须清掉旧缓存」的意图落空。现在先停进程、
   轮询等它真的消失，再删。

7. **隐私文件权限收紧。** `state/` 下是完整的上网域名画像（日志、缓存、
   `gen/*.txt` 学习列表），原来 0644，本机任何用户都能 `cat`。现在进程入口设
   `umask(077)`，`install.sh` 另做一次 `chmod 0700 state` + `chmod -R go-rwx`
   兜底（rsync 复制来的旧文件不受 umask 影响）；`config.toml` 改 0640。

8. **饼图口径写清楚。** 原来标题叫「分流结果统计」、中心写「总计」，但 `by_mark`
   只统计经过 `finish()` 的路径，缓存命中 / 拦截 / 无应答都不计入——实测
   `total=6828` 而饼图只有 `801`，读者会以为统计坏了。现在标题改为「首次解析
   结果分布」，下方显式写出「另有 N 次未计入：缓存命中 · 拦截 · 无应答」。

9. **`uninstall.sh` 的验证提示改对了。** 原来提示 `curl /api/v1/audit/status`，
   该端点不存在，改为 `dig` + `lsof`。

10. **`.srs` 解析器加固。** 三处硬伤，都在唯一解析第三方二进制的入口上：

    - `Cur::take` 用 `self.pos + n > self.buf.len()` 做越界检查，而 `n` 来自
      uvarint 可达 `u64::MAX`。release 构建 `panic = "abort"` 且未开
      `overflow-checks`，加法会回绕成一个小数绕过检查，随后切片索引 panic 直接
      abort 进程。改为 `checked_add` + `filter`。
    - `slice_u64` 里 `Vec::with_capacity(n)` 没有任何上限，畸形文件一句
      `uvarint` 就能要求 TB 级内存。改为先按剩余长度限幅，超限**报错**而不是
      静默截断（截断会解析出"看起来正常但内容错"的规则集）。
    - 解压用 `read_to_end` 无上限，几 KB 的 zlib 流可以膨胀到几十 GB 把 root
      进程 OOM。现在压缩文件先看大小（上限 128 MB），解压输出用
      `Read::take(256 MB)` 硬截，读满即判定为可疑并报错。
    - 顺带把 `slice_u16` 的 `n * 2` 改成 `checked_mul`，外层 `rule_count`
      也按剩余字节数限幅。

11. **在线更新改为「临时文件 → 校验 → rename」。** 原来 `download()` 之后直接
    `fs::write(目标)`，再 `srs::load(...).unwrap_or(0)` —— 上游返回 502 页面、
    CDN 劫持页或半截文件时，好文件被永久覆盖，而且 `load_store` 会让进程在下次
    启动时 `exit(3)`。现在写 `<file>.new`，`srs` 查魔数并能完整解析、文本查非空
    且不含 `<html`，通过才 rename 覆盖；任何一步失败都删掉临时文件、原文件不动。
    `download()` 同时加了 128 MB 响应上限（`content_length` 粗判 + 逐块累计）。

12. **`files` 路径限定在 `srs/` 下。** 在线更新会直接覆盖目标文件，原来只拒绝
    绝对路径和 `..`，所以 `files: "rule/whitelist.txt"` 是合法的 —— 一次误配或
    恶意请求就能把手工维护的白名单冲掉，而且不会报错，只会静默走错线路。

13. **日志 90 天轮转改用显式时间戳。** 原来拿 `metadata.modified()` 当文件年龄，
    而活跃日志每写一行 mtime 就刷新，`age >= 90 天` 永远不成立，实际只有 32 MB
    体积兜底在起作用。旧单元测试用 `utimes` 把 mtime 拨回 100 天前才让它变绿，
    恰好掩盖了这个差异。现在落一个 `<log>.since` 记首次写入时间，轮转时重置；
    首次迁移时用 `created()` 兜底。没有直接依赖 `created()` 是因为它在 Linux 上
    读的是 `statx` 的 btime，不少文件系统（容器里的 overlayfs 等）不提供、返回
    `Unsupported`；macOS 上又无法在测试里伪造 birthtime —— 既不可移植也不可测。

14. **网卡指纹改为排序后 hash，并排除虚拟接口。** 原来按 `getifaddrs` 的返回
    顺序逐个 hash，接口增删时顺序变化会产生不同指纹；而且把 `awdl*`（AirDrop，
    随用随起）、`utun*`（sing-box 自己的 TUN）、`bridge*`、`anpi*` 全算了进去。
    后果是 AWDL 启停或 sing-box 重启都会触发「网络变化」→ 重建境外 DoH 连接池
    → 丢掉已建立的 TLS 会话与 HTTP/2 连接。现在收集后排序再 hash，并按前缀
    排除虚拟接口。

---

### 第二轮：按评估报告修正（2026-12-12）

15. **强制规则集为空改为「显式降级态」，而不是静默跳过。** `LoadReport` 新增
    `degraded`，`RuleStore` 新增 `degraded` / `geoip_cn_broken`：配置里声明了、
    却加载出 0 条的 `geosite_cn` / `geosite_nocn` / `geoip_cn` 会被单独报出来。
    启动日志打 `DEGRADED: ...`、`ready:` 行带 `DEGRADED sets`、`/api/stats` 出
    `degraded` 字段、面板顶部挂红条。
    **没有采纳"强制集合保持 fail-fast"的建议**：`exit` 会让 launchd 反复拉起
    反复退出，整机没有解析器，正是上一轮刚修掉的问题。改成"能用但大声报警"。
16. **`geoip_cn` 为空时停止学习 `Fakeip`。** 这一档最危险：`classify_unknown_*`
    里 `ip_in` 恒为 false，所有未知域名都会被判成境外；而学习列表 TTL 是 7 天，
    错误结论会一直留着，修好 `geoip_cn` 之后还要继续错一周。`fakeip_lookup`
    新增 `learn` 参数，降级时只取 FakeIP、不写列表。
17. **`umask(077)` 的影响收敛回 `state/`。** umask 是进程级的，面板写 `data/`
    时新建的 inode 也会变 `0600`；`data/srs/*.json` 和在线更新的 `.srs` 都走
    「tmp + rename」，必然是新 inode，点一次「更新」用户就得 `sudo` 才能 `cat`。
    新增 `relax_data_perm()`，`write_list` / `write_json_pretty` / `Staged::commit`
    写完显式改回 `0644`。
18. **主入口按地址族判活。** 原来只有「UDP 全部失败」才退出；`listen` 同时配了
    `127.0.0.1` 和 `[::1]` 时，IPv4 被占、IPv6 绑上也会照常启动（`udp 1/2`），
    而 macOS 的系统解析器指向 `127.0.0.1` —— 仍然是假活。现在要求每个地址族
    至少有一个绑定成功。
19. **`wait_gone` 改成按 pid 轮询（自检发现的真 bug）。** 上一轮改成 `awk` 之后
    逻辑仍然是错的：`bootout` 会把 job 从 domain 里摘掉，之后 `launchctl print`
    立刻返回「Could not find service」，函数第一次判断就得到"已退出"——等于没等，
    `rm cache.dump` 会和旧进程退出时的落盘撞在一起，缓存可能被写回来。现在在
    `bootout` **之前**取 pid，用 `kill -0` 探活；超时才 `kill -9`。
    `restore_mosdns` / `uninstall.sh` 也有同一类问题：dnsdk 还占着 `:53` 就
    `bootstrap` mosdns，后者绑不上端口会立刻退出，回退白做 —— 一并补上等进程退出。
    另外所有 `launchctl print` 的解析统一走 `job_pid()`，读完整个输入、不提前
    `exit`（`grep -q` 命中即退出会让写端吃 SIGPIPE，在 `pipefail` 下变成 141）。
20. **安装脚本会提示降级启动。** 服务起来不等于分流对：强制集合为空时进程照常
    服务。`install.sh` 第 6 步取**最后一条** `ready:` 行，含 `DEGRADED` 就打警告
    （取最后一条是为了不命中上一轮残留的行）。
21. **`reload_rules` / 规则落地挪到 blocking 线程池。** `.srs` 解析是同步的，
    `geosite-cn.srs` 44 万字节约 25–30ms；原来跑在 async worker 上，重载期间
    所有 DNS 查询排队。新增 `blocking()` 包装 `spawn_blocking`。
22. **指纹测试改为覆盖生产代码。** 原来的用例在测试内部重写了一遍 sort + hash，
    把生产代码的 `items.sort()` 删掉测试照样绿。抽出纯函数
    `fingerprint_of(&mut [(name, addr, len)])`，测试直接喂打乱顺序的输入。
23. **文档修正。** CHANGELOG 里就绪检测写 `lsof` 实际是 `dig`（lsof 在 macOS 上
    普通用户看不到 root 进程 socket，判据太脆）；测试数 66 → 71；`created()` 在
    Linux 上读的是 `statx` 的 btime、不提供时返回 `Unsupported`，不是 `st_ctime`；
    删掉 `install.sh` 注释里「已有 39 行」这种会漂移的数字。
24. **README 同步。** 安装流程改成六步（先准备后切换 + `trap ERR` + dig 就绪）、
    补 `state/` 权限与 `data/` 0644 的说明、补「本地文件必须在 `srs/` 下」、
    新增 §13.1 解释为什么坏规则不退出。

### 第三轮：规则集定时更新（2026-12-12）

25. **`auto_update` 从死开关变成真功能。** 面板上的 `auto_update` /
    `update_interval_hours` 从 mosdns 的描述文件继承而来，但**从来没有任何代码
    读它** —— 开关能点、能存、点了有反应，就是不生效，规则集只有手动点「更新」
    才会刷新。新增 `src/updater.rs`：后台每 5 分钟扫一次 `srs/*.json`，把
    「启用 + 开了自动更新 + 有 url + 距 `last_updated` 超过间隔」的集合逐个更新，
    一轮全部完成后**只 reload 一次**。
    - 启动后等 2 分钟再开始，不和启动时的规则解析、上游连接抢资源；
    - 失败**不写** `last_updated`（它的语义是「上次成功」），退避 30 分钟起、
      翻倍、封顶 6 小时，避免代理没起来时每 5 分钟刷一次日志；
    - `last_updated` 为空或格式不对按「从没更新过」处理，所以从 mosdns 迁移过来
      的老描述文件会在启动两分钟后自动补一次。
    - 顺手把 `now_iso8601()` 拆出 `iso8601_of(secs)`，让测试能造任意时刻。
    - 新增 6 个测试：ISO-8601 往返、拒坏格式、时区后缀生效、缺时间戳算过期、
      到期窗口边界、退避递增与封顶。
26. **`update_srs_set` 的核心抽成 `update_one()`。** 原来更新逻辑和 HTTP body
    绑在一起，定时更新没法复用。现在按 `name` 找描述文件（面板传来的 `file`
    作为提示优先用），下载 + 落地 + 写 `last_updated` 一步到位，reload 交给调用方
    —— 单次更新立刻 reload，批量更新最后 reload 一次。
27. **README §8.2 那条「规则订阅自动更新 · 有意未实现」删掉**，换成 §11.5 说明
    实际行为（扫描频率、启动延迟、判定条件、失败退避、关闭方式）。

### 第四轮：AdGuard 订阅也接上自动更新（2026-12-12）

28. **`data/adguard/config.json` 的条目同样有 `auto_update` / `update_interval_hours`
    / `last_updated`，同样从 mosdns 继承、同样没人读。** 这一轮把它接进第三轮那套
    定时任务：同一个 5 分钟节拍、同一条退避曲线、同一轮只 reload 一次。
    `updater.rs` 抽出 `Kind { Srs, Adguard }`，只参数化「标识字段」和「调用哪个更新
    函数」，退避键加 `srs:` / `adguard:` 前缀，两边的同名记录不会互相顶掉。
29. **AdGuard 的校验不能用「非空行数」。** AdGuard 语法里 `@@||domain^`（例外）、
    `$modifier`、装饰规则都会被解析器丢掉；按行数校验会放过一整份全是例外规则的
    清单 —— 覆盖上去等于悄悄把拦截关掉。新增 `rules::count_adguard_rules()`，用
    真正加载时那个 `parse_adguard_line` 数一遍，`> 0` 才允许覆盖。同一条判据也
    用在「HTML 错误页 / 非 UTF-8 / 空内容」上，失败一律保留原文件。
30. **面板补上 AdGuard 那一块**（规则集面板下半部分，没有条目时整块隐藏）：
    启停、自动更新开关、改间隔、手动「更新」、以及「编辑」改**名称与 URL**
    （`id` 不可改，它同时是本地文件名 `{id}.rules`）。编辑表单的「保存并更新」
    = 写回 + 立刻下载一次，「保存」只写回；保存成功但下载失败时提示分开说，
    否则会让人以为 URL 没写进去、再点一次还是同样的错。只提交真的变了的字段
    —— `enabled` 一变后端就要 reload（顺带清空 DNS 缓存），改个名字不该付这个代价。
    走新接口 `POST /api/adguard`（`{op:"update"|"set", id}`）—— 标识字段是 `id`
    而不是 `name`，混进 `/api/rules/*` 要靠猜字段判断类型，错一次就写坏描述文件。
    入口先过 `is_safe_id()`（拒路径分隔符、`..`、超长），纵深防御写穿目录。
31. **「一条都解析不出来」要说清为什么。** 新增 `adguard_zero_reason()`：填了
    mosdns 格式的清单（`domain:xxx` / `full:xxx`）时直接点名「这是 mosdns 规则格式，
    AdGuard 解析器只认 `||domain^`、`/正则/` 和裸域名」；整份都是 `@@||` 例外时
    说明「这里只建黑名单、没有减去的语义」。只报「没有一条能解析」会被当成网络问题。
32. **文档与测试。** README §11.5 增加「AdGuard 订阅也走同一套」小节（标识字段 /
    本地文件 / 校验方式三处差异 + URL 必须是 AdGuard 语法 + 自动更新跟 `config.json`
    的 `url` 走这条提醒）；§8.2 那条「AdGuard 规则在线管理与更新 · 只读」改成已实现；
    §12.1 里「dnsdk 自己不联网更新」的说法一并修正。新增 8 个测试：按 `id` 取标识、
    退避键不跨类串台、`is_safe_id` 拒非法 id、`set_flags` 只动被点的字段且间隔
    夹在 1–720、`adguard_dir` 为空时不退化成规则根目录、改名改 URL 生效而 `id`
    不变、空名/非 http(s) 被拒且原文件不动、零规则的错误文案点明格式问题。

### 第五轮：按第三轮审查修掉 6 处必修项（2026-12-12）

33. **时间解析按尾部读偏移，不再假设固定列。** `parse_iso8601` 原来认为第 19
    字节起就是时区，而 mosdns 留下的 `2025-12-19T16:32:42.281233973+08:00`
    在第 19 字节上是 `.`，小数位被当成小时数：那串算成 `+28:23`（早 20 小时），
    `…15:41:53.50139+08:00` 算成 `+50:39`（早 42 小时）。偏差方向是「解析出的
    时刻更早」，于是「一天一次」会提前一天动，失败后下一轮又立刻重试。现在从
    尾部读 6 字节，冒号不在倒数第 3 位就退到 5 字节（认 `+0800` 无冒号写法），
    并且 `h>23 || m>59` 一律当没写 —— `+99:99` 会把时间推到几十年外，比当作
    UTC 危险得多。生产描述文件里 4 条带小数秒的记录（`cuscn` / `stun` /
    `pcdn1` / `pcdn2`）目前都是 `enabled=false`，所以此前未触发。
34. **`interval_hours * 3600` 不再回绕。** `update_interval_hours` 是描述文件里
    的裸 u64，手改成 `u64::MAX` 时乘法在 release 下回绕成很小的数，「永不到期」
    变成「每轮都到期」。改用 `saturating_mul` 并夹到 `i64::MAX`。
35. **临时文件唯一化。** 早先手动更新与定时更新写的是同一个 `<file>.new`：两边
    同时命中一个集合时，后写的盖掉先写的，先写完的那次 `rename` 就把「另一半
    还在写的内容」搬进正式路径，而校验发生在写完之后。现在临时名是
    `<file>.<pid>-<序号>.new`（新增 `tmp_path()`），每次调用独占一个名字。
    顺带修掉 `install_downloaded_all` 里 `mkdir` 失败时提前返回、已 staged 的
    临时文件没人清的问题（`data/` 会攒下一堆 `*.new`）。
36. **条数骤降兜底（只拦自动路径）。** 新增 `Origin::{Auto, Manual}` 与
    `shrink_guard()`：自动更新时新清单不到上次条数的一半就拒收，原文件一个字节
    不动，报错写明「确认上游确实精简了就在面板手动点一次更新」。旧条数小于 20
    不做检查（小清单合法浮动）。手动更新一律放行 —— 那是人在电脑前做的决定。
    检查点在 `rename` **之前**：`install_downloaded_all` 增加 `check` 回调，
    `update_adguard_one` 则在 `staged.commit()` 前判。
37. **重载失败会重试，不再让磁盘与内存分叉。** `update_one` 成功时已经写了
    `last_updated`，下一轮不会再选中这些集合；原来 reload 失败只打一行日志，
    内存里的 trie 要一直旧到下一个间隔到期（默认 24 小时）。新增 `dirty` 标志：
    重载失败后每个 TICK 都重试，成功后清掉；日志第一次必报，之后约每小时提一次
    （每 5 分钟一条会刷满日志，而重载失败往往是持续状态）。
38. **`file` 参数收口到 `srs_config`。** `/api/rules/toggle` 与 `/api/rules/update`
    的 `file` 是客户端给的，原来直接 `join` 后读写 —— 传 `../config.toml` 就能
    让面板改写主配置。新增 `desc_rel()`，只接受 `config.toml` 里列出的原文；
    `read_desc()` 也走它，于是 `file_hint` 这条路径一并被封住。
39. **文档修正。** README §13 三条排障命令补 `sudo`（`state/` 是 `0700 root`，
    不加只会得到 Permission denied），并删掉「若报 Permission denied，确认以
    root 运行」那句误导 —— 0700 是故意的，不是装错了。

### 查询日志虚拟滚动（2026-12-11，随本版一起发布）

**查询日志改为窗口化渲染，5000 行的 DOM 从 9.5 万个节点降到 800 个；两个页面的
请求都加了中断与超时。** 界面外观逐像素未变（截图比对差异仅 177 字节，来自页头
那个每秒跳动的时钟）。

1. **查询日志虚拟滚动。** 原来「显示更多」点到 5000 条时，整张表一次性塞进 DOM。
   无头 Chrome 实测：`innerHTML` 本身只要 45ms，但浏览器排版要 **187ms**，之后
   每次 hover 都要在这 9.5 万个节点上算样式。现在只渲染视口附近的窗口，上下各放
   一个占位 `<tr>` 撑出真实总高度，DOM 常驻 **830 个节点 / 42 行**，渲染 7ms、
   排版 <1ms。

   行高不是固定的（域名和命中集合都会折行），所以没有采用「固定行高 + 乘索引」
   那种做法——那样必须给域名列加省略号，而域名正是这个页面要读的东西。这里改为
   **记录每一行的实测高度**：窗口平移时，被移除那些行的高度精确累加进顶部占位，
   剩下各行的绝对偏移完全不变，滚动位置不需要补偿。只有「估计值被实测值修正」
   时才补一次 `scrollBy`。首次渲染后还会用一个实测均值校准估计值——否则 5000 行
   全按 34px 估，总高度比真实值（约 60px/行）少 43%，滚动条长度会在浏览过程中
   一路变化。

   自动刷新（30 秒一次）不再把正在看的位置顶掉：重建前记下视口顶部是第几行，
   重建后按行号恢复，实测漂移 0 行。

2. **行内按钮改为事件委托。** 虚拟滚动每次只重建窗口内几十行，逐个绑定既浪费
   也会让旧节点引用失效，改成在 `tbody` 上挂一个监听器。

3. **请求加了 `AbortController` 与超时。** 查询日志：新请求发出前先掐掉上一发
   （连点刷新、搜索连打、切回前台补刷都会叠加请求，旧响应晚到还会覆盖新结果），
   8 秒超时。面板：只给 GET 加 8 秒超时，**写操作刻意不设**——abort 只中断客户端
   的等待，服务端已经执行完了，这时候报失败反而会让用户以为没生效再点一次。

---

## 0.1.25（2026-12-10）

**面板三处可用性修正：明细弹窗不再横滚、「无应答」能下钻了、查询日志补上「未命中」。**

1. **明细弹窗放宽 + 长内容折行。** 下钻弹窗原来 `max-width: 880px`，而「域名 +
   一长串 IPv6 应答 + DoH 上游」三列根本装不下，`white-space: nowrap` 又把整张表
   顶出弹窗，只能拖底部横条才能读到应答后半截。现在宽度改为
   `min(1180px, 94vw)`；应答列从 `nowrap` 改为折行（正常在逗号处断开，只有单个
   token 比列还宽时才 `overflow-wrap: anywhere` 硬断），上游列同样放开；域名列
   自己 `break-all` 把宽度让给应答。窄窗口仍退回视口宽度，不会顶出屏幕。

2. **修复「无应答」卡片有数字、点进去空白。** `local_with_nov6()` 在 AAAA 应答为空
   时累加了 `noanswer` 计数器，返回的动作却写死为「直连」。而明细接口是按
   `action_kind()` 归类日志的，于是这个计数器涨了、日志里却一条 `action == 无应答`
   都没有：卡片显示 34、弹窗空列表；同时「直连」明细的扫描数比计数器多出同样多的
   行（实测 396 vs 362，差值 34 正好等于无应答数）。现在空应答返回「无应答」，
   计数器、动作、明细三者对齐。

3. **查询日志新增「未命中」筛选。** 按**命中集合**判定，不是按动作：规则集在
   `tags()` 里对「一个集合都没命中」直接返回字面量「未命中」，所以筛的是标签，
   命中的是首次访问、不属于任何已加载集合的新域名。它**不是**「缓存未命中」——
   一个域名哪怕缓存里有，只要不在任何集合里，命中集合仍然是「未命中」。
   查询日志同时新增「本地空应答」筛选，见第 4 条。

4. **「本地空应答」从「屏蔽」里拆出来。** `记忆无记录` 是引擎学到「这个域名没有这个类型的
   记录」后本地回 NODATA，客户端拿到的是空答案，什么都没被拦；但它以前和黑名单、广告规则
   一起计入 `blocked`，把「屏蔽」虚高了一个数量级（实测 1198 条里 1100+ 是它，
   点进去也全是这些，真正的拦截反而被淹掉）。现在：

   - 新增计数器 `local_empty`，`/api/stats` 新增 `local_empty` 字段，
     `action_kind("记忆无记录")` 从 `block` 改为 `empty`；
   - 面板「分流去向」多一张「本地空应答」卡片，可下钻（域名 · 类型 · 动作 · 次数 · 最近）；
   - `reject()` 拆成 `reject()` / `reject_empty()` 两个入口，共用 `reject_record()` 落日志，
     查询路径上只多一次 `stat()`（一次 relaxed `fetch_add`，无锁、无分配）。
     顺带修正：`reject()` 原本直接 `stats.blocked.fetch_add`，绕过了 `stat()` 的
     `BG_REFRESH` 保护——后台 stale 刷新重走流水线时会重复计数，现在一并走 `stat()`。

---

## 0.1.24（2026-12-09）

**日志不再写两份，并按三个月轮转。**

`logging::log` 原本在写文件之后无条件 `eprint!` 一份，而 LaunchDaemon 的
`StandardErrorPath` 指向 `state/stderr.log` —— 于是每一行日志在磁盘上存在两份，
两个文件同步增长且都没有上限（实测 1.5 天 67 KB + 72 KB）。现在：

1. **只在必要时回显。** 日志已成功落盘、且 `stderr` 不是终端（`isatty(2)` 为假，
   即 launchd 环境）时不再 `eprint!`。前台运行时 stderr 是终端，照旧在屏幕上
   回显，调试不受影响。落盘失败时仍然回显，避免磁盘异常导致日志彻底消失。
2. **轮转。** 新增 `[log] rotate_days`（默认 90）与 `[log] rotate_mb`（默认 32）。
   超期或超体积时把 `dnsdk.log` 改名为 `dnsdk.log.1`（覆盖上一代，只留一份），
   随后重新打开空文件。检查每分钟最多一次，不在查询路径上；改名失败则继续追加
   原文件，宁可日志偏大也不丢日志。
3. 启动时立即判一次，长期不重启的实例也能按时轮转。

`config.toml` 两个新键都有 serde 默认值，旧配置无需改动。

新增测试：`old_log_is_rotated_and_the_previous_copy_replaced`、
`fresh_log_is_left_alone`、`oversized_log_rotates_even_when_it_is_new`、
`rotation_can_be_disabled`。

**附：** 修正 `config.toml` 顶部仍写着「只读引用 /Applications/mosdns」的过期注释
（0.1.2 起数据自持）。**部署后需要手动删掉旧的 `state/stderr.log`**，它不会再增长。

---

## 0.1.23（2026-12-09）

**白名单可以放行被广告规则误拦的域名。**

`httpdns` 规则集里有 `||mcdn.bilivideo.cn^` —— B 站的 P2P CDN 节点。B 站播放器
先试 P2P 再回退普通 CDN，于是连续 8 个镜像都拿 NXDOMAIN 才回退到 `upos-*`，
表现为视频「一卡一卡」、页面中心显示几十 KB/s。0.1.22 及之前 `whitelist.txt`
对它无效，因为 `MARK_ADGUARD` 在路由判定之前就返回了 NXDOMAIN。

现在 `adguard_blocks()` 的判定改为「命中广告规则 **且** 未命中白名单」才拦截。
`@@||` 例外语法仍然不支持（legacy 解析器只建黑名单，没有减法机制），放行只能
靠白名单。语义上与 0.1.22 的 `manual_route()` 一致：操作者的显式意图高于第三方
规则集。

新增测试：`whitelist_outranks_the_ad_block_list`。

**附：运行数据。** `data/rule/whitelist.txt` 增加 `domain:mcdn.bilivideo.cn`。

---

## 0.1.22（2026-12-09）

**名单审计后的归位修复。** 三处代码改动落在启动路径与决策分支上，DNS 查询
热路径只多了一次 `u32` 位测试（`has()` 内联后与原来同量级）。

1. **黑名单改为最先应答。** 原来顺序是 `NOV4` → `NOV6` → `BLOCKLIST`，一个
   同时被拉黑、又被记忆成「无 A 记录」的域名会得到 A 查询 NODATA、AAAA 查询
   NXDOMAIN 两种答案。黑名单是「永不解析」的明确指令，现在它对所有类型都先
   返回 NXDOMAIN。
2. **学习记忆不再覆盖手工名单。** `push.apple.com` 同时存在于 `whitelist.txt`
   和 `nov4rule.txt`，原来 `NOV4` 抢先，A 查询永远 NODATA，白名单那一行等于
   没写。现在命中 `MARK_WHITE` / `MARK_GREY` / `MARK_REALIP` 的域名跳过
   `NOV4` / `NOV6` 拦截 —— 手工名单是操作者的明确意图，优先级高于一条陈旧的
   自动记忆。
3. **启动加载自学习名单时过滤非法主机名。** `load_text_domains` 原来接受
   `full:` / `domain:` 之后的任意文本，于是从 mosdns 的 `domain_output` 带过来
   的「命中次数 + 日期 + 域名」脏行（`full:0000000001\ 2026-11-02\ host`）每次
   启动都被读进匹配器、每次落盘又被写回去。现在复用 `is_learnable`
   （已从 `learn.rs` 提到 `rules.rs`，两条路径共用一套校验）。
4. **分流调试面板显示前置拦截。** `inspect()` 原来只算 `route_v4`，而
   `handle()` 会在它之前就因黑名单 / `hosts` / `NOV4` / `NOV6` 应答。于是
   `ip.istatmenus.app` 在界面上显示「灰名单 / Fakeip」，实际却返回 NODATA。
   新增 `gate` 字段（含命中的 mark 与文字说明），前端用警示色单列一行。
   同时 `inspect()` 现在会先规范化域名（去尾点、转小写），与 `handle()` 一致。

新增测试：`loader_drops_mosdns_era_junk_lines`、
`is_learnable_accepts_only_host_characters`。

**附：运行数据修复（不在仓库内，已对运行目录生效）。**

- `data/rule/blocklist.txt` 的两条正则 `^.*.lan$` / `^.*.arpa$` 补上转义，
  改为 `^.*\.lan$` / `^.*\.arpa$`。未转义时 `a.mylan` 这类域名会被误判为
  黑名单。
- `data/rule/blocklist.txt` 删掉与 `hosts.txt` 重复的那条 Prime Video 遥测域名，
  保留 `hosts.txt` 里同一域名的 `127.0.0.1 ::1` 回环 —— 原来 `blocklist`
  先命中，`hosts` 那一行完全无效。

---

## 0.1.21（2026-12-09）

**一次外部代码审查后的加固。** 四条代码修正 + 两处文档纠正，全部落在冷路径
或极低成本路径上，DNS 查询热路径没有新增指令。

1. **SOCKS5 配置失败改为 fail-closed。** 原来 `build_client` 里
   `if let Ok(p) = reqwest::Proxy::all(...)` 会把解析不了的代理串静默跳过，
   最后的 `b.build().unwrap_or_else(|_| Client::new())` 更会退化成**无代理、
   无固定地址**的裸客户端 —— 等于把境外 DoH 查询直接发出去。现在
   `build_client` / `Upstream::new` 返回 `Result`，`Group::from_cfg` 向上传播，
   构建失败就在日志里报错并回退到 `config.toml` 基线（基线也坏才 `exit(2)`）。
   `reset()` 失败则保留旧客户端（它仍带代理，比裸客户端安全）。
2. **启动时对 `state/socks5.txt` / `state/ecs.txt` 跑与 WebUI 同一套校验。**
   手改坏的覆盖值不再被无条件注入，而是警告后回落到 `config.toml`。
3. **负缓存 TTL 两处修正**（RFC 2308 §5）：
   - `cache_ttl` 改为 `min(SOA.MINIMUM, SOA 记录自身 TTL)`，原来只取 MINIMUM；
   - `set_ttl_all` 同时改写 Authority 区的 SOA。原来只改 Answer 区，而
     NXDOMAIN / NODATA 的 Answer 区是空的，等于客户端每次命中的负答案都带着
     原始 SOA TTL 回去，可能在本机已经重新验证之后仍把域名当「不存在」缓存着。
4. **缓存键补上 QCLASS，命中时恢复本次请求的问题区。** 原来
   `example.com CH TXT` 与 `example.com IN TXT` 会命中同一条；命中又只替换 DNS ID，
   缓存里的 qname 大小写是首次查询时那个，用 0x20 编码的客户端会当成伪造包丢弃。
   落盘格式（DRC2）没有 qclass 字段，`save` 只写 IN 条目、`load` 按 IN 还原，
   因此升级不丢已有缓存。
5. **文档纠正：dns.google 不是「误抄」。** `upstream_overrides.json` 的
   `foreign[0]` 是 `enabled: true` 的 `https://dns.google/dns-query`
   （`dial_addr: 8.8.8.8`），即 mosdns 运行时真实在用的配置。dnsdk 用
   `8.8.8.8` 的 IP URL 属于有意简化（省掉对 `dns.google` 的解析依赖），
   两者是同一套 Google Public DNS 后端。详见 0.1.3 条目下的更正。
6. **`max_inflight` 注释改为准确表述。** 它是**按监听器**独立计数而非全局预算，
   满载理论值 7 × 512 在竞速场景可能超过 plist 的 4096 fd 软限制；同时删掉
   「满了不丢包」的说法 —— 应用层背压不阻止内核缓冲区满时丢包。

新增测试：`negative_ttl_takes_the_tighter_of_soa_ttl_and_minimum`、
`set_ttl_all_rewrites_the_authority_soa`、`qclass_is_part_of_the_identity`、
`a_broken_socks5_fails_the_build_instead_of_going_direct`。
50 测试通过，`clippy --all-targets -D warnings` 干净。

## 0.1.20（2026-12-09）

**唤醒后不再连着重置两次连接池。**

实测四次休眠唤醒，每次都是这个序列：`wake detected` 重置一次 → 约 6 秒后网卡
指纹变化又重置一次（无线重新关联）。第二次把第一次刚握手好的 TLS 会话池整个扔掉，
对 DoH 成员等于白做一次完整握手。

- `reset_upstreams()` 加 10 秒去抖：窗口内的第二次调用只记一行
  `upstream reset skipped: pools were rebuilt Ns ago`，不再重建。
  窗口取 10 秒，既能吞掉「唤醒 + 网卡变化」这一对，又不至于把「换个 Wi-Fi」
  这种真事件也吃掉。
- 面板上的「重置」按钮走 `reset_upstreams_now()`，无条件生效——手动点击就该
  说到做到，不该被去抖挡掉。
- 顺带把日志拆干净：`wake detected (...)` / `network change settled` 只说明
  原因，是否真的重建由 `reset_upstreams` 自己那一行说明，不会再出现
  「说在重置但实际跳过了」的自相矛盾。

## 0.1.19（2026-12-09）

**`hosts` 支持「只写域名 = 拒绝」，用 NODATA 代替指向 0.0.0.0。**

上一版把 `ip.istatmenus.app` 钉到 `0.0.0.0`，能挡住上游往返，但 0.0.0.0 是个
合法地址——macOS 会把它当本机地址去连，等于让客户端去敲 localhost 的 443。既然
本来就不想让它解析，直接拒更干净。

- `load_hosts` 不再丢弃「有域名、没地址」的行：这类条目以空列表留在表里，
  `response_for_hosts` 于是回一个 `NOERROR + 0 条记录`（NODATA）。
  它既不是「域名不存在」（NXDOMAIN 才是那个意思），也不指向任何地址。
- 走的是 `hosts` 分支，所以不计入 `blocked` 统计，也不打「黑名单」标签——拦截数
  不会被这类噪声污染。
- 新增测试 `hosts_name_without_address_means_nodata`。

## 0.1.18（2026-12-09）

**`hosts` 必须排在缓存前面，否则加了等于没加。**

0.1.17 刚挂上 `hosts` 就撞上了：`ip.istatmenus.app` 早就有一条 FakeIP 的缓存
（`250.0.0.2`，灰名单走 fakeip 上游），`dig` 出来还是那个旧地址。原因是 `hosts`
的判定写在缓存查询**之后**——只要缓存里有答案，`hosts` 那一行就永远轮不到，
而响应缓存的 lazy 窗口是 3 天。

- 把 `hosts` 判定移到主缓存查询之前。`hosts` 是显式本地覆盖，语义上就该压过
  缓存（`/etc/hosts` 也是这么做的）。空表时仍然只是一个 `bool` 判断，代价不变。
- 类型屏蔽（`block_aaaa` / `block_soa_ptr_https`）与黑名单/广告屏蔽仍然优先于
  `hosts`，本次没有改变这些既有优先级。

## 0.1.17（2026-12-09）

**跑满 11 小时之后的复盘：三处小修，热路径零新增开销。**

- **`fail` 不再只有累计值。** 上游成员新增 `last_fail`（Unix 秒，0 = 从未失败），
  面板上的失败数只在「最近一次失败在 1 小时内」标红，超过就转琥珀色，鼠标悬停
  显示「累计 N 次，最近一次 X 前」。起因是 05:02 路由器重启让三个国内成员的
  `fail` 永久停在 14，看着像线路一直在坏——而这个计数本来就不衰减。写时钟只发生
  在失败路径（那里已经等了整个超时），成功路径一个指令都没加。
- **国内组超时 3000 → 1200 ms。** 国内 UDP 上游平时 10~30 ms，3 秒意味着断网时
  客户端要干等 3 秒（05:02 那 14 条失败全是 3003 ms）。国外组保持 3000——TLS +
  SOCKS5 握手本身就可能几百毫秒，压太紧会误判。
- **`hosts` 正式挂上，顺手去掉了它原有的开销。** `txt_hosts` 从空改为
  `["rule/hosts.txt"]`，`load_hosts` 对文件缺失只警告不致命（其他 IO 错误仍然
  报错）。同时把 `hosts_lookup` 并进 `handle` 里已有的那次 `load_full`——原来每个
  走到这一步的查询都要多一次 `ArcSwap` 加载加一次 `Vec` 克隆，现在是空表时一个
  `bool` 判断。用途是把 `ip.istatmenus.app` / `ip6.istatmenus.app` 这种「客户端
  每 40 秒轮询一次、但自己并不需要」的域名钉成本地应答。

测试 45 通过（新增 `note_fail_stamps_the_clock`），`clippy --all-targets -D warnings` 干净。

## 0.1.16（2026-12-09，未单独发版，已包含在 0.1.17 中）

**`mark = 0` 不再自称「未命中」。**

查「为什么日志里从没见过未命中」时发现的：`mark_tag` 的兜底分支把 `0` 也映射成
「未命中」，而 `0` 的真实含义是**分类之前就被答掉了**——`block_aaaa` /
`block_soa_ptr_https` 的类型屏蔽、`节点解析` / `强制国外` 这类调试入口的缓存命中、
`hosts` 命中，全都带 `mark = 0`。这些查询压根没进匹配，说它「未命中」是假话：
本地缓冲区 61 行里 17 行的 `mark_tag` 是「未命中」，其中 16 行其实是「类型屏蔽」
（浏览器发的 `HTTPS` / `AAAA` 查询），只有 1 行是真未命中。

- `mark_tag(0)` 现在返回空串。日志高亮是拿 pill 文本比 `mark_tag`，空串不匹配任何
  pill，正好等于「没有单一驱动集合可高亮」——界面上看不出变化（那一列本来取的是
  `ctx.tags`），但 `/api/logs` 与 `/api/slow` 返回的字段不再撒谎。
- 新增测试 `mark_zero_names_no_set`。

顺带把 0.1.15 里那个「未命中只在第一次查询出现」的行为写清楚：域名首查后立刻被学进
`记忆直连` / `记忆代理` / `记忆无V4`，之后命中集合那一列显示的就是记忆项，所以
「未命中」一个域名一生只出现一次；常见站点又被 geosite 全覆盖，连分类都不进。

---

## 0.1.15（2026-12-09）

**一次全面自检。** 结论是热路径已经没有值得动的优化（缓存命中 0.13 ms、首查
成本全在上游），所以这一版只改了三处「会出事」和两处「白花钱」的地方，分流语义、
缓存策略、并发竞速依旧一行未动。

1. **`state/upstreams.json` 写坏不再让服务起不来。** 原来 `Engine::new` 里三个
   `Group::from_cfg(...).expect(...)`：只要这个文件里有一个地址解析不了（手改错、
   写到一半断电、从别处拷来的半截文件），进程直接 panic，而 `panic = "abort"`
   在 launchd 下表现为**无限重启循环**——偏偏能修它的 WebUI 就活在这个进程里。
   现在改成三级：先用覆盖值构建 → 失败则 `log_warn` 并退回 `config.toml` 基线
   （`foreign` 的退路保留 socks5，因为那只是个字符串，不会构建失败）→ 基线也坏
   才 `log_error` + `exit(2)`，日志里能直接看到是哪个地址、错在哪。
   `foreign_ecs` 构建失败原本是 `.ok()` 静默消失，现在也会警告一句。
2. **API 请求体加了 64 KB 上限和 5 秒读超时。** 原来按 `Content-Length` 无上限地
   往 `Vec` 里读，且读循环没有超时：本机任一进程只要声称 `Content-Length: 10GB`
   再慢慢喂，就能把这个 task 的内存顶到 OOM——解析器跟着一起死。带 body 的接口
   只有 `POST /api/upstreams` 一个，64 KB 绰绰有余。
3. **缓存淘汰不再克隆全部 key。** `evict` 原来把 10 万条 `Key`（每个含 `Box<str>`）
   全 clone 一遍再 `select_nth` 挑最冷的，等于**持着全局缓存锁做 10 万次堆分配**，
   满容量后每约 1 万次插入就停顿一次。改成只收集 `u64` 的 `last_used`
   （一次分配），选出截断值后用 `HashMap::retain` 按值删除，零 key 克隆。
   `last_used` 来自单调计数器，截断处不会误伤热条目。顺带把 `drop_n` 夹到
   `len - 1`：`10 % + 1` 这个超额修剪在容量只有 1~2 时会想删掉整张表，
   连刚插入的那条也删——现在无论容量多小，最新一条一定留得住。
4. **`Cache::get` 从三次查表减到一次**，命中路径少一次 `String` 分配
   （原来 `label.clone()` 再 `.to_string()`）。改动在锁内，语义不变。
5. **`handle()` 里 `rules` 只 `load_full()` 一次**：`marks` 与 `tags` 必须看到同一代
   规则，两次加载之间若有 reload 落进来，会出现「mark 集来自旧规则、tag 名来自新
   规则」的错配。顺手省一次原子操作。

**明确不做的事**（都量过，收益远小于风险）：`top` / `cache` 两把全局 `Mutex` 在
7000 QPS 以下没有可测争用，改成分片属于重构；每查询 2~3 次字符串分配在 0.13 ms
的命中延迟里是噪声；日志同时写 `state/dnsdk.log` 和 stderr（launchd 再重定向成
`stderr.log`）确实写了两份，但每天只有几十 KB，留着方便前台调试。

---

## 0.1.14（2026-12-09）

**WebUI 第三轮：把「能开关」变成「能增删改」。** 两件事：SOCKS5 / ECS 可编辑，
规则集可编辑、可删除、可新增。只动了面板和 `srs/*.json` 描述文件，
DNS 查询热路径、分流语义、缓存、并发竞速一行未动。

**A. SOCKS5 / ECS 变成面板里可以填的输入框。** 只影响 `foreign` / `foreign_ecs`
两个组，且只在有人点「保存」时才重建这两个组。

1. **诊断页「上游」面板底部新增 SOCKS5 + ECS 两栏 + 保存按钮**，对应原版 mosdns
   「SOCKS5/ECS IP」那张卡片。
   0.1.13 把 `ecs` 改成空值后，唯一的填法是用文本编辑器改 `config.toml` ——
   但 `install.sh` 每次部署都会用仓库里的 `config.toml` 覆盖 `$DST/config/`，
   手改的值下次升级就没了。这正是 0.1.13 里「不做成输入框」的理由反过来咬人的地方：
   不做输入框，用户就只能改一个会被覆盖的文件。
   - `GET /api/group-settings` 返回两者当前值与落盘路径；
     `POST /api/group-settings`（`{"socks5":…,"ecs":…}`）同时改两者。
   - **先校验再落盘，两个值要么都生效要么都不生效**：`socks5` 必须是 `host:port`
     （拒绝 `socks5://…`，否则会拼成 `socks5h://socks5://…`，查询全挂），
     `ecs` 必须是纯地址（拒绝 `240e::/20` 这种带掩码写法，前缀长度由
     `dnsmsg::add_ecs` 固定为 /24 与 /56）。空串对两者都合法：直连 / 不带 ECS。
   - 分别持久化到 `state/socks5.txt` 与 `state/ecs.txt`，**与 `config.toml` 分开**。
     `install.sh` 不碰这两个文件，所以重新部署后依然保留。启动时 `Engine::new`
    读它们覆盖 `config.toml` 的基线值，日志打一行 `group settings from state: …`。
   - 保存即生效：`Engine::rebuild_with` 用**当前活着的地址列表**重建组
     （不是用 `config.toml` 的基线，否则界面上加过的上游会被悄悄丢掉），
     然后 `ArcSwap::store` 换掉。代价是这两个组的每成员计数与连接池清零——
     输入新值不是热路径事件，可以接受。
   - `socks5` 同时作用于规则集的在线更新下载（`update_srs_set` 改用 `engine.socks5()`
     这个**实时值**，而不是 `config.toml` 的静态值）：否则在面板里改了代理端口，
     「更新」按钮会静默失效。`domestic` / `fakeip` 始终直连，绝不能被这条设置带偏。
2. **「恢复 config.toml 基线」现在连这两个值一起清空**，并删掉 `state/socks5.txt`
   与 `state/ecs.txt`。只回滚地址、把 socks5 留在原处，会得到一个既不是文件内容、
   也不是用户刚点下那一刻预期的状态。确认框里明确写清了这一点。
3. **前端 30 秒轮询不会冲掉正在输入的值。** `loadGroupSettings()` 只在输入框没有焦点
   时回填，与名单编辑器同样的处理。

**B. 规则集可以编辑、删除、新增。** 规则集表格每行多了「编辑」，非必需的多了「删除」，
表格下方多了「＋添加规则集」。

4. **`POST /api/rules/set`** — `{op:"add"|"update"|"delete", file?, name?, set:{…}}`。
   `file` + `name` 定位**原始条目**（`update` / `delete` 必需），其余全部来自 `set`，
   所以「改名」和「改类型」是同一个操作：删掉旧元素、插入新元素。
   - **写入哪个 `srs/*.json` 由 `type` 决定**，而不是由请求指定：优先选已经装着同类型
     条目的那个描述文件，否则回落到内置文件名，但**必须已被 `config.toml` 的
     `srs_config` 声明**——写进未声明的文件，面板上看着保存成功，重启后根本不加载。
   - 校验：名称非空且 ≤64 字、全局唯一；类型必须是 5 种之一；`files` 必须是
     `rules.dir` 下的相对路径（拒绝绝对路径、`..`、反斜杠）；`url` 只能 `http(s)://`
     或空；更新间隔 1~720 小时。`files` 支持数组（mosdns 原格式），面板里用逗号分隔。
   - **添加时若本地文件不存在且填了 URL，会立即下载一次**（经实时 socks5）。
     下载失败则整个保存失败、不写入条目——一个指向不存在文件的条目在面板上
     和「规则集坏了」长得一模一样，不如直接报错。文件已存在时只在**路径变化**时
     重新数条目，不会因为改个名字去重解析 20 MB 的 `.srs`。
   - **三个必需规则集不给删除按钮，也不能改类型**：`geositecn`（中国域名）、
     `geositenocn`（非中国域名）、`geoipcn`（中国 IP）。判断依据是「该类型只剩一条」，
     所以同名多份时仍可删多余的。删掉最后一条，分流表里就只剩「未知」。
   - 删除**只移除条目，不删本地文件**：一个 × 就悄悄删掉 20 MB 规则集，
     不是面板该做的事。
5. **类型标签按操作者的语言写。** 下拉里是「订阅代理 / 订阅直连 / 中国域名 → 直连 /
   非中国域名 → 代理 / 中国 IP → 直连」，而不是 `cuscn` / `cusnocn` 这种键名；
   表格里仍显示原始键名，方便和 `config.toml` 对照。
6. **顺手把「先下载到本地再引用」写进面板说明。** 运行时只读 `data/srs/` 下的文件，
   断网也能解析；`url` 只在点「更新」时使用。这一点之前只存在于文档里。
7. **分流页改成左右两栏。** 单列堆叠时，饼图和热点域名右边空掉半屏，而规则集
   在下面被挤成一条窄表。现在左栏 330 px 放饼图 + 热点域名 + 分流调试，
   右栏 `minmax(0, 1fr)` 给规则集和名单管理。窗口窄于 1080 px 时退回单列。
   - 分流调试**放在左栏底部**而不是右栏末尾：左栏只有饼图和热点域名时，
     右栏比它高出 500 px，底下一大块空白反而更不协调；把最矮的一块挪到左下正好配平。
   - 规则集表格的固定列宽一起收紧（启用 50 / 类型 96 / 条目数 84 / 上次更新 118 /
     三个按钮各 56），并给「上次更新」加 `nowrap`——此前 1280 宽的窗口下
     日期会被压成两行，表格看着像挤坏了。
   - 只改 CSS 布局，三个 pane 的轮询和切换逻辑没动。
8. **条目数不再缩写成 `110.2k`。** 改成带千分位的完整数字（`110,177`）。
   这个数字的用途是「这次更新到底拉到东西没有」，缩写成 k 之后看不出比上次少了
   500 条。统计卡片、热点域名次数那些大数字仍是缩写——那里看的是量级，不是精度。
9. **页面不再居中留白，三个标签页都铺满窗口。** 此前 `main` 有 `max-width: 1240px`，
   1920 的屏幕上左右各扔掉 340 px。现在上限抬到 2200（只有超宽屏才封顶）。
   - 右下角那颗悬浮刷新按钮会压住表格最后一列，所以右侧固定留 72 px 给它，
     左侧保持 26 px——这是唯一的非对称，不这么做「删除」按钮会被圆钮盖住。
   - 规则集表格多一列**「本地文件」**，只在窗口 ≥1500 px 时出现。名称列原本会
     独占多出来的几百像素变成一片空白，用它填上，顺便让人一眼看到规则集存在哪。
     窄屏直接隐藏，否则 9 列挤不下。
   - 开关网格的最小列宽从 240 提到 280：铺满后 7 个开关挤在一行会把
     「屏蔽 SOA/PTR/HTTPS」截成省略号，现在自动换成 6+1 两行，标签完整。
10. **导航标签居中、加大一号并加粗。** 三个标签从贴着左边缘的 13.5 px 常体，
    改成 15 px / 600（选中 700）的居中胶囊。
    - 居中用 `justify-self: center`，再补 `margin-right: -46px`：`main` 右边比左边
      多留了 46 px 给悬浮刷新按钮，内容区中心因此左偏 23 px，不补的话胶囊看着
      总差一点点。窄屏（≤760 px）退回整行平分，负 margin 同时归零。
    - 未选中也加粗到 600 而不是只加粗选中项：切换时文字宽度不变，胶囊不会抖。
    - 「条目数」列头加了 `title` 说明——geoip 类数的是**合并后的 IP 段数**，
      不是 IP 个数（`geoip_cn` 3,679 段，实际覆盖 2.85 亿个 IPv4 地址），
      否则很容易误以为规则集没下全。
11. **统计卡片拆成两块面板。** 原来十张卡挤在一张网格里，只能靠标签后面一枚小箭头
    区分能不能点，等于没分开。现在拆成两块：
    - 「运行统计」（总查询 / QPS / 缓存命中 / 平均耗时 / 上游失败）——纯数字；
    - 「分流去向」（代理 / 直连 / 屏蔽 / 无应答 / 缓存条目）——每张可下钻，
      标签加深一档（`--text-2`），右上角挂 accent 圆底箭头，hover 时圆底填实。
    `renderCards` 按有没有 `data-kind` 把 items 分给两个容器，点击/键盘事件
    两个容器都绑。
12. **分流页改成 2×2 网格 + 通栏调试，两栏等宽。** 此前是「左栏三块 / 右栏两块」
    两条长列，两列高度差几百像素，底下空一大块。
    - 第一行：分流结果统计 | 规则集；第二行：热点域名 | 名单管理；
      第三行：分流调试通栏。两栏 `minmax(0,1fr) minmax(0,1fr)`，各占一半。
    - 行高按该行最高的那块算，矮的那块**拉伸填满**（panel 改成 flex 列，
      内部 `.scroll` 吃掉剩余高度），所以不会出现「面板底下空半屏」。
    - 调试面板通栏后输入框不再拉成一米长：左边 400 px 放输入 + 结果，
      右边留给 17 个 mark 图例；窄屏自动折成一列。
    - **「本地文件」列改用容器查询**（`@container (min-width: 1000px)`）：
      等宽后每块只有 ~890，按窗口宽度判断会误判成「够宽」而挤爆表格。
    - 窗口窄于 1560 退回单列——两栏各要 ~710 才放得下 8 列规则集，
      再窄会把「删除」挤出面板。
    - 热点域名在宽栏里重新分配列宽：域名列按内容收缩（`width:1px` + `nowrap`）、
      次数列钉死 64 px，富余宽度全给进度条，条子从域名右边一直画到次数左边，
      像一张条形图。原来富余宽度会被最后一列吃掉，条子缩成中间一小截。
13. **查询日志加「复制域名」列。** 每行域名后面一个图标按钮，点一下复制，
    图标换成对勾 1.2 秒，不用再手动划选。
    - 面板多半是 `http://192.168.x.x:9099` 打开的，**不是安全上下文**，
      `navigator.clipboard` 在这些地址上是 `undefined`，所以留了
      `execCommand("copy")` 的退路——否则按钮点了没反应。
    - 复制失败时按钮变红 1.2 秒，不弹 toast。
14. **「命中集合」里高亮真正生效的那一条。** 一个域名常常同时命中好几个集合
    （`灰名单|记忆代理|订阅代理|订阅代理补充`），原来四枚灰胶囊并排，看不出到底听谁的。
    - 生效的不是字符串里第一个 —— 字符串按 **mark 编号**排（1→16），而判定走的是
      `route_v4` 的链（REALIP → 灰名单 → 白名单 → … → 订阅代理补充 → 订阅代理 → 学习）。
      典型反例：`记忆代理|订阅代理` 里订阅代理排在后面，但它在链里更靠前，赢的是它。
    - 后端新增 `engine::driving_mark(marks)`，`/api/logs`、`/api/slow`、`/api/match`
      各多给一个 `mark_tag` 字段；前端按名字匹配加 `.hi` 高亮。
      **不在前端维护第二份优先级表** —— 那种副本迟早和 `route_v4` 漂开。
    - 日志页与分流调试两处都生效，并带 `title` 提示「决定本次走向的就是这一条」。
    - 单条命中（如「类型屏蔽」，mark=0）不高亮：没有歧义，也就不需要指认。

---

## 0.1.13（2026-12-08）

**WebUI 第二轮：把「能看到」变成「能操作」。** 后端新增 5 个端点，DNS 查询路径未改，
分流语义、缓存、上游竞速与 0.1.12 一致；唯一新增的运行时行为是每分钟一次的上游探测。

1. **规则集改成表格，可启停、可更新。** 此前只有「名字 + 条目数」的汇总，
   既看不出某个订阅集是被停用还是加载为空，也没法在界面里开关或刷新。
   现在按 `srs/*.json` 的每个条目一行，显示启用开关、类型、条目数、上次更新。
   - `POST /api/rules/toggle`：改写 json 里的 `enabled`（临时文件 + rename 落盘），
     然后 reload。`load_store` 只加载 `enabled:true` 的条目，所以这个开关重启后依然有效。
   - `POST /api/rules/update`：按 `url` 经 `upstream.foreign.socks5` 下载，
     覆盖 `files` 指向的本地文件，重算 `rule_count`（srs 走 `srs::load`，txt 数有效行）、
     写 `last_updated`，然后 reload。
   - `/api/rules` 新增 `srs_sets`：直接透出描述文件内容，`file` + `name` 唯一定位一行。
2. **名单管理：左侧列表 + 右侧原文编辑。** 和原版 mosdns 相同的操作方式。
   `GET /api/lists?name=…` 读原文，`PUT /api/lists?name=…` 写回并 reload。
   只接受 config 里 `txt_*` 声明过的六个名字（白名单 / 灰名单 / 黑名单 /
   !CN fakeip filter / DDNS 域名 / 直连 IP），`name` 不参与路径拼接，
   `../../etc/passwd` 这类输入直接报错。每次保存前留一份 `xxx.txt.bak.<epoch>`。
3. **分流结果统计（饼图）。** `Stats` 新增 `by_mark[18]`，`finish()` 按最终 mark 计数，
   `/api/stats` 输出 `by_mark`。饼图与右侧列表同源，颜色按 mark 固定，
   不会因为轮询顺序变化而换色。
4. **上游加「探测」列（按需触发，不做定时任务）。** 这一列解决的是一个真实的误导：
   `2400:3200::1` 一直是 `tries` 在涨、`ok` 恒为 0、平均显示「—」，因为并发竞速里它
   总被更快的 `211.136.192.6` 抢先，任务被 `abort_all()` 取消，而被取消的任务不记
   `ok`/`fail`、也不累加 `total_ms`。它不是不可达——实测 20 ms。
   实现上刻意**不**起后台定时器：`Upstream::probe` 只在点「测试延迟」时调用
   （`POST /api/upstreams/probe`），单发查询、复用抽出的 `exchange()`、不碰
   `tries`/`ok`/`adopted`。3 个境外 DoH 每次探测要付一次 TLS 握手，做成每分钟
   定时任务就是纯为展示值付流量，不值得。不点按钮就不发任何包。
5. **热点域名移到分流页最前面。** 它是打开分流页最常看的一张表。
6. **零时间不再显示成 `1-01-01 06:55`。** json 里 `last_updated` 为
   `0001-01-01T00:00:00Z`（Go 零值，表示从未更新）时显示「—」。
7. **ECS 默认改为空，需要时手动填。** `[upstream.foreign_ecs] ecs = ""` 表示
   不带 ECS。此前默认值 `2408:8888::8` 是联通段，对移动宽带用户可能让 CDN 选到
   跨网节点，而且是个不透明的硬编码。现在留空，注释里写清填法（电信 `240e::/20`、
   联通 `2408::/20`、移动 `2409::/20`，或运营商给的 IPv6）。
   仍不做成面板输入框：改它要重启进程才生效，输入框会制造「改了没反应」的错觉。

---

## 0.1.12（2026-12-08）

**WebUI 第一轮改造。** 只有界面和 `/api/rules`、`/api/switches` 的返回结构变化，
分流、缓存、上游、并发这些一行未动，DNS 行为与 0.1.11 完全一致。

1. **首页拆成三个标签页。** 原本 7 个 panel 垂直堆叠，要滚三四屏才能看完。
   现在分成「概览」（统计卡片 + 开关）、「分流」（规则集 + 分流调试 + 热点域名）、
   「诊断」（上游表 + 最慢查询）。切换只切 `display`，三个 pane 都在持续轮询，
   切回去不会先空一下再跳数字。选择记在 `localStorage`，支持
   `?tab=overview|routing|diag` 直接定位；日志页的「调试」深链会自动切到分流页，
   否则结果会落在隐藏的 pane 里。
2. **规则集从「名字 + 条目数」改成卡片。** 显示来源徽章（本地文本 / 订阅集 /
   AdGuard / 自学习）、文件大小、最后修改时间，点击展开前 20 条示例。
   此前看不出一个 108 条的白名单和一个 11 万条的 `srs` 订阅集有什么区别，
   也不知道文件什么时候改过。`/api/rules` 相应补充 `source`、`source_label`、
   `path`、`bytes`、`mtime`、`sample` 六个字段；路径全部取自 config 的
   `txt_*` / `adguard_dir`，不硬编码。只有 txt 且小于 256 KB 才读示例——
   `geosite_cn.txt` 那份 1 MB 的 dump 每 30 秒轮询读一遍没有意义。
   展开状态存在 JS 里，30 秒轮询不会把刚展开的卡片收起来。
3. **`/api/switches` 只返回 7 个真正生效的开关。** `prefer_ipv4` / `prefer_ipv6`
   仍保留在结构体里以便旧配置能解析，但没有任何代码读它们；此前它们出现在
   API 返回里，第三方脚本或面板很容易以为「拨了会有效果」。界面上本来就没显示
   （`index.html` 的 `SWITCHES` 只有 7 项），这次把接口也对齐。

---

## 0.1.11（2026-12-08）

**第三方复审（基于 `e1df38d`）的核实结果。** 五条 P0/P1 里两条是误报、一条部分成立，
只修了真正成立的三条；同时纠正了复审开头那串「已完成」里的三处虚构（见下）。

1. **缓存淘汰不再全表排序（真，但频率被夸大 1 万倍）。** `evict` 此前 `collect()`
   克隆全表 10 万个 `Key` 后 `sort_unstable_by_key`，且全程持全局缓存锁。复审说
   「每次 miss 都触发」不成立——`drop_n = over + target/10 + 1 ≈ 10002`，实际是每
   约 1 万次插入触发一次。但那次确实卡 30–80 ms，改为
   `select_nth_unstable_by_key`：只挑最冷的 `drop_n` 个，O(N) 取代 O(N log N)，
   比较次数从约 170 万降到 10 万。批量摊销策略保持不变。
2. **切换策略类开关后清缓存（真）。** `set_switch` 此前只 `sw.store()`，已缓存的
   报文继续按旧策略返回，要等 TTL 过期 + 3 天 lazy 窗口才生效，面板看起来像「开关
   没反应」。现在 `leak_mode` / `block_invalid` / `block_aaaa` /
   `block_soa_ptr_https` / `adguard` 变更后 `cache.flush()`，并在日志里记条数。
   `cache` / `route_learning` / `prefer_*` 不影响已存答案，不清。
3. **`dump` 串行化（真）。** 临时文件名固定为 `path.with_extension("tmp")`，定时
   落盘、`/api/cache/save`、退出落盘三者撞上会互相写坏。新增 `dump_lock: Mutex<()>`
   只串行化 `dump`，查询路径完全不碰这把锁。
4. **新增 2 条测试**：`eviction_under_pressure_keeps_the_hot_and_the_new`（多轮淘汰下
   热点与新条目都必须存活）、`concurrent_dumps_do_not_corrupt_the_file`（4 线程并发
   落盘后文件仍能完整 `load` 回来）。共 37 个测试。

**复审中判定为误报、没有改动的部分**（记下来免得以后再被「修」一遍）：

- `path_other` 优先级「写反」——实际 `other_side()` 是 `REALIP → GREY → WHITE →
  CUSNOCN → CUSCN → GEOSITE_NOCN → GEOSITE_CN → LEARNED_FAKEIP → LEARNED_REALIP`，
  与 `route_v4` 逐位一致。复审贴的那段代码不在仓库里。
- `foreign_ecs` 混入 `1.1.1.1` 且 `concurrent = 2`——实际是 `concurrent = 1` +
  只有 `8.8.8.8` 一个成员，运行实例的 `/api/upstreams` 也是这么显示的。
- `api_rule_file_put` / `api_learn_delete` 不清缓存——这两个接口不存在，路由表里没有。
- `inflight` 需要 RAII 守卫——`RefreshSlot` + `impl Drop` 早就做了。

**复审开头「已完成」列表里的三处虚构**：`tls://` DoT 实现（`Target` 没有 `Tls`
变体，0.1.10 只是删掉了文档里的假描述）、AdGuard `@@||` 例外放行（只删了没人读的
`allow` 死代码）、异步日志线程（`logging::log` 仍是同步写盘）。三项都没有实现，
不要按「已支持」来用。

---

## 0.1.10（2026-12-08）

**按第三方审查（commit `2765799`）的核实结果修复 P0/P1。**
审查条目逐条回代码核对过：确认为真的照单修，严重性夸大的按实际影响修，
用词不准的（「锁序倒置」其实是内存与磁盘不一致）在下面注明。

1. **上游异常码不再被当成成功（P0）。** `Upstream::query` 现在看 `response_code`：
   `SERVFAIL` / `REFUSED` / `FORMERR` / `NOTIMP` 返回 `Reply { usable: false }`，
   计入 `fail` 而不是 `ok`。`Group::query` 竞速时**异常码不抢跑**——一个 5 ms 的
   `SERVFAIL` 不会再 `abort_all()` 掉两个正常上游；只有在没人给出可用应答时，
   才把它当兜底返回。同时补上「`concurrent` 之外还有成员时继续尝试」，
   此前 `take(concurrent)` 之后全挂就直接报错（当前配置 `addrs == concurrent`
   触发不了，WebUI 加第 4 个国内上游才会暴露）。
2. **`nov4`/`nov6` 只认可用应答（P0）。** `classify_unknown_v4/v6`、
   `local_with_nov6`、`local_lookup`、`foreign_lookup`、`fakeip_lookup` 全部先判
   `dnsmsg::usable()`：异常码走 `Outcome::bad_rcode`（动作记「上游异常」、不缓存、
   不学习）。此前一次 `SERVFAIL` 会让该域名进 `nov4rule.txt` **7 天**，
   之后 `block_invalid` 直接本地拦掉它的 `A` 或 `AAAA`。
3. **负缓存不再 1 秒过期（P0 同根因）。** 新增 `dnsmsg::cache_ttl()`：答案段为空时
   取 SOA MINIMUM（RFC 2308），无 SOA 用 30 s，上限 300 s。此前
   `min_ttl().max(1)` 把每个 NXDOMAIN 都压成 1 s，等于永久待在 3 天 stale 窗口里。
4. **`:7777/:8888/:2222/:3333/:4444` 的 stale 缓存会刷新了（P0）。**
   四个入口统一走 `Engine::spawn_refresh()`。此前只有主入口刷新，节点口命中过期缓存后
   3 天内一直返回同一个旧 IP 且永不更新——sing-box 解析节点域名（DDNS/CDN，TTL 常见 60 s）
   在节点迁移后会彻底卡死。
5. **刷新做了 single-flight，且不再污染统计。** `refreshing: HashSet<Key>` 保证同一
   key 同时只有一个刷新任务（此前 N 个并发查询 spawn N 个）。刷新任务跑在
   `BG_REFRESH` task-local 里，`stat()` / `learn()` / `record()` 全部跳过，
   不会重复计入「直连/代理/无应答/错误」、不会重复写学习列表、不会多出审计行。
6. **`Cache::dump` 不再冻住整个进程（P0）。** 锁内只取快照（`Key`+`wire`+`expire`+`label`）
   后立即释放，写入用 `BufWriter`，每次 `write_all` 的 `Result` 都向上传播，
   全部成功才 `rename`。此前持全局锁对每条记录做 9 次无缓冲 `write_all` 并 `.ok()` 吞错——
   10 万条时四个入口全部阻塞，写失败还会拿半截文件覆盖旧的正常 `cache.dump`。
   返回值改成实际落盘条数（此前返回 `map.len()`，含被跳过的 FakeIP 条目）。
7. **落盘挪出 worker 线程。** `main.rs` 定时落盘与 `/api/cache/save` 都改走
   `spawn_blocking`。
8. **`Cache::rows` 的解析移到锁外（P1）。** 锁内只挑最新的 `limit` 条并克隆，
   DNS 解析与地址格式化在锁外做。此前面板一刷新就持锁反序列化 10 万条报文。
9. **缓存淘汰改成真 LRU（P1）。** `Entry` 增加 `last_used`，`get` 命中时递增；
   `evict` 按 `last_used` 淘汰。此前按 `stored`（写入时间）淘汰，是 FIFO，
   满 10 万条后先踢掉的是最早写入的高频热点域名。`DRC2` 格式不变，重启后按插入序近似。
10. **非 `A`/`AAAA` 查询按四层优先级分流（P1）。** 新增 `other_side()`，顺序与
    `route_v4` 一致。此前 `path_other` 只看 `geosite_cn`：`whitelist` / `cuscn` 域名的
    `MX`/`TXT`/`SRV` 会被送到 1.1.1.1，`greylist` 里但属于 `geosite_cn` 的域名仍走国内。
11. **安全模式（`leak_mode = false`）的 `AAAA` 不再泄漏（P1）。** `classify_unknown_v6`
    补上 `sw` 参数：先查 `foreign_ecs`，无 AAAA 再回退国内，与 v4 一致。此前无条件直连
    `domestic`，而 macOS 对每个域名都并行发 `A`+`AAAA`，等于整份浏览记录照样进了 ISP DNS。
12. **并发上限 + fd 上限（P1）。** `udp_loop` / `tcp_loop` 各加一个 `Semaphore`
    （`[server] max_inflight = 512`、`max_conns = 256`），满了走背压而不是无限 `spawn`；
    `deploy/com.dnsdk.plist` 增加 `SoftResourceLimits` / `HardResourceLimits`
    的 `NumberOfFiles`（4096 / 8192）。macOS daemon 默认软限制 256，国内竞速一次开 3 个
    socket，突发时很容易 `Too many open files`。UDP 收包缓冲同时提到 8 KiB。
13. **DoH 的两个真 bug。** IPv6 字面量在拼 URL 时补回方括号（此前拼出
    `https://2606:...::1111:443/dns-query`，非法）；`@dial_ip` 用 URL 自己的端口
    （此前写死 443，`http://` 与自定义端口都会连错）。
14. **TCP 客户端不再收到 `TC=1` 残包。** 上游 UDP 截断、TCP 重试又失败时，
    此前会把截断报文原样回给 TCP 客户端——而 `TC=1` 的含义是「请改用 TCP」，
    客户端已经在 TCP 上了，等于给了一个永远补不全的答案。现在回 `SERVFAIL`。
15. **规则热重载会清缓存。** `POST /api/rules/reload` 返回 `flushed`。此前改完
    `whitelist`/`greylist` 热重载，旧答案还要在剩余 TTL + 3 天 lazy 窗口内继续生效。
16. **缓存命中扣减剩余 TTL。** `Hit.ttl_left` 由 `expire - now` 得出，`serve_hit`
    用它改写应答 TTL。此前每次都重放原始 TTL，客户端自己的缓存周期被悄悄拉长近一倍。
17. **上游增删先校验、再落盘、最后发布。** 此前先改 `ArcSwap` 再写 `upstreams.json`，
    写盘失败就出现「内存里已经换了、磁盘还是旧的」，重启后静默回退。
    （审查报告把这条叫「锁序倒置」，实际不存在锁序反转，也没有死锁风险。）
18. **AdGuard `@@||domain^` 例外规则明确忽略。** 此前解析后塞进一个没人读的
    `Vec`，看起来支持、实际静默失效。原版 `plugin/executable/adguard` 只建黑名单，
    这里保持一致并写清注释。
19. **文档纠错。** README / AGENTS / review 里的 `tls://`(DoT) 全部删掉——从未实现；
    `cache.rs` 的「LRU」现在名副其实。
20. 测试 35 个（新增：IPv6 DoH 方括号、`@dial_ip` 端口、LRU 淘汰、TTL 扣减、
    落盘计数、`other_side` 优先级）。


## 0.1.9（2026-12-08）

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

## 0.1.8（2026-12-08）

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

## 0.1.7（2026-12-08）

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

## 0.1.6（2026-12-08）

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

## 0.1.5（2026-12-08）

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

## 0.1.4（2026-12-08）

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
   （aliapi, concurrent 2）逐条一致。

   > **更正（2026-12-09 复核）。** 这一条原先写的是「原配置里没有 dns.google，
   > 它是从 `upstream_overrides.json`（界面里的候选池）误抄进来的」，那句话是错的。
   > `upstream_overrides.json` 的 `foreign[0]` 是 `enabled: true` 的
   > `https://dns.google/dns-query`（`dial_addr: 8.8.8.8`、`socks5: 127.0.0.1:7887`），
   > 也就是 mosdns **运行时真正在用的**配置，不是候选池。实际差异只有 URL 写法：
   > mosdns 用 `dns.google` 域名（SNI 为 `dns.google`），dnsdk 用 `8.8.8.8` 的
   > IP URL（SNI 为 `8.8.8.8`）。两者指向同一套 Google Public DNS 后端，功能等价，
   > 因此保留现状；差异记在这里以免下次又被误读成「漏配」。

## 0.1.3（2026-12-08）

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

## 0.1.2（2026-12-08）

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

## 0.1.1（2026-12-08）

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

## 0.1.0

首个可运行版本。

---

