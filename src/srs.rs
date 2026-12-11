//! Reader for sing-box binary rule-sets (`.srs`) and the succinct domain trie
//! used by `ruleItemDomain`.
//!
//! Layout (verified against sing-box `common/srs/binary.go` and
//! `common/domain/{matcher,set}.go`):
//!
//! ```text
//! "SRS" | version:u8 | zlib(
//!     rule_count:uvarint
//!     repeat rule_count:
//!         rule_type:u8            # 0 = default, 1 = logical
//!         default: repeat item until 0xFF, then invert:u8
//!         logical: mode:u8, count:uvarint, rules...
//! )
//! ```
//!
//! Domain items are stored as a LOUDS-encoded trie over **byte-reversed** keys;
//! suffix entries carry a trailing `\n` (rootLabel) and legacy entries a
//! trailing `\r` (prefixLabel).

use std::fs::File;
use std::io::Read;

const MAGIC: &[u8; 3] = b"SRS";
const PREFIX_LABEL: u8 = b'\r';
const ROOT_LABEL: u8 = b'\n';

/// 解压后的规则集大小上限。
///
/// 正常的 geoip-cn 解压后约 3 MB，geosite 类最大也就几十 MB。设 256 MB 是为了
/// 挡住解压炸弹：一个几 KB 的 zlib 流能膨胀到几十 GB，把 root 进程直接 OOM 掉。
/// 超限时返回错误而不是截断 —— 截断的规则集会让分流静默出错，比明确失败更糟。
const MAX_PLAIN: usize = 256 * 1024 * 1024;
/// 压缩文件本身的上限。正常最大的 geosite-cn 约 44 万字节。
const MAX_COMPRESSED: u64 = 128 * 1024 * 1024;

const ITEM_QUERY_TYPE: u8 = 0;
const ITEM_NETWORK: u8 = 1;
const ITEM_DOMAIN: u8 = 2;
const ITEM_DOMAIN_KEYWORD: u8 = 3;
const ITEM_DOMAIN_REGEX: u8 = 4;
const ITEM_SOURCE_IPCIDR: u8 = 5;
const ITEM_IPCIDR: u8 = 6;
const ITEM_SOURCE_PORT: u8 = 7;
const ITEM_SOURCE_PORT_RANGE: u8 = 8;
const ITEM_PORT: u8 = 9;
const ITEM_PORT_RANGE: u8 = 10;
const ITEM_PROCESS_NAME: u8 = 11;
const ITEM_PROCESS_PATH: u8 = 12;
const ITEM_PACKAGE_NAME: u8 = 13;
const ITEM_WIFI_SSID: u8 = 14;
const ITEM_WIFI_BSSID: u8 = 15;
const ITEM_ADGUARD_DOMAIN: u8 = 16;
const ITEM_PROCESS_PATH_REGEX: u8 = 17;
const ITEM_NETWORK_TYPE: u8 = 18;
const ITEM_NET_IS_EXPENSIVE: u8 = 19;
const ITEM_NET_IS_CONSTRAINED: u8 = 20;
const ITEM_FINAL: u8 = 0xFF;

/// LOUDS succinct trie over reversed domain keys.
pub struct SuccinctSet {
    leaves: Vec<u64>,
    bitmap: Vec<u64>,
    labels: Vec<u8>,
    ranks: Vec<u32>,
}

impl SuccinctSet {
    fn build(leaves: Vec<u64>, bitmap: Vec<u64>, labels: Vec<u8>) -> Self {
        let mut ranks = Vec::with_capacity(bitmap.len() + 1);
        let mut n: u32 = 0;
        for w in &bitmap {
            ranks.push(n);
            n += w.count_ones();
        }
        ranks.push(n);
        Self { leaves, bitmap, labels, ranks }
    }

    #[inline]
    fn bit(&self, i: usize) -> bool {
        match self.bitmap.get(i >> 6) {
            Some(w) => (w >> (i & 63)) & 1 == 1,
            None => false,
        }
    }

    #[inline]
    fn leaf(&self, i: usize) -> bool {
        match self.leaves.get(i >> 6) {
            Some(w) => (w >> (i & 63)) & 1 == 1,
            None => false,
        }
    }

    /// Number of terminal (rule) nodes held by this trie.
    pub fn len(&self) -> usize {
        self.leaves.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Number of set bits in `[0, i)`.
    #[inline]
    fn rank(&self, i: usize) -> u32 {
        let w = i >> 6;
        let j = i & 63;
        let base = match self.ranks.get(w) {
            Some(v) => *v,
            None => return *self.ranks.last().unwrap_or(&0),
        };
        let word = self.bitmap.get(w).copied().unwrap_or(0);
        let mask = if j == 0 { 0 } else { u64::MAX >> (64 - j) };
        base + (word & mask).count_ones()
    }

    #[inline]
    fn zeros(&self, i: usize) -> usize {
        i - self.rank(i) as usize
    }

    /// Index of the `i`-th set bit (0-based).
    fn select(&self, i: usize) -> usize {
        let mut lo = 0usize;
        let mut hi = self.bitmap.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if (self.ranks[mid + 1] as usize) <= i {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut word = match self.bitmap.get(lo) {
            Some(w) => *w,
            None => return self.bitmap.len() * 64,
        };
        let mut k = i - self.ranks[lo] as usize;
        loop {
            if word == 0 {
                return lo * 64;
            }
            let t = word.trailing_zeros() as usize;
            if k == 0 {
                return (lo << 6) + t;
            }
            k -= 1;
            word &= word - 1;
        }
    }

    /// `key` must be the byte-reversed domain name.
    pub fn has_reversed(&self, key: &[u8]) -> bool {
        if self.bitmap.is_empty() {
            return false;
        }
        let limit = self.bitmap.len() * 64;
        let mut node_id: usize = 0;
        let mut bm: usize = 0;

        for &ch in key {
            loop {
                if bm >= limit {
                    return false;
                }
                if self.bit(bm) {
                    return false;
                }
                let idx = match bm.checked_sub(node_id) {
                    Some(v) => v,
                    None => return false,
                };
                let next_label = match self.labels.get(idx) {
                    Some(v) => *v,
                    None => return false,
                };
                if next_label == PREFIX_LABEL {
                    return true;
                }
                if next_label == ROOT_LABEL {
                    let next_node = self.zeros(bm + 1);
                    if ch == b'.' && self.leaf(next_node) {
                        return true;
                    }
                }
                if next_label == ch {
                    break;
                }
                bm += 1;
            }
            node_id = self.zeros(bm + 1);
            if node_id == 0 {
                return false;
            }
            bm = self.select(node_id - 1) + 1;
        }

        if self.leaf(node_id) {
            return true;
        }
        loop {
            if bm >= limit {
                return false;
            }
            if self.bit(bm) {
                return false;
            }
            let idx = match bm.checked_sub(node_id) {
                Some(v) => v,
                None => return false,
            };
            match self.labels.get(idx) {
                Some(&PREFIX_LABEL) | Some(&ROOT_LABEL) => return true,
                Some(_) => {}
                None => return false,
            }
            bm += 1;
        }
    }
}

/// Inclusive IP ranges, one list per address family.
#[derive(Default, Debug)]
pub struct IpRanges {
    pub v4: Vec<(u32, u32)>,
    pub v6: Vec<(u128, u128)>,
}

impl IpRanges {
    pub fn sort(&mut self) {
        self.v4.sort_unstable();
        self.v6.sort_unstable();
    }

    pub fn contains(&self, ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => {
                let x = u32::from(v4);
                let idx = self.v4.partition_point(|&(s, _)| s <= x);
                idx > 0 && self.v4[idx - 1].1 >= x
            }
            std::net::IpAddr::V6(v6) => {
                let x = u128::from(v6);
                let idx = self.v6.partition_point(|&(s, _)| s <= x);
                idx > 0 && self.v6[idx - 1].1 >= x
            }
        }
    }

    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }
}

#[derive(Default)]
pub struct SrsData {
    pub domains: Vec<SuccinctSet>,
    pub keywords: Vec<String>,
    pub regexes: Vec<String>,
    pub ips: IpRanges,
    pub invert: bool,
}

impl SrsData {
    /// Total number of leaf rules, matching sing-box's `rule_count`.
    pub fn rule_count(&self) -> usize {
        self.domains.iter().map(|d| d.len()).sum::<usize>()
            + self.keywords.len()
            + self.regexes.len()
            + self.ips.len()
    }
}

struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.buf.get(self.pos).ok_or("srs: unexpected eof")?;
        self.pos += 1;
        Ok(v)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        // checked_add：n 来自 uvarint，可达 u64::MAX。用 `pos + n` 在 release
        // （panic="abort"，未开 overflow-checks）下会回绕成一个小数，绕过越界
        // 检查，随后切片索引 panic 直接 abort 整个进程。
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.buf.len())
            .ok_or("srs: unexpected eof")?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    /// 剩余可读字节数。用于给 `repeat n` 这类计数做上限校验。
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn u64be(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes(b.try_into().unwrap()))
    }
    fn uvarint(&mut self) -> Result<u64, String> {
        let mut res: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            res |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 63 {
                return Err("srs: uvarint overflow".into());
            }
        }
        Ok(res)
    }
    fn slice_u64(&mut self) -> Result<Vec<u64>, String> {
        let n = self.uvarint()? as usize;
        // 每个元素 8 字节。先按剩余长度限幅再 with_capacity，否则畸形文件里一个
        // 巨大的 n 就会让 `Vec::with_capacity(n)` 当场申请 TB 级内存（abort）。
        // 这里报错而不是静默截断：截断会解析出"看起来正常但内容错"的集合。
        let room = self.remaining() / 8;
        if n > room {
            return Err(format!(
                "srs: slice_u64 wants {n} items but only {room} fit in the remaining buffer"
            ));
        }
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(self.u64be()?);
        }
        Ok(v)
    }
    fn slice_u16(&mut self) -> Result<(), String> {
        let n = self.uvarint()? as usize;
        let bytes = n.checked_mul(2).ok_or("srs: u16 slice length overflow")?;
        self.take(bytes)?;
        Ok(())
    }
    fn slice_u8(&mut self) -> Result<Vec<u8>, String> {
        let n = self.uvarint()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    fn string_list(&mut self) -> Result<Vec<String>, String> {
        let n = self.uvarint()? as usize;
        let mut out = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            let len = self.uvarint()? as usize;
            let s = self.take(len)?;
            out.push(String::from_utf8_lossy(s).into_owned());
        }
        Ok(out)
    }
    fn succinct(&mut self) -> Result<SuccinctSet, String> {
        let _ = self.u8()?;
        let leaves = self.slice_u64()?;
        let bitmap = self.slice_u64()?;
        let labels = self.slice_u8()?;
        Ok(SuccinctSet::build(leaves, bitmap, labels))
    }
    fn ipset(&mut self, out: &mut IpRanges) -> Result<(), String> {
        let version = self.u8()?;
        if version != 1 {
            return Err(format!("srs: unsupported ip set version {version}"));
        }
        let count = self.u64be()? as usize;
        for _ in 0..count {
            let from_len = self.uvarint()? as usize;
            let from = self.take(from_len)?;
            let to_len = self.uvarint()? as usize;
            let to = self.take(to_len)?;
            match (from_len, to_len) {
                (4, 4) => {
                    let a = u32::from_be_bytes(from.try_into().unwrap());
                    let b = u32::from_be_bytes(to.try_into().unwrap());
                    out.v4.push((a.min(b), a.max(b)));
                }
                (16, 16) => {
                    let a = u128::from_be_bytes(from.try_into().unwrap());
                    let b = u128::from_be_bytes(to.try_into().unwrap());
                    out.v6.push((a.min(b), a.max(b)));
                }
                _ => return Err("srs: inconsistent ip set range".into()),
            }
        }
        Ok(())
    }
}

fn read_rule(c: &mut Cur<'_>, depth: usize, out: &mut SrsData) -> Result<(), String> {
    if depth > 8 {
        return Err("srs: logical rule nested too deep".into());
    }
    let rule_type = c.u8()?;
    match rule_type {
        0 => loop {
            let item = c.u8()?;
            match item {
                ITEM_FINAL => {
                    out.invert |= c.u8()? != 0;
                    return Ok(());
                }
                ITEM_QUERY_TYPE | ITEM_SOURCE_PORT | ITEM_PORT | ITEM_NETWORK_TYPE => {
                    c.slice_u16()?
                }
                ITEM_NETWORK
                | ITEM_DOMAIN_KEYWORD
                | ITEM_DOMAIN_REGEX
                | ITEM_SOURCE_PORT_RANGE
                | ITEM_PORT_RANGE
                | ITEM_PROCESS_NAME
                | ITEM_PROCESS_PATH
                | ITEM_PACKAGE_NAME
                | ITEM_WIFI_SSID
                | ITEM_WIFI_BSSID
                | ITEM_PROCESS_PATH_REGEX => {
                    let list = c.string_list()?;
                    match item {
                        ITEM_DOMAIN_KEYWORD => out.keywords.extend(list),
                        ITEM_DOMAIN_REGEX => out.regexes.extend(list),
                        _ => {}
                    }
                }
                ITEM_DOMAIN => out.domains.push(c.succinct()?),
                ITEM_SOURCE_IPCIDR => c.ipset(&mut IpRanges::default())?,
                ITEM_IPCIDR => c.ipset(&mut out.ips)?,
                ITEM_ADGUARD_DOMAIN => {
                    // AdGuard matcher inside srs is not used by the active rule
                    // files; fail loudly instead of silently mis-parsing.
                    return Err("srs: adguard_domain item unsupported".into());
                }
                ITEM_NET_IS_EXPENSIVE | ITEM_NET_IS_CONSTRAINED => {}
                other => return Err(format!("srs: unknown item type {other}")),
            }
        },
        1 => {
            let _mode = c.u8()?;
            let n = c.uvarint()? as usize;
            for _ in 0..n {
                read_rule(c, depth + 1, out)?;
            }
            Ok(())
        }
        other => Err(format!("srs: unknown rule type {other}")),
    }
}

pub fn load(path: &std::path::Path) -> Result<SrsData, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    // 先看大小再读：`read_to_end` 会把整个文件读进内存，一个几 GB 的"规则集"
    // （或者误指向的磁盘镜像）足以把 root 进程拖垮。
    let size = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?
        .len();
    if size > MAX_COMPRESSED {
        return Err(format!(
            "{}: file too large ({size} bytes, limit {MAX_COMPRESSED})",
            path.display()
        ));
    }
    let mut head = [0u8; 4];
    file.read_exact(&mut head)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if &head[..3] != MAGIC {
        return Err(format!("{}: not a sing-box rule-set", path.display()));
    }
    if head[3] > 8 {
        return Err(format!("{}: unsupported srs version {}", path.display(), head[3]));
    }
    let mut compressed = Vec::new();
    file.read_to_end(&mut compressed)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut plain = Vec::with_capacity(compressed.len().saturating_mul(6).min(MAX_PLAIN));
    // `take` 把解压输出硬截在 MAX_PLAIN：解压炸弹（几 KB 膨胀成几十 GB）会在
    // 到达上限时停下，而不是把内存吃光。读满即视为可疑，见下面的判断。
    flate2::read::ZlibDecoder::new(&compressed[..])
        .take(MAX_PLAIN as u64)
        .read_to_end(&mut plain)
        .map_err(|e| format!("inflate {}: {e}", path.display()))?;
    if plain.len() >= MAX_PLAIN {
        return Err(format!(
            "{}: inflated rule-set reaches the {MAX_PLAIN}-byte cap (possible zip bomb)",
            path.display()
        ));
    }

    let mut c = Cur::new(&plain);
    let count = c.uvarint()? as usize;
    // 每条规则至少占 2 字节（类型 + 0xFF 结束标记），所以 count 不可能超过
    // 剩余字节数。不校验的话，一个 u64::MAX 的 count 会让外层循环空转很久。
    if count > c.remaining() {
        return Err(format!(
            "{}: rule count {count} exceeds the {} bytes left in the buffer",
            path.display(),
            c.remaining()
        ));
    }
    let mut out = SrsData::default();
    for i in 0..count {
        read_rule(&mut c, 0, &mut out).map_err(|e| format!("{}: rule[{i}]: {e}", path.display()))?;
    }
    out.ips.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `take` 的越界检查不能依赖 `pos + n` 不溢出。
    ///
    /// 旧实现是 `self.pos + n > self.buf.len()`，n 来自 uvarint 可达 u64::MAX。
    /// release 构建下 `panic = "abort"` 且没有开 overflow-checks，加法会回绕成
    /// 一个小数，检查被绕过，紧接着的切片索引 panic 直接 abort 整个进程 ——
    /// 而解析器是在 API 的 tokio task 里被调用的，等于"点一次更新就把服务打崩"。
    #[test]
    fn take_does_not_overflow_on_huge_len() {
        let buf = [1u8, 2, 3];
        let mut c = Cur::new(&buf);
        assert!(c.take(usize::MAX).is_err(), "usize::MAX 必须报错而不是 panic");
        assert!(c.take(3).is_ok(), "取完剩余 3 字节应当成功");
        assert!(c.take(1).is_err(), "已到末尾，再取必须报错");
    }

    /// 畸形文件里的巨大计数不能让 `Vec::with_capacity` 直接申请 TB 级内存。
    #[test]
    fn slice_u64_rejects_absurd_count() {
        // uvarint(1000) = 0xE8 0x07，后面只跟 8 个字节 —— 只够 1 个元素。
        let mut buf = vec![0xE8, 0x07];
        buf.extend_from_slice(&[0u8; 8]);
        let mut c = Cur::new(&buf);
        let e = c.slice_u64().unwrap_err();
        assert!(
            e.contains("only") && e.contains("1000"),
            "应说明想要多少、能放多少：{e}"
        );
    }

    /// 不是 srs 的文件必须明确报错，而不是解析出一堆垃圾规则。
    #[test]
    fn load_rejects_non_srs_file() {
        let p = std::env::temp_dir().join(format!("dnsdk-notsrs-{}", std::process::id()));
        std::fs::write(&p, b"<html>502 Bad Gateway</html>").unwrap();
        let e = match load(&p) {
            Ok(_) => panic!("非 srs 文件不应解析成功"),
            Err(e) => e,
        };
        assert!(e.contains("not a sing-box rule-set"), "unexpected: {e}");
        std::fs::remove_file(&p).ok();
    }
}
