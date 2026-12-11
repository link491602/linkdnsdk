#!/bin/bash
# 从公开源下载 dnsdk 运行所需的最小规则集。
#
#   sudo ./deploy/fetch-data.sh            # 目标 /Applications/dnsdk/data
#   ./deploy/fetch-data.sh /tmp/dnsdk-data # 指定其他目录（无需 sudo）
#
# 适用场景：
#   * 全新机器，没有 /Applications/mosdns 可复制（install.sh 会自动调用）
#   * 想刷新订阅规则集，但不想动手工列表
#
# 行为：
#   * 只补齐缺失的文件，**已存在的描述文件与手工列表一律不覆盖**
#   * 规则集来源全部是公开仓库（MetaCubeX/meta-rules-dat 的 sing 分支）
#   * 下载失败只报错不中断；全部失败才返回非零

set -euo pipefail

SRC_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DST="${1:-${DNSDK_DATA:-/Applications/dnsdk/data}}"
TEMPLATE="${SRC_DIR}/deploy/data-template"
OWNER="${SUDO_USER:-}"

if [[ "${DST}" == /Applications/* && ${EUID} -ne 0 ]]; then
  echo "请用 sudo 运行：sudo $0" >&2
  exit 1
fi
for c in curl python3; do
  if ! command -v "${c}" >/dev/null 2>&1; then
    echo "需要 ${c}（macOS 自带；Linux 请先安装）" >&2
    exit 1
  fi
done

echo "目标：${DST}"
mkdir -p "${DST}/rule" "${DST}/srs" "${DST}/adguard" "${DST}/gen-seed"

echo "==> 1/3 规则集描述文件（已存在则不覆盖）"
for f in "${TEMPLATE}"/srs/*.json "${TEMPLATE}"/adguard/*.json; do
  rel="${f#${TEMPLATE}/}"
  if [[ -f "${DST}/${rel}" ]]; then
    echo "    保留 ${rel}"
  else
    cp "${f}" "${DST}/${rel}"
    echo "    新增 ${rel}"
  fi
done

echo "==> 2/3 手工列表（已存在则不动）"
for n in whitelist greylist blocklist realiplist ddnslist direct_ip; do
  if [[ -f "${DST}/rule/${n}.txt" ]]; then
    echo "    保留 rule/${n}.txt"
  else
    : > "${DST}/rule/${n}.txt"
    echo "    新增 rule/${n}.txt（空文件，按需自己填）"
  fi
done

echo "==> 3/3 下载规则集"
python3 - "${DST}" <<'PY'
import json
import os
import subprocess
import sys

dst = sys.argv[1]
jobs = []

for sub in ("srs", "adguard"):
    d = os.path.join(dst, sub)
    if not os.path.isdir(d):
        continue
    for name in sorted(os.listdir(d)):
        if not name.endswith(".json"):
            continue
        try:
            arr = json.load(open(os.path.join(d, name), encoding="utf-8"))
        except Exception as exc:
            print("    !! %s 解析失败：%s" % (name, exc))
            continue
        if not isinstance(arr, list):
            continue
        for item in arr:
            if not item.get("enabled") or not item.get("url"):
                continue
            if sub == "adguard":
                # AdGuard 的规则文件按 id 命名，描述文件里没有 files 字段
                files = [str(item.get("id")) + ".rules"]
            else:
                files = item.get("files")
                if isinstance(files, str):
                    files = [files]
            for rel in files or []:
                jobs.append((rel, item["url"], item.get("name") or rel))

ok = 0
fail = 0
for rel, url, label in jobs:
    out = os.path.join(dst, rel)
    parent = os.path.dirname(out)
    if parent:
        os.makedirs(parent, exist_ok=True)
    print("    %s <- %s" % (label, url))
    # 先下到 .part 再校验，最后原子替换：
    # curl -o 直接写目标文件，中途失败会留下 0 字节或半截的 .srs，而下一句
    # 只要 returncode==0 就认为成功。坏文件留在数据目录里会让 dnsdk 启动时
    # 加载规则失败，安装脚本随即回退 —— 用户看到的是"安装失败"，原因却是
    # 一个能重试的网络抖动。
    part = out + ".part"
    if os.path.exists(part):
        os.remove(part)
    r = subprocess.run(
        ["curl", "-fsSL", "--retry", "2", "--connect-timeout", "10", "-o", part, url]
    )
    size = os.path.getsize(part) if os.path.exists(part) else 0
    good = r.returncode == 0 and size > 0
    if good and out.endswith(".srs"):
        with open(part, "rb") as fh:
            good = fh.read(3) == b"SRS"
        if not good:
            print("       !! 不是有效的 .srs（缺少 SRS 魔数）")
    elif good:
        # 文本规则（adguard 的 .rules 等）同样可能被 502 页面顶掉。
        with open(part, "rb") as fh:
            head = fh.read(512).lower()
        if b"<html" in head or b"<!doctype" in head:
            good = False
            print("       !! 下载内容看起来是 HTML 错误页")
    if good:
        os.replace(part, out)
        ok += 1
        print("       %d bytes" % size)
    else:
        if os.path.exists(part):
            os.remove(part)
        fail += 1
        print("       !! 下载失败")

print("    完成：%d 成功 / %d 失败" % (ok, fail))
sys.exit(0 if ok else 1)
PY

if [[ -n "${OWNER}" && "${OWNER}" != "root" ]]; then
  echo "==> 归属改为 ${OWNER}"
  chown -R "${OWNER}" "${DST}" 2>/dev/null || true
fi

echo
echo "完成。data 目录："
du -sh "${DST}"/* 2>/dev/null || true
echo
echo "下一步：sudo ./deploy/install.sh"
