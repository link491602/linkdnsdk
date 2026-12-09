#!/bin/bash
# 从原 mosdns 目录初始化 / 刷新 dnsdk 的数据目录。
#
#   sudo ./deploy/init-data.sh
#
# 用途：
#   dnsdk 运行时不引用 /Applications/mosdns，全部规则、订阅集、AdGuard 规则、
#   学习列表种子都来自 /Applications/dnsdk/data。本脚本负责从原目录
#   **单向复制**一份过来，之后 dnsdk 与 mosdns 互不影响。
#
# 特性：
#   * 只读原目录，不修改 /Applications/mosdns 下任何文件
#   * rule/ 只补不覆盖（--ignore-existing）：你在 dnsdk 侧加的白名单/黑名单/
#     hosts 永远不会被这里的同步冲掉。srs/、adguard/、gen-seed/ 是订阅数据，
#     仍然跟随源更新。
#   * 不使用 --delete：你在 data/ 里手工新增的规则不会被删除
#   * 需要 sudo：adguard/ 下部分 .rules 是 0600 root
#   * 复制完成后把 data/ 的归属改成调用者，便于直接编辑
#
# 何时需要重跑：
#   * install.sh 首次安装会自动调用本脚本，通常不需要手动跑
#   * 你在 mosdns 侧更新了订阅规则集或手工列表，想让 dnsdk 跟上

set -euo pipefail

SRC="${MOSDNS_SRC:-/Applications/mosdns/cus/mosdns}"
DST="${DNSDK_DATA:-/Applications/dnsdk/data}"
OWNER="${SUDO_USER:-}"

# 写入 /Applications 需要 root；若通过 DNSDK_DATA 指定了其他可写目录，则不需要。
if [[ "$DST" == /Applications/* && $EUID -ne 0 ]]; then
  echo "请用 sudo 运行：sudo $0" >&2
  exit 1
fi
if [[ ! -d "$SRC" ]]; then
  echo "找不到源目录 $SRC" >&2
  exit 1
fi
if ! command -v rsync >/dev/null 2>&1; then
  echo "需要 rsync（macOS 自带）" >&2
  exit 1
fi

echo "源：$SRC"
echo "目标：$DST"
echo

mkdir -p "$DST/rule" "$DST/srs" "$DST/adguard" "$DST/gen-seed"

# copy_tree <标签> <源> <目标> [是否只补不覆盖]
#
# 两种复制语义，区别很重要：
#   * srs/ adguard/ gen-seed/ —— 订阅数据。dnsdk 自己不联网更新，所以跟随源覆盖。
#   * rule/ —— 用户手工维护的名单（白名单、黑名单、灰名单、hosts…）。
#     这些文件一旦被源覆盖，在 dnsdk 侧做的放行/拦截会**静默消失**。
#     例如 whitelist.txt 里的 domain:mcdn.bilivideo.cn，本机 mosdns 那份没有，
#     覆盖回去就会让 B 站重新被广告规则拦掉。所以 rule/ 用 --ignore-existing：
#     只补齐目标里缺的文件，绝不改动已有内容。
copy_tree() {
  local label="$1" src="$2" dst="$3" keep="${4:-0}"
  if [[ ! -d "$src" ]]; then
    echo "  跳过 ${label}（源不存在）"
    return 0
  fi
  mkdir -p "$dst"
  local rc=0
  if [[ "$keep" == "1" ]]; then
    # 不带 --delete：保留目标里用户自己新增的文件
    rsync -a --ignore-existing "$src/" "$dst/" 2>/dev/null || rc=$?
  else
    rsync -a "$src/" "$dst/" 2>/dev/null || rc=$?
  fi
  if [[ $rc -eq 0 ]]; then
    echo "  $label: $(find "$dst" -type f | wc -l | tr -d ' ') 个文件"
  else
    echo "  !! $label 复制不完整（检查权限）"
  fi
}

echo "==> 复制数据"
# rule/ 只补不覆盖，其余订阅数据跟随源更新
copy_tree "rule"      "$SRC/rule"    "$DST/rule"     1
copy_tree "srs"       "$SRC/srs"     "$DST/srs"
copy_tree "adguard"   "$SRC/adguard" "$DST/adguard"
copy_tree "gen-seed"  "$SRC/gen"     "$DST/gen-seed"

if [[ -n "$OWNER" && "$OWNER" != "root" ]]; then
  echo "==> 归属改为 $OWNER"
  chown -R "$OWNER" "$DST" 2>/dev/null || true
fi

echo
echo "完成。当前 data/ 体积："
du -sh "$DST"/* 2>/dev/null || true
echo
echo "自检："
printf "  AdGuard 规则文件 %s 个（应含 1 个 enabled 的 httpdns 规则）\n" \
  "$(find "$DST/adguard" -name '*.rules' | wc -l | tr -d ' ')"
printf "  geosite-cn.srs %s\n" \
  "$([ -f "$DST/srs/geosite-cn.srs" ] && echo 存在 || echo 缺失)"
