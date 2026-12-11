#!/bin/bash
# 回退：停用 dnsdk，恢复 mosdns（需要 sudo）
#
#   sudo ./deploy/uninstall.sh          # 只停用，保留 /Applications/dnsdk
#   sudo ./deploy/uninstall.sh --purge  # 同时删除 /Applications/dnsdk
#
# 关键点：恢复 mosdns 必须 bootstrap + kickstart。install.sh 当初是
# `launchctl bootout` 掉的 mosdns，job 已从 domain 移除，只 enable + kickstart
# 会报 "Could not find service" 并被吞掉，看起来"已回退"实际没有 DNS。
# 而且 mosdns plist 是 RunAtLoad=false / KeepAlive=false，bootstrap 后不会自动
# 启动，必须再 kickstart 一次。

set -euo pipefail

DST="/Applications/dnsdk"
PLIST="com.dnsdk.service"
OLD="com.mosdns.service"
# 0.1.3 之前的名字，一并清理
LEGACY_PLIST="com.dnsrouter.service"

# 从 `launchctl print` 取 pid，取不到输出空串。读完整个输入、不提前 exit，
# 免得给写端送 SIGPIPE（`set -o pipefail` 下会变成 141）。
job_pid() {
  launchctl print "system/$1" 2>/dev/null \
    | awk '/pid = /{if (!p) p=$3} END{if (p) print p}' || true
}

# 等进程真的退出。参数是 pid：`bootout` 之后 job 就从 domain 摘掉了，
# 再按 label 轮询会立刻得到"已退出"，等于没等。
wait_gone() {
  local pid=$1 i
  [[ -z "${pid}" ]] && return 0
  for i in $(seq 1 20); do
    kill -0 "${pid}" 2>/dev/null || return 0
    sleep 0.5
  done
  return 1
}

if [[ $EUID -ne 0 ]]; then
  echo "请用 sudo 运行：sudo $0" >&2
  exit 1
fi

if [[ ! -f "/Library/LaunchDaemons/${OLD}.plist" ]]; then
  echo "!! 找不到 /Library/LaunchDaemons/${OLD}.plist，无法恢复 mosdns" >&2
  echo "   请确认 mosdns 的 LaunchDaemon 还在，或手动恢复系统 DNS。" >&2
  exit 1
fi

echo "==> 停用 ${PLIST}"
# 先取 pid 再 bootout，然后等它真的退出：dnsdk 还占着 :53 时 bootstrap mosdns，
# 后者绑不上端口会立刻退出，回退就白做了。
DNSDK_PID=$(job_pid "${PLIST}")
launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
wait_gone "${DNSDK_PID}" || kill -9 "${DNSDK_PID}" 2>/dev/null || true
launchctl disable "system/${PLIST}" 2>/dev/null || true
rm -f "/Library/LaunchDaemons/${PLIST}.plist"

if [[ -f "/Library/LaunchDaemons/${LEGACY_PLIST}.plist" ]]; then
  echo "==> 清理旧服务 ${LEGACY_PLIST}"
  launchctl bootout system "/Library/LaunchDaemons/${LEGACY_PLIST}.plist" 2>/dev/null || true
  launchctl disable "system/${LEGACY_PLIST}" 2>/dev/null || true
  rm -f "/Library/LaunchDaemons/${LEGACY_PLIST}.plist"
fi

echo "==> 恢复 ${OLD}"
launchctl enable "system/${OLD}" 2>/dev/null || true
launchctl bootstrap system "/Library/LaunchDaemons/${OLD}.plist" 2>/dev/null || true
launchctl kickstart -k "system/${OLD}" 2>/dev/null || true

# 等到真的出现 pid 才敢说"已回退"。
RESTORED=0
for _ in $(seq 1 20); do
  if [[ -n "$(job_pid "${OLD}")" ]]; then
    RESTORED=1
    break
  fi
  sleep 0.5
done

if [[ "${1:-}" == "--purge" ]]; then
  echo "==> 删除 ${DST}"
  rm -rf "${DST}"
fi

echo
if [[ ${RESTORED} -ne 1 ]]; then
  echo "!! ${OLD} 未能在 10 秒内启动。请手动执行：" >&2
  echo "     sudo launchctl bootstrap system /Library/LaunchDaemons/${OLD}.plist" >&2
  echo "     sudo launchctl kickstart -k system/${OLD}" >&2
  echo "   然后确认 :53 有人监听：sudo lsof -nP -iUDP:53" >&2
  exit 1
fi

echo "已回退，${OLD} 正在运行。验证："
echo "  dig +short @127.0.0.1 www.baidu.com"
echo "  sudo lsof -nP -iUDP:53"
