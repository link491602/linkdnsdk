//! Response cache: TTL + optimistic (stale-while-revalidate) + disk dump.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub ns: u8,
    pub name: Box<str>,
    pub qtype: u16,
    /// QCLASS. Almost always IN (1), but a CH/HS query must never be served an
    /// IN answer: same name and type, different namespace entirely.
    pub qclass: u16,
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
    /// Monotonic insert order. Only used to sort the WebUI listing (newest
    /// first); eviction uses `last_used`.
    stored: u64,
    /// Monotonic *access* order — bumped on every hit. This is what makes the
    /// eviction policy LRU instead of FIFO: a hot name inserted an hour ago
    /// outlives a cold one inserted a minute ago.
    last_used: u64,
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
    /// Serialises `dump` and nothing else. Two dumps would race on the same
    /// `path.with_extension("tmp")` and the loser could rename a half-written
    /// file into place, destroying the previous good dump. Queries never touch
    /// this lock, so it cannot stall DNS.
    dump_lock: Mutex<()>,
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
    /// Seconds left before the record expires (0 when already stale). Served as
    /// the response TTL so the client's own cache counts down from here instead
    /// of restarting at the original TTL on every hit.
    pub ttl_left: u32,
}

/// Raw fields copied out under the lock, before the (lock-free) decoding step
/// that turns them into a [`Row`].
type Picked = (String, u16, u64, bool, String, bool, Vec<u8>);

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
            dump_lock: Mutex::new(()),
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
        // Split the guard once so `seq` and `map` can be borrowed together.
        let Inner { map, seq } = &mut *inner;

        // One lookup instead of three (probe for dead, probe for live, then
        // probe again to touch). Past the lazy window the record is dead
        // weight — drop it on the way past instead of carrying it until the
        // next eviction.
        let Some(e) = map.get_mut(key) else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if now.saturating_sub(e.expire) > self.lazy_ttl {
            map.remove(key);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        // Touch: a hit is what makes this an LRU and not a FIFO.
        *seq += 1;
        e.last_used = *seq;

        let expire = e.expire;
        let stale = now >= expire;
        let wire = e.wire.clone();
        let label = e.label.to_string();

        self.hits.fetch_add(1, Ordering::Relaxed);
        if stale {
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
        let ttl_left = expire.saturating_sub(now).min(u32::MAX as u64) as u32;
        Some(Hit { wire, stale, label, ttl_left })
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
                last_used: seq,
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
        let horizon = now.saturating_sub(self.lazy_ttl);
        // Under the lock: pick the newest `limit` entries and clone only those.
        // Parsing a DNS message and formatting addresses is the expensive part
        // and it needs no lock at all — doing it here used to freeze every
        // query for as long as the panel took to render.
        let picked: Vec<Picked> = {
            let inner = match self.inner.lock() {
                Ok(i) => i,
                Err(_) => return Vec::new(),
            };
            let mut keys: Vec<(u64, &Key)> = inner
                .map
                .iter()
                .filter(|(_, e)| e.expire >= horizon)
                .map(|(k, e)| (e.stored, k))
                .collect();
            keys.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
            keys.truncate(limit);
            keys.into_iter()
                .filter_map(|(_, k)| {
                    let e = inner.map.get(k)?;
                    Some((
                        k.name.to_string(),
                        k.qtype,
                        e.expire,
                        e.expire < now,
                        e.label.to_string(),
                        e.fakeip,
                        e.wire.clone(),
                    ))
                })
                .collect()
        };

        picked
            .into_iter()
            .map(|(name, qtype, expire, stale, label, fakeip, wire)| {
                let answers = match crate::dnsmsg::parse(&wire) {
                    Ok(m) => crate::engine::answers_text(&m),
                    Err(_) => String::new(),
                };
                Row {
                    name,
                    qtype,
                    ttl_left: expire as i64 - now as i64,
                    stale,
                    label,
                    fakeip,
                    answers,
                }
            })
            .collect()
    }

    pub fn flush(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = inner.map.len();
        inner.map.clear();
        n
    }

    pub fn dump(&self, path: &Path) -> Result<usize, String> {
        // The temp file name is fixed (`path.with_extension("tmp")`), so a
        // scheduled dump, an `/api/cache/save` and the shutdown dump could
        // otherwise interleave their writes and publish a corrupt file.
        let _serial = self.dump_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Everything the writer needs, taken in one short lock hold. The write
        // itself can be tens of thousands of records; keeping the lock across it
        // froze every `get()` in the process (all four listeners) for the whole
        // dump, which is the last thing a DNS server should do.
        let snapshot: Vec<(Key, Vec<u8>, u64, Box<str>)> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = now();
            let horizon = now.saturating_sub(self.lazy_ttl);
            inner.map.retain(|_, e| e.expire >= horizon);
            inner
                .map
                .iter()
                .filter(|(_, e)| !e.fakeip)
                // The on-disk format (DRC2) predates `qclass` and has no field
                // for it. Every entry this resolver stores in practice is IN,
                // so drop the theoretical CH/HS one instead of bumping the
                // magic and discarding a warm cache on every upgrade.
                .filter(|(k, _)| k.qclass == 1)
                .map(|(k, e)| (k.clone(), e.wire.clone(), e.expire, e.label.clone()))
                .collect()
        };

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {parent:?}: {e}"))?;
        }
        let tmp = path.with_extension("tmp");
        write_snapshot(&tmp, &snapshot)?;
        // Only now is the old file safe to replace: a half-written or failed
        // dump leaves the previous one intact instead of destroying it.
        std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp:?}: {e}"))?;
        Ok(snapshot.len())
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
                // Only IN entries are written (see `save`), so anything read
                // back from disk is IN by construction.
                Key { ns, name: name.into_boxed_str(), qtype, qclass: 1, do_bit, leak },
                Entry {
                    wire,
                    expire,
                    stored: seq,
                    // The dump has no access order; insertion order is the best
                    // available approximation until the first hit bumps it.
                    last_used: seq,
                    fakeip: false,
                    label: label.into(),
                },
            );
        }
        Ok(inner.map.len())
    }
}

/// Write one `DRC2` file. Every write is checked: a partial dump must fail
/// loudly so `dump` never renames it over a good file.
fn write_snapshot(path: &Path, entries: &[(Key, Vec<u8>, u64, Box<str>)]) -> Result<(), String> {
    use std::io::{BufWriter, Write};
    let f = std::fs::File::create(path).map_err(|e| format!("create {path:?}: {e}"))?;
    let mut w = BufWriter::new(f);
    let wr = |w: &mut BufWriter<std::fs::File>, b: &[u8]| -> Result<(), String> {
        w.write_all(b).map_err(|e| format!("write {path:?}: {e}"))
    };
    wr(&mut w, b"DRC2")?;
    wr(&mut w, &(entries.len() as u32).to_le_bytes())?;
    for (k, wire, expire, label) in entries {
        wr(&mut w, &(k.name.len() as u16).to_le_bytes())?;
        wr(&mut w, k.name.as_bytes())?;
        wr(&mut w, &k.qtype.to_le_bytes())?;
        wr(&mut w, &[k.do_bit as u8, k.ns | if k.leak { 0x10 } else { 0 }])?;
        wr(&mut w, &expire.to_le_bytes())?;
        wr(&mut w, &(wire.len() as u32).to_le_bytes())?;
        wr(&mut w, wire)?;
        wr(&mut w, &(label.len() as u16).to_le_bytes())?;
        wr(&mut w, label.as_bytes())?;
    }
    w.flush().map_err(|e| format!("flush {path:?}: {e}"))?;
    Ok(())
}

fn evict(inner: &mut Inner, target: usize) {
    let len = inner.map.len();
    let over = len.saturating_sub(target);
    if over == 0 {
        return;
    }
    // Trim more than strictly needed so the next eviction is far away — the
    // same amortisation the old code did with `over + target / 10 + 1`. Never
    // trim the whole map: the caller has just inserted an entry and expects it
    // to survive, even when `target` is a degenerate 1 or 2.
    let drop_n = (over + target / 10 + 1).min(len - 1);
    // Partial selection, not a full sort: we only need the `drop_n` coldest
    // stamps, and this runs while the global cache lock is held. Collecting
    // plain `u64`s instead of `Key` clones turns ~100k string allocations into
    // one `Vec` allocation, which is what made a full cache stall every query.
    let mut stamps: Vec<u64> = inner.map.values().map(|e| e.last_used).collect();
    stamps.select_nth_unstable(drop_n);
    let cutoff = stamps[drop_n];
    // `last_used` comes from a monotonic counter, so `>= cutoff` drops exactly
    // the `drop_n` coldest entries and keeps the newest one.
    inner.map.retain(|_, e| e.last_used >= cutoff);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Key {
        Key { ns: 0, name: name.into(), qtype: 1, qclass: 1, do_bit: false, leak: true }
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

    /// `example.com CH TXT` and `example.com IN TXT` share a name and a type
    /// but are different namespaces; the class has to be part of the key.
    #[test]
    fn qclass_is_part_of_the_identity() {
        let c = Cache::new(100, 259_200);
        let mut in_key = key("q.example");
        in_key.qtype = 16;
        let mut ch_key = in_key.clone();
        ch_key.qclass = 3;
        c.insert(in_key.clone(), vec![7], 600, false, "udp://211.136.192.6:53");
        assert!(c.get(&ch_key).is_none(), "a CH query must not see the IN answer");
        assert!(c.get(&in_key).is_some(), "the IN entry itself still hits");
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

    /// A hit must count down: the client's resolver caches what it is told, so
    /// replaying the original TTL on every hit silently doubles the effective
    /// lifetime of every record.
    #[test]
    fn hit_reports_the_remaining_ttl() {
        let c = Cache::new(100, 259_200);
        c.insert(key("t.example"), vec![1], 600, false, "udp://1.1.1.1:53");
        {
            let mut inner = c.inner.lock().unwrap_or_else(|e| e.into_inner());
            let e = inner.map.get_mut(&key("t.example")).unwrap();
            e.expire = now() + 120;
        }
        let h = c.get(&key("t.example")).expect("hit");
        assert!(!h.stale);
        assert!((119..=120).contains(&h.ttl_left), "ttl_left = {}", h.ttl_left);
    }

    /// Eviction is LRU, not FIFO: a name that is being hit must outlive names
    /// inserted after it but never touched again.
    #[test]
    fn eviction_prefers_the_least_recently_used() {
        // Room for 10; every insert past that trims 10 % + 1 of the coldest.
        let c = Cache::new(10, 259_200);
        c.insert(key("hot.example"), vec![1], 600, false, "udp://1.1.1.1:53");
        for i in 0..9 {
            c.insert(key(&format!("cold{i}.example")), vec![1], 600, false, "udp://1.1.1.1:53");
        }
        // Touch the oldest entry so it stops being the eviction candidate.
        assert!(c.get(&key("hot.example")).is_some());
        // Overflow: the coldest (cold0, inserted right after hot) goes first.
        c.insert(key("new.example"), vec![1], 600, false, "udp://1.1.1.1:53");
        assert!(c.get(&key("hot.example")).is_some(), "touched entry was evicted");
        assert!(c.get(&key("cold0.example")).is_none(), "untouched entry survived");
    }

    /// A tiny cache must still keep what was just inserted. The over-trim
    /// heuristic drops `10 % + 1`, which at capacity 2 is more than the map
    /// holds — clamping it to `len - 1` is what keeps the fresh entry alive.
    #[test]
    fn tiny_cache_keeps_the_newest_entry() {
        let c = Cache::new(2, 259_200);
        for i in 0..6 {
            c.insert(key(&format!("n{i}.example")), vec![1], 600, false, "udp://1.1.1.1:53");
        }
        assert!(c.len() <= 2, "cache grew past its limit: {}", c.len());
        assert!(c.get(&key("n5.example")).is_some(), "the newest entry was evicted");
    }

    /// Under real pressure (many evictions, not just one) the partial selection
    /// must still keep the hot entry and every freshly inserted one.
    #[test]
    fn eviction_under_pressure_keeps_the_hot_and_the_new() {
        let c = Cache::new(100, 259_200);
        c.insert(key("hot.example"), vec![1], 600, false, "udp://1.1.1.1:53");
        for i in 0..99 {
            c.insert(key(&format!("cold{i}.example")), vec![1], 600, false, "udp://1.1.1.1:53");
        }
        assert_eq!(c.len(), 100);
        assert!(c.get(&key("hot.example")).is_some());

        for i in 0..50 {
            c.insert(key(&format!("new{i}.example")), vec![1], 600, false, "udp://1.1.1.1:53");
        }
        assert!(c.len() <= 100, "cache grew past its limit: {}", c.len());
        assert!(c.get(&key("hot.example")).is_some(), "touched entry was evicted");
        for i in 0..50 {
            assert!(
                c.get(&key(&format!("new{i}.example"))).is_some(),
                "new{i} was evicted right after being inserted"
            );
        }
    }

    /// `dump` writes a fixed `*.tmp` name, so concurrent callers must be
    /// serialised instead of trampling each other's half-written file.
    #[test]
    fn concurrent_dumps_do_not_corrupt_the_file() {
        let dir = std::env::temp_dir().join(format!("dnsdk-dumplock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.dump");
        let c = std::sync::Arc::new(Cache::new(1000, 259_200));
        for i in 0..200 {
            c.insert(key(&format!("n{i}.example")), vec![1, 2, 3], 600, false, "udp://1.1.1.1:53");
        }
        let mut hs = Vec::new();
        for _ in 0..4 {
            let c = c.clone();
            let p = path.clone();
            hs.push(std::thread::spawn(move || c.dump(&p)));
        }
        for h in hs {
            assert!(h.join().unwrap().is_ok(), "a concurrent dump failed");
        }
        // Whatever survived the race must be a complete, loadable file.
        let c2 = Cache::new(1000, 259_200);
        assert_eq!(c2.load(&path).unwrap(), 200);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A failed write must not replace the previous dump: losing the cache is
    /// survivable, replacing a good file with a half-written one is not.
    #[test]
    fn dump_counts_only_what_it_wrote() {
        let dir = std::env::temp_dir().join(format!("dnsdk-dumpn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.dump");
        let c = Cache::new(100, 259_200);
        c.insert(key("real.example"), vec![1], 600, false, "udp://1.1.1.1:53");
        // FakeIP answers are deliberately not persisted.
        c.insert(key("fake.example"), vec![1], 600, true, "udp://127.0.0.1:53533");
        assert_eq!(c.dump(&path).unwrap(), 1, "count must exclude skipped entries");
        std::fs::remove_dir_all(&dir).ok();
    }
}
