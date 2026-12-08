#!/bin/bash
# dnsdk 安装脚本（需要 sudo）
#
#   sudo ./deploy/install.sh
#
# 做的事：
#   1. 停用旧的 com.mosdns.service（不删除、不禁用，随时可回退）
#   2. 若存在旧版本目录 /Applications/dnsrouter，迁移到 /Applications/dnsdk
#   3. 安装二进制 / 配置 / 状态目录到 /Applications/dnsdk
#   4. 安装 LaunchDaemon 并启动
#
# 回退：sudo ./deploy/uninstall.sh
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

echo "==> 1/5 停用旧服务 ${OLD}（未运行则跳过）"
launchctl bootout system "/Library/LaunchDaemons/${OLD}.plist" 2>/dev/null || true
launchctl disable "system/${OLD}" 2>/dev/null || true

echo "==> 2/5 检查旧版本目录"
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

echo "==> 3/5 安装到 ${DST}"
mkdir -p "${DST}/config" "${DST}/state"
# 保留已有的配置与状态，只覆盖二进制
if [[ -f "${DST}/config/config.toml" ]]; then
  cp -p "${DST}/config/config.toml" "${DST}/config/config.toml.bak.$(date +%Y%m%d%H%M%S)"
fi
cp -p "${SRC_DIR}/config/config.toml" "${DST}/config/config.toml"
# 缓存必须清掉：旧版本产生的响应（例如 0.1.0 中 CNAME owner 未改写的记录）
# 若被恢复，会在 TTL 内继续返回错误结果。缓存本身可再生，删除无副作用。
rm -f "${DST}/state/cache.dump"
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
install -m 0755 "${BIN}" "${DST}/dnsdk"

echo "==> 4/5 安装 LaunchDaemon（会先停掉正在运行的 dnsdk 实例，无需手动停止）"
install -m 0644 "${SRC_DIR}/deploy/com.dnsdk.plist" "/Library/LaunchDaemons/${PLIST}.plist"
launchctl enable "system/${PLIST}" 2>/dev/null || true
launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
launchctl bootstrap system "/Library/LaunchDaemons/${PLIST}.plist"

echo "==> 5/5 等待就绪"
READY=0
for _ in $(seq 1 24); do
  if [[ -f "${DST}/state/dnsdk.log" ]] && grep -q "api listening" "${DST}/state/dnsdk.log"; then
    READY=1
    break
  fi
  sleep 0.5
done

if [[ ${READY} -ne 1 ]]; then
  echo
  echo "!! dnsdk 未在 12 秒内就绪，自动回退到 ${OLD}" >&2
  echo "---- ${DST}/state/dnsdk.log（末尾）----" >&2
  tail -n 25 "${DST}/state/dnsdk.log" 2>/dev/null >&2 || true
  echo "---- ${DST}/state/stderr.log（末尾）----" >&2
  tail -n 25 "${DST}/state/stderr.log" 2>/dev/null >&2 || true
  launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
  launchctl disable "system/${PLIST}" 2>/dev/null || true
  launchctl enable "system/${OLD}" 2>/dev/null || true
  launchctl kickstart -k "system/${OLD}" 2>/dev/null || true
  echo "已回退。请把上面的日志发给维护者。" >&2
  exit 1
fi

echo
echo "已启动。验证："
echo "  dig +short @127.0.0.1 www.baidu.com"
echo "  dig +short @127.0.0.1 github.com          # 应返回 250.x 的 fakeip"
echo "  浏览器打开 http://127.0.0.1:9099"
echo
echo "回退到 mosdns："
echo "  sudo launchctl bootout system /Library/LaunchDaemons/${PLIST}.plist"
echo "  sudo launchctl enable system/${OLD} && sudo launchctl kickstart -k system/${OLD}"
