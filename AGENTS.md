# AGENTS.md

给 AI 协作者（WorkBuddy / Claude Code / Codex / 本地 DeepSeek harness 等）的项目说明。
**动手前先读完这一页**，能省掉大量来回确认。

## 这是什么

单机 DNS 分流器，Rust 重写 [mosdns](https://github.com/IrineSistiana/mosdns) 在本机实际启用的那部分逻辑，
配合 sing-box 的 FakeIP 工作。约 5.6k 行、11 个模块、零外部运行时依赖。

- **dnsdk 只做 DNS 判定**：决定一个域名该走「直连 / 代理 / 屏蔽 / FakeIP」，然后把请求转给对应上游
- **FakeIP 由 sing-box 生成**：dnsdk 把代理域名的查询转发到 sing-box 的 direct 入站 `127.0.0.1:53533`
- 运行数据在 `/Applications/dnsdk/data`，运行状态在 `/Applications/dnsdk/state`，仓库里都没有

## 硬约束（违反会出事）

1. **绝不修改** `/Applications/mosdns` 与 `/Applications/singbox`。前者只是首次安装时的数据来源，后者是外部依赖。
2. **绝不提交** `state/` 与 `target/`。`state/gen/*rule.txt` 是使用者的真实上网域名画像（数千条），
   泄露即隐私事故。提交前用 `git status --short` 复核，不要 `git add -f`。
3. **不要替用户执行** `deploy/install.sh`、`launchctl`、任何 `sudo` 命令，也不要启动长驻服务。
   验证优先用 `cargo test`；确需跑起来，先问。
4. **socks5 只有 `127.0.0.1:7887` 可用**。原版 mosdns 配置里的 `:7891` 在本机不存在，照抄会一直超时。
5. **shell 脚本里变量后紧跟中文必须写 `${VAR}`**。macOS 自带 bash 3.2 会把全角标点的首字节并进变量名，
   配合 `set -u` 直接 `unbound variable`。
6. **`:53` 是互斥资源**：mosdns 与 dnsdk 不能同时跑，`install.sh` 内部已处理先停后起。

## 构建 / 测试

```bash
cargo build --release          # 产物 target/release/dnsdk
cargo test --release           # 100 个测试，含配置解析、截断、缓存、热点域名上限、定时更新判定
```

改了两个内嵌页面（`assets/index.html`、`assets/logs.html`）后，除了 `cargo build` 还建议校验 JS 语法
（页面是 `include_str!` 内嵌的，语法错会在运行时才炸）：

```bash
python3 - assets/index.html <<'PY'
import re, sys, subprocess, tempfile, os
s = open(sys.argv[1], encoding="utf-8").read()
blocks = [b for b in re.findall(r"<script[^>]*>(.*?)</script>", s, re.S) if b.strip()]
t = tempfile.NamedTemporaryFile("w", suffix=".js", delete=False, encoding="utf-8")
t.write("\n;\n".join(blocks)); t.close()
r = subprocess.run(["node", "--check", t.name], capture_output=True, text=True)
print("OK" if r.returncode == 0 else r.stderr[:300]); os.unlink(t.name)
PY
```

## 代码地图

| 文件 | 职责 | 改动风险 |
|---|---|---|
| `src/main.rs` | 启动、UDP/TCP 监听、信号、状态落盘 | 中（端口/生命周期） |
| `src/config.rs` | TOML 模型与默认值 | 低（有解析测试兜底） |
| `src/rules.rs` | 规则引擎：`.srs` + 文本列表 + AdGuard + geoip | **高**（语义核心） |
| `src/srs.rs` | sing-box `.srs` 二进制解析（LOUDS 前缀树） | 高 |
| `src/engine.rs` | 分流流水线：类型屏蔽 → 黑名单 → 缓存 → 路由 → 学习 | **高** |
| `src/upstream.rs` | UDP / TCP / DoH / SOCKS5，并发竞速取首个**可用**应答 | 中 |
| `src/cache.rs` | LRU + 懒过期 + `DRC2` 二进制落盘 | 中（格式兼容） |
| `src/learn.rs` | 自学习列表，原子写盘 | 中 |
| `src/dnsmsg.rs` | 报文工具：CNAME 剥离、TTL、ECS、UDP 截断 | 中 |
| `src/api.rs` | HTTP API + 内嵌页面路由 | 低 |
| `src/updater.rs` | 规则集 / AdGuard 订阅的定时更新与失败退避 | 中（判定逻辑有测试） |
| `src/watch.rs` | 网卡地址变化监听 | 低 |

## 必须知道的语义

- **`domain_mapper` 不是逐集合匹配取并集**：是「字符串级 mark 并集 + 祖先 domain 继承 +
  full → domain → regexp → keyword 命中即停」。改 `rules.rs` 前先看 README §7。
- **四个入口**，各有独立缓存命名空间：`Main`(0, `:53`) / `Node`(1, `:7777/8888/2222`) /
  `Foreign`(2, `:3333`) / `ForeignEcs`(3, `:4444`)。调试口的结果不能污染主入口的 FakeIP 缓存。
- **`leak_mode`**：`true`（兼容模式，默认）未知域名先问国内；`false`（安全模式）先问 `foreign_ecs`
  再回退国内。用户当前是兼容模式，所以 `foreign_ecs` 只被 `:4444` 使用。
- **上游竞速**：同组并发，先返回者胜出后 `abort_all()` 取消其余；**被取消者既不记 ok 也不记 fail**。
  判断「某上游没数据」先看 `tries`，`ok+fail < tries` 是正常的。
- **学习列表**：`ttl_days=7` 内作为记忆生效，超过则忽略一次并重判；`4×ttl_days`（≥30 天）才真正删除，
  时机是 `Learner::flush()`（每 60 s 一轮，有脏数据才写）。
- **UDP 截断**：按请求 OPT 的 payload size（缺省 512，上限 4096）截断并置 `TC=1`。

## 怎么验证（不改任何配置）

```bash
dig @127.0.0.1 www.baidu.com A +short        # 国内：真实 IP
dig @127.0.0.1 www.google.com A +short       # 代理：250.0.x（FakeIP）
dig @127.0.0.1 -p 7777 example.com A +short  # 节点解析：只查 domestic
dig @127.0.0.1 -p 3333 example.com A +short  # 调试：强制 foreign，回真实 IP
dig @127.0.0.1 -p 4444 example.com A +short  # 调试：foreign + 中国 ECS
dig @127.0.0.1 www.google.com TYPE65         # 应被「类型屏蔽」拦掉（NOERROR / 0 答案）

curl -s 127.0.0.1:9099/api/stats             # 计数、开关、版本
curl -s "127.0.0.1:9099/api/logs?q=250.0.0"  # 日志搜索（也支持按 IP 搜）
curl -s "127.0.0.1:9099/api/match?name=x.com" # 这个域名会命中哪些 mark
```

**坑**：`dig` 收到 `TC=1` 会自动改走 TCP 重试，所以你看到的是完整答案——验证截断必须加 `+ignore`。
另外 `dig` 9.10.6 不认识 `HTTPS` 类型名，要写 `TYPE65`。

## 提交与发版约定

- 提交前缀：`feat:` / `fix:` / `chore:` / `docs:` / `test:`
- 改行为 → 同时更新 `CHANGELOG.md`（不要往 README 里塞历史）
- 发版三步：改 `Cargo.toml` 版本 → 补 `CHANGELOG.md` → `git tag -a vX.Y.Z && git push origin main --tags`
  （tag 会触发 Release workflow 自动打 tar.gz）
- 注释解释「为什么」，不复述「做了什么」
