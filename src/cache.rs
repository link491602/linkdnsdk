//! Response cache: TTL + optimistic (stale-while-revalidate) + disk dump.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub ns: u8,
    pub name: Box<str>,
    pub qtype: u16,
    pub do_bit: bool,
    /// `leak_mode` is part of the key on purpose. The original mosdns keeps
    /// `cache_all` and `cache_all_noleak` as two separate instances so an answer
    /// produced in one mode is never served in the other; a single cache needs the
    /// flag in the key to get the same isolation.
    pub leak: bool,
}

struct Entry {
    wire: Vec<u8>,
    expire: u64,
    stored: u64,
    fakeip: bool,
    /// Which upstream produced this answer, kept so that a cache hit can still
    /// tell the log where the record originally came from.
    label: Box<str>,
}

struct Inner {
    map: HashMap<Key, Entry>,
    seq: u64,
}

pub struct Cache {
    inner: Mutex<Inner>,
    size: usize,
    lazy_ttl: u64,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub stale: AtomicU64,
}

pub struct Hit {
    pub wire: Vec<u8>,
    pub stale: bool,
    pub label: String,
}

/// One row of the cache listing shown in the WebUI.
pub struct Row {
    pub name: String,
    pub qtype: u16,
    pub ttl_left: i64,
    pub stale: bool,
    pub label: String,
    pub fakeip: bool,
    /// The cached addresses, decoded on demand (only the listing needs them).
    pub answers: String,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Cache {
    pub fn new(size: usize, lazy_ttl: u64) -> Self {
        Self {
            inner: Mutex::new(Inner { map: HashMap::new(), seq: 0 }),
            size,
            lazy_ttl,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            stale: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).map.len()
    }

    pub fn get(&self, key: &Key) -> Option<Hit> {
        let now = now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = match inner.map.get(key) {
            Some(e) => e,
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        if now < entry.expire {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(Hit { wire: entry.wire.clone(), stale: false, label: entry.label.to_string() });
        }
        if now.saturating_sub(entry.expire) <= self.lazy_ttl {
            self.hits.fetch_add(1, Ordering::Relaxed);
            self.stale.fetch_add(1, Ordering::Relaxed);
            return Some(Hit { wire: entry.wire.clone(), stale: true, label: entry.label.to_string() });
        }
        inner.map.remove(key);
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub fn insert(&self, key: Key, wire: Vec<u8>, ttl: u32, fakeip: bool, label: &str) {
        if ttl == 0 {
            return;
        }
        let ttl = if fakeip { ttl.min(600) } else { ttl.min(86_400 * 7) };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.seq += 1;
        let seq = inner.seq;
        inner.map.insert(
            key,
            Entry {
                wire,
                expire: now() + ttl as u64,
                stored: seq,
                fakeip,
                label: label.into(),
            },
        );
        if inner.map.len() > self.size {
            evict(&mut inner, self.size);
        }
    }

    /// Snapshot for the WebUI: newest-stored first, dead entries dropped.
    ///
    /// `ttl_left` goes negative once the record has expired — that is the
    /// stale-while-revalidate window, not a bug.
    pub fn rows(&self, limit: usize) -> Vec<Row> {
        let now = now();
        let inner = match self.inner.lock() {
            Ok(i) => i,
            Err(_) => return Vec::new(),
        };
        let horizon = now.saturating_sub(self.lazy_ttl);
        let mut out: Vec<(u64, Row)> = inner
            .map
            .iter()
            .filter(|(_, e)| e.expire >= horizon)
            .map(|(k, e)| {
                let answers = match crate::dnsmsg::parse(&e.wire) {
                    Ok(m) => crate::engine::answers_text(&m),
                    Err(_) => String::new(),
                };
                (
                    e.stored,
                    Row {
                        name: k.name.to_string(),
                        qtype: k.qtype,
                        ttl_left: e.expire as i64 - now as i64,
                        stale: e.expire < now,
                        label: e.label.to_string(),
                        fakeip: e.fakeip,
                        answers,
                    },
                )
            })
            .collect();
        out.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().take(limit).map(|(_, r)| r).collect()
    }

    pub fn flush(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = inner.map.len();
        inner.map.clear();
        n
    }

    fn prune_expired(&self) {
        let now = now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let horizon = now.saturating_sub(self.lazy_ttl);
        inner.map.retain(|_, e| e.expire >= horizon);
    }

    pub fn dump(&self, path: &Path) -> Result<usize, String> {
        self.prune_expired();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let tmp = path.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| format!("create {tmp:?}: {e}"))?;
            f.write_all(b"DRC2").map_err(|e| e.to_string())?;
            let entries: Vec<(&Key, &Entry)> =
                inner.map.iter().filter(|(_, e)| !e.fakeip).collect();
            f.write_all(&(entries.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
            for (k, e) in entries {
                f.write_all(&(k.name.len() as u16).to_le_bytes()).ok();
                f.write_all(k.name.as_bytes()).ok();
                f.write_all(&k.qtype.to_le_bytes()).ok();
                f.write_all(&[k.do_bit as u8, k.ns | if k.leak { 0x10 } else { 0 }]).ok();
                f.write_all(&e.expire.to_le_bytes()).ok();
                f.write_all(&(e.wire.len() as u32).to_le_bytes()).ok();
                f.write_all(&e.wire).ok();
                f.write_all(&(e.label.len() as u16).to_le_bytes()).ok();
                f.write_all(e.label.as_bytes()).ok();
            }
            f.flush().ok();
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp:?}: {e}"))?;
        Ok(inner.map.len())
    }

    pub fn load(&self, path: &Path) -> Result<usize, String> {
        let mut f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(_) => return Ok(0),
        };
        let mut magic = [0u8; 4];
        if f.read_exact(&mut magic).is_err() || &magic != b"DRC2" {
            // DRC1 records have no upstream label and no `leak` flag, so every
            // entry would land in the wrong mode and sit there as dead weight.
            // A cache is cheap to rebuild — drop the file instead of guessing.
            return Ok(0);
        }
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let mut p = 0usize;
        let read_u32 = |p: &mut usize| -> Option<u32> {
            if *p + 4 > buf.len() {
                return None;
            }
            let v = u32::from_le_bytes(buf[*p..*p + 4].try_into().ok()?);
            *p += 4;
            Some(v)
        };
        let count = match read_u32(&mut p) {
            Some(v) => v as usize,
            None => return Ok(0),
        };
        let now = now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..count {
            if p + 2 > buf.len() {
                break;
            }
            let nlen = u16::from_le_bytes(buf[p..p + 2].try_into().unwrap()) as usize;
            p += 2;
            if p + nlen + 2 + 2 + 8 + 4 > buf.len() {
                break;
            }
            let name = String::from_utf8_lossy(&buf[p..p + nlen]).into_owned();
            p += nlen;
            let qtype = u16::from_le_bytes(buf[p..p + 2].try_into().unwrap());
            p += 2;
            let do_bit = buf[p] != 0;
            // Bit 4 of the ns byte carries `leak`; low nibble is the entry number.
            let ns = buf[p + 1] & 0x0f;
            let leak = buf[p + 1] & 0x10 != 0;
            p += 2;
            let expire = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
            p += 8;
            let wlen = u32::from_le_bytes(buf[p..p + 4].try_into().unwrap()) as usize;
            p += 4;
            if p + wlen > buf.len() {
                break;
            }
            let wire = buf[p..p + wlen].to_vec();
            p += wlen;
            let label = {
                if p + 2 > buf.len() {
                    break;
                }
                let llen = u16::from_le_bytes(buf[p..p + 2].try_into().unwrap()) as usize;
                p += 2;
                if p + llen > buf.len() {
                    break;
                }
                let s = String::from_utf8_lossy(&buf[p..p + llen]).into_owned();
                p += llen;
                s
            };
            if expire <= now {
                continue;
            }
            inner.seq += 1;
            let seq = inner.seq;
            inner.map.insert(
                Key { ns, name: name.into_boxed_str(), qtype, do_bit, leak },
                Entry { wire, expire, stored: seq, fakeip: false, label: label.into() },
            );
        }
        Ok(inner.map.len())
    }
}

fn evict(inner: &mut Inner, target: usize) {
    let mut keys: Vec<(u64, Key)> = inner
        .map
        .iter()
        .map(|(k, e)| (e.stored, k.clone()))
        .collect();
    keys.sort_unstable_by_key(|(s, _)| *s);
    let drop_n = (keys.len() - target) + target / 10 + 1;
    for (_, k) in keys.into_iter().take(drop_n) {
        inner.map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Key {
        Key { ns: 0, name: name.into(), qtype: 1, do_bit: false, leak: true }
    }

    #[test]
    fn hit_keeps_the_originating_upstream() {
        let c = Cache::new(100, 259_200);
        c.insert(key("a.example"), vec![1, 2, 3], 600, false, "udp://211.136.192.6:53");
        let h = c.get(&key("a.example")).expect("hit");
        assert!(!h.stale);
        assert_eq!(h.label, "udp://211.136.192.6:53");
        assert_eq!(h.wire, vec![1, 2, 3]);
    }

    #[test]
    fn dump_and_load_preserve_the_label() {
        let dir = std::env::temp_dir().join(format!("dnsdk-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache.dump");

        let a = Cache::new(100, 259_200);
        a.insert(key("x.example"), vec![9, 9], 600, false, "udp://[2409:8057:2000:2::8]:53");
        a.dump(&path).unwrap();

        let b = Cache::new(100, 259_200);
        assert_eq!(b.load(&path).unwrap(), 1);
        let h = b.get(&key("x.example")).expect("hit after load");
        assert_eq!(h.label, "udp://[2409:8057:2000:2::8]:53");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_drc1_dump_is_discarded() {
        let dir = std::env::temp_dir().join(format!("dnsdk-cache1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.dump");

        // Hand-build a DRC1 record: no label, no leak flag.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DRC1");
        buf.extend_from_slice(&1u32.to_le_bytes());
        let name = b"old.example";
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&[0u8, 0u8]);
        buf.extend_from_slice(&(now() + 600).to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&[7, 7]);
        std::fs::write(&path, &buf).unwrap();

        let c = Cache::new(100, 259_200);
        // Ambiguous mode flag → refuse the file rather than cache the wrong answers.
        assert_eq!(c.load(&path).unwrap(), 0);
        assert!(c.get(&key("old.example")).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn leak_mode_answers_do_not_cross_over() {
        // mosdns keeps cache_all and cache_all_noleak apart for exactly this reason.
        let c = Cache::new(100, 259_200);
        let leak_key = Key { leak: true, ..key("f.example") };
        let noleak_key = Key { leak: false, ..key("f.example") };
        c.insert(leak_key.clone(), vec![1], 600, false, "udp://127.0.0.1:53533");
        c.insert(noleak_key.clone(), vec![2], 600, false, "https://8.8.8.8/dns-query");
        assert_eq!(c.get(&leak_key).unwrap().wire, vec![1]);
        assert_eq!(c.get(&noleak_key).unwrap().wire, vec![2]);

        // The flag must survive a dump/load round trip.
        let dir = std::env::temp_dir().join(format!("dnsdk-leak-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.dump");
        c.dump(&path).unwrap();
        let d = Cache::new(100, 259_200);
        d.load(&path).unwrap();
        assert_eq!(d.get(&leak_key).unwrap().wire, vec![1]);
        assert_eq!(d.get(&noleak_key).unwrap().wire, vec![2]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stale_window_is_lazy_ttl_not_the_record_ttl() {
        let c = Cache::new(100, 259_200);
        c.insert(key("s.example"), vec![1], 1, false, "udp://1.1.1.1:53");
        // Force the entry to look like it expired 100 s ago.
        {
            let mut inner = c.inner.lock().unwrap_or_else(|e| e.into_inner());
            let e = inner.map.get_mut(&key("s.example")).unwrap();
            e.expire = now().saturating_sub(100);
        }
        let h = c.get(&key("s.example")).expect("still inside lazy window");
        assert!(h.stale);
        assert_eq!(h.label, "udp://1.1.1.1:53");

        // Push it past the lazy window: the entry is dropped, next get misses.
        {
            let mut inner = c.inner.lock().unwrap_or_else(|e| e.into_inner());
            let e = inner.map.get_mut(&key("s.example")).unwrap();
            e.expire = now().saturating_sub(259_201);
        }
        assert!(c.get(&key("s.example")).is_none());
    }
}
