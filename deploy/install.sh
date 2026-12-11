#!/bin/bash
# dnsdk 安装脚本（需要 sudo）
#
#   sudo ./deploy/install.sh
#
# 做的事（顺序很重要）：
#   1. 前置检查 + 旧版本目录迁移
#   2. 准备阶段：只写文件，**不碰正在运行的服务**
#        - 备份并写入 config.toml、初始化数据目录、收紧 state/ 权限
#        - 二进制先装成 dnsdk.new（不动正在运行的 dnsdk）
#        - 安装 LaunchDaemon plist
#   3. 切换阶段：从这一步起任何失败都会自动回退到 mosdns
#        - 停 mosdns、停旧 dnsdk 并等它退出
#        - 删 cache.dump（必须在旧进程退出之后，否则它退出时又写回来）
#        - dnsdk.new 改名为 dnsdk
#        - bootstrap 新服务
#   4. 就绪检测：确认进程活着且 :53 真的在监听，否则回退
#
# 回退：sudo ./deploy/uninstall.sh
#
# 为什么要把「准备」和「切换」分开：
#   旧版本是「先停 mosdns、再安装」，中间任何一步失败（磁盘满、权限错、下载失败）
#   都会留下「两个服务都没起来」的状态，整机没有 DNS，只能进系统手动恢复。
#
# 注意：变量一律写成 ${VAR}。macOS 自带的 bash 3.2 在 UTF-8 环境下会把
# "$OLD（" 里的多字节括号当成变量名的一部分，配合 set -u 直接报 unbound variable。

set -euo pipefail

SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DST="/Applications/dnsdk"
PLIST="com.dnsdk.service"
OLD="com.mosdns.service"
# 0.1.3 之前的目录名与服务名，仅用于一次性迁移
LEGACY_DIR="/Applications/dnsrouter"
LEGACY_PLIST="com.dnsrouter.service"
# 首次安装时数据来源（只读一次）；之后运行期不再引用
MOSDNS_SRC="${MOSDNS_SRC:-/Applications/mosdns/cus/mosdns}"

if [[ $EUID -ne 0 ]]; then
  echo "请用 sudo 运行：sudo $0" >&2
  exit 1
fi

BIN="${SRC_DIR}/target/release/dnsdk"
if [[ ! -x "${BIN}" ]]; then
  echo "找不到 ${BIN}，请先执行：cargo build --release" >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# 回退：把 mosdns 重新拉起来
#
# 必须是 bootstrap + kickstart 两步。历史实现只做了 enable + kickstart，
# 但本脚本第 3 步已经 `launchctl bootout` 过 mosdns —— bootout 会把 job
# 从 domain 里彻底移除，此时 kickstart 报 "Could not find service" 并被
# `|| true` 吞掉，enable 又只是清 disabled 标记、不会加载 job。结果就是脚本
# 打印「已回退」，实际两个服务都没在跑。
#
# 另外 mosdns 的 plist 是 RunAtLoad=false / KeepAlive=false，bootstrap 之后
# 不会自动启动，必须再 kickstart 一次。
# ---------------------------------------------------------------------------
restore_mosdns() {
  # 先取 dnsdk 的 pid 再 bootout：两者都绑 :53，dnsdk 还没退干净就 bootstrap
  # mosdns，后者绑不上端口会立刻退出，于是 `pid =` 永远不出现、回退报失败。
  local dnsdk_pid
  dnsdk_pid=$(job_pid "${PLIST}")
  launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
  wait_gone "${dnsdk_pid}" || kill -9 "${dnsdk_pid}" 2>/dev/null || true
  launchctl disable "system/${PLIST}" 2>/dev/null || true
  launchctl enable "system/${OLD}" 2>/dev/null || true
  launchctl bootstrap system "/Library/LaunchDaemons/${OLD}.plist" 2>/dev/null || true
  launchctl kickstart -k "system/${OLD}" 2>/dev/null || true
  local i
  for i in $(seq 1 20); do
    if [[ -n "$(job_pid "${OLD}")" ]]; then
      echo "    ${OLD} 已恢复运行" >&2
      return 0
    fi
    sleep 0.5
  done
  echo "!! 自动回退失败。请手动执行：" >&2
  echo "     sudo launchctl bootstrap system /Library/LaunchDaemons/${OLD}.plist" >&2
  echo "     sudo launchctl kickstart -k system/${OLD}" >&2
  return 1
}

on_error() {
  local line=$1
  echo >&2
  echo "!! 安装在第 ${line} 行失败，开始回退到 ${OLD}" >&2
  restore_mosdns || true
  exit 1
}

# 等某个进程彻底退出（SIGTERM 之后它还要 flush 状态）。
#
# 参数是 **pid**，不是 job label。这一点很关键：`bootout` 会把 job 从 domain 里
# 摘掉，之后再 `launchctl print` 立刻返回「Could not find service」——如果拿
# label 去轮询，第一次判断就是"已退出"，等于没等，`rm cache.dump` 会和进程
# 退出时的落盘撞在一起。所以调用方必须在 bootout **之前**取好 pid，这里用
# `kill -0` 探活。
wait_gone() {
  local pid=$1
  local i
  [[ -z "${pid}" ]] && return 0
  for i in $(seq 1 20); do
    kill -0 "${pid}" 2>/dev/null || return 0
    sleep 0.5
  done
  return 1
}

# 从 `launchctl print` 里取 pid，取不到输出空串。读完整个输入，不提前 exit。
job_pid() {
  launchctl print "system/$1" 2>/dev/null \
    | awk '/pid = /{if (!p) p=$3} END{if (p) print p}' || true
}

echo "==> 1/6 前置检查与旧版本迁移"
if [[ -f "/Library/LaunchDaemons/${LEGACY_PLIST}.plist" ]]; then
  echo "    清理旧服务 ${LEGACY_PLIST}"
  launchctl bootout system "/Library/LaunchDaemons/${LEGACY_PLIST}.plist" 2>/dev/null || true
  launchctl disable "system/${LEGACY_PLIST}" 2>/dev/null || true
  rm -f "/Library/LaunchDaemons/${LEGACY_PLIST}.plist"
fi
if [[ -d "${LEGACY_DIR}" && ! -d "${DST}" ]]; then
  echo "    迁移 ${LEGACY_DIR} -> ${DST}（保留 data/、学习列表与上游覆盖）"
  mv "${LEGACY_DIR}" "${DST}"
  rm -f "${DST}/dnsrouter"        # 旧二进制，名字已换
elif [[ -d "${LEGACY_DIR}" ]]; then
  echo "    ${DST} 已存在，保留 ${LEGACY_DIR} 不动（可自行删除）"
else
  echo "    无需迁移"
fi

echo "==> 2/6 准备文件（此阶段不停止任何正在运行的服务）"
mkdir -p "${DST}/config" "${DST}/state"
# 保留已有的配置与状态，只覆盖二进制
if [[ -f "${DST}/config/config.toml" ]]; then
  cp -p "${DST}/config/config.toml" "${DST}/config/config.toml.bak.$(date +%Y%m%d%H%M%S)"
fi
cp -p "${SRC_DIR}/config/config.toml" "${DST}/config/config.toml"
# state/ 里是完整的上网域名画像（日志、缓存、gen/*.txt 学习列表）。
# 默认 umask 会写出 0644，本机任何用户都能直接读。程序启动时也会设
# umask(077)，这里再兜一次底：rsync 复制过来的旧文件不受 umask 影响。
chmod 0700 "${DST}/state" 2>/dev/null || true
chmod -R go-rwx "${DST}/state" 2>/dev/null || true
chmod 0640 "${DST}/config/config.toml" 2>/dev/null || true
# 数据目录只存在于运行目录 /Applications/dnsdk/data。
# 首次安装（缺少 rule/ 子目录）时优先从原 mosdns 目录单向复制；
# 没有 mosdns 的机器退回公开规则集（deploy/fetch-data.sh），保证全新环境也能装起来。
if [[ ! -d "${DST}/data/rule" ]]; then
  if [[ -d "${MOSDNS_SRC}" ]]; then
    echo "    初始化数据目录（从 ${MOSDNS_SRC} 单向复制，仅此一次）"
    if ! MOSDNS_SRC="${MOSDNS_SRC}" "${SRC_DIR}/deploy/init-data.sh"; then
      echo "数据初始化失败。可手动执行后重试：" >&2
      echo "  sudo ${SRC_DIR}/deploy/init-data.sh" >&2
      exit 1
    fi
  else
    echo "    未找到 ${MOSDNS_SRC}，改为下载公开规则集（最小可用集）"
    if ! "${SRC_DIR}/deploy/fetch-data.sh" "${DST}/data"; then
      echo "数据下载失败。可手动执行后重试：" >&2
      echo "  sudo ${SRC_DIR}/deploy/fetch-data.sh ${DST}/data" >&2
      exit 1
    fi
  fi
else
  echo "    保留已有数据目录 ${DST}/data（未覆盖你的规则）"
fi
# 二进制先落到 .new：直接覆盖正在运行的 dnsdk 会截断它的 Mach-O 映像。
install -m 0755 "${BIN}" "${DST}/dnsdk.new"
install -m 0644 "${SRC_DIR}/deploy/com.dnsdk.plist" "/Library/LaunchDaemons/${PLIST}.plist"

echo "==> 3/6 切换到 dnsdk（从此步起任何失败都会自动回退）"
trap 'on_error $LINENO' ERR

launchctl bootout system "/Library/LaunchDaemons/${OLD}.plist" 2>/dev/null || true
launchctl disable "system/${OLD}" 2>/dev/null || true

# 停掉正在运行的旧 dnsdk 并**等它退出**，否则它会在下面 rm 之后把旧缓存写回来。
# pid 必须在 bootout 之前取：bootout 之后 job 就从 domain 里消失了（见 wait_gone）。
OLD_DNSDK_PID=$(job_pid "${PLIST}")
launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
if ! wait_gone "${OLD_DNSDK_PID}"; then
  echo "    旧 dnsdk（pid ${OLD_DNSDK_PID}）未在 10 秒内退出，强制结束" >&2
  kill -9 "${OLD_DNSDK_PID}" 2>/dev/null || true
  pkill -f "${DST}/dnsdk" 2>/dev/null || true
  sleep 1
fi

# 缓存必须清掉：旧版本产生的响应（例如 0.1.0 中 CNAME owner 未改写的记录）
# 若被恢复，会在 TTL 内继续返回错误结果。缓存本身可再生，删除无副作用。
# 位置必须在「旧进程已退出」之后 —— 见上面 wait_gone。
rm -f "${DST}/state/cache.dump"

mv -f "${DST}/dnsdk.new" "${DST}/dnsdk"

launchctl enable "system/${PLIST}" 2>/dev/null || true
launchctl bootstrap system "/Library/LaunchDaemons/${PLIST}.plist"

echo "==> 4/6 等待就绪"
# 判定标准有两条，缺一不可：
#   1) 进程真的活着（launchctl 里有 pid）
#   2) :53 真的能应答查询（dig 拿到响应）
#
# 不用「日志里出现 api listening」：日志跨多次运行追加，新进程启动失败也会
# 立刻命中旧行，从而误判成功、跳过回退。而且 api listening 只证明控制口在听，
# 不证明 :53 在听。
#
# 也不用 lsof 判端口：macOS 上普通用户看不到 root 进程的 socket，虽然本脚本
# 以 sudo 运行能看，但这层依赖没必要——直接 dig 一次，能应答就是真的在服务。
READY=0
PID=""
for _ in $(seq 1 24); do
  # `job_pid` 内部已经带了 `|| true`：脚本开了 `set -o pipefail`，job 还没
  # bootstrap 完时 `launchctl print` 会返回非零，管道整体就变成失败，赋值语句
  # 触发 ERR trap —— 结果是"服务刚起来就被判定失败并回退"。
  PID=$(job_pid "${PLIST}")
  if [[ -n "${PID}" ]] && dig +time=1 +tries=1 @127.0.0.1 www.baidu.com A >/dev/null 2>&1; then
    READY=1
    break
  fi
  sleep 0.5
done

echo "==> 5/6 检查监听端口"
if [[ ${READY} -eq 1 ]]; then
  echo "    pid ${PID}，:53 已应答查询"
  netstat -an -p udp 2>/dev/null | awk '$1 ~ /^udp/ && $4 ~ /\.53$/ {print "    " $0}' || true
fi

echo "==> 6/6 结果"
if [[ ${READY} -ne 1 ]]; then
  echo
  echo "!! dnsdk 未在超时时间内就绪（进程或 :53 未起来），自动回退到 ${OLD}" >&2
  echo "---- ${DST}/state/dnsdk.log（末尾）----" >&2
  tail -n 25 "${DST}/state/dnsdk.log" 2>/dev/null >&2 || true
  echo "---- ${DST}/state/stderr.log（末尾）----" >&2
  tail -n 25 "${DST}/state/stderr.log" 2>/dev/null >&2 || true
  restore_mosdns || true
  exit 1
fi
trap - ERR

# 服务起来了不等于分流是对的：某个强制规则集为空时进程照常服务，只是结论不可信。
# 取**最后一条** `ready:` 行（那是本次启动写的），避免命中上一轮残留的 DEGRADED。
LAST_READY=$(awk '/ready: /{last=$0} END{print last}' "${DST}/state/dnsdk.log" 2>/dev/null || true)
if [[ "${LAST_READY}" == *DEGRADED* ]]; then
  echo
  echo "!! 注意：规则集处于降级状态（有强制集合加载出 0 条）。" >&2
  echo "   ${LAST_READY}" >&2
  echo "   面板顶部会挂红条，此时「直连 / 代理」比例不可信。检查 ${DST}/data/srs/ 后重载。" >&2
fi

echo
echo "已启动。验证："
echo "  dig +short @127.0.0.1 www.baidu.com"
echo "  dig +short @127.0.0.1 github.com          # 应返回 250.x 的 fakeip"
echo "  浏览器打开 http://127.0.0.1:9099"
echo
echo "回退到 mosdns："
echo "  sudo ${SRC_DIR}/deploy/uninstall.sh"
