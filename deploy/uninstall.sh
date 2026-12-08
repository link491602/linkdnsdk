#!/bin/bash
# 回退：停用 dnsdk，恢复 mosdns（需要 sudo）
#
#   sudo ./deploy/uninstall.sh          # 只停用，保留 /Applications/dnsdk
#   sudo ./deploy/uninstall.sh --purge  # 同时删除 /Applications/dnsdk

set -euo pipefail

DST="/Applications/dnsdk"
PLIST="com.dnsdk.service"
OLD="com.mosdns.service"
# 0.1.3 之前的名字，一并清理
LEGACY_PLIST="com.dnsrouter.service"

if [[ $EUID -ne 0 ]]; then
  echo "请用 sudo 运行：sudo $0" >&2
  exit 1
fi

echo "==> 停用 ${PLIST}"
launchctl bootout system "/Library/LaunchDaemons/${PLIST}.plist" 2>/dev/null || true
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
launchctl kickstart -k "system/${OLD}" 2>/dev/null || true

if [[ "${1:-}" == "--purge" ]]; then
  echo "==> 删除 ${DST}"
  rm -rf "${DST}"
fi

echo
echo "已回退。验证："
echo "  dig +short @127.0.0.1 www.baidu.com"
echo "  curl -s http://127.0.0.1:9099/api/v1/audit/status"
