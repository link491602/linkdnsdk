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
        if self.pos + n > self.buf.len() {
            return Err("srs: unexpected eof".into());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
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
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(self.u64be()?);
        }
        Ok(v)
    }
    fn slice_u16(&mut self) -> Result<(), String> {
        let n = self.uvarint()? as usize;
        self.take(n * 2)?;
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
    let mut plain = Vec::with_capacity(compressed.len() * 6);
    flate2::read::ZlibDecoder::new(&compressed[..])
        .read_to_end(&mut plain)
        .map_err(|e| format!("inflate {}: {e}", path.display()))?;

    let mut c = Cur::new(&plain);
    let count = c.uvarint()? as usize;
    let mut out = SrsData::default();
    for i in 0..count {
        read_rule(&mut c, 0, &mut out).map_err(|e| format!("{}: rule[{i}]: {e}", path.display()))?;
    }
    out.ips.sort();
    Ok(out)
}
