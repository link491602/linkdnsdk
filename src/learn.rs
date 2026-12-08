//! Runtime route learning (the legacy `domain_output` plugin).
//!
//! Results are appended to the in-memory learned sets immediately (so the fast
//! path picks them up on the next query) and flushed to `state/gen/*.txt`
//! periodically.

use crate::rules::Learned;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Realip,
    Fakeip,
    Nov4,
    Nov6,
    Sv4,
}

impl Kind {
    fn file(self) -> &'static str {
        match self {
            Kind::Realip => "realiprule.txt",
            Kind::Fakeip => "fakeiprule.txt",
            Kind::Nov4 => "nov4rule.txt",
            Kind::Nov6 => "nov6rule.txt",
            Kind::Sv4 => "sv4rule.txt",
        }
    }
}

pub struct Learner {
    dir: PathBuf,
    learned: Arc<Learned>,
    dirty: AtomicBool,
    pub enabled: AtomicBool,
    pub added: std::sync::atomic::AtomicU64,
}

impl Learner {
    pub fn new(dir: PathBuf, learned: Arc<Learned>, enabled: bool) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            learned,
            dirty: AtomicBool::new(false),
            enabled: AtomicBool::new(enabled),
            added: Default::default(),
        }
    }

    pub fn record(&self, kind: Kind, name: &str) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        // DNS allows arbitrary bytes in a label, so a malformed query could otherwise
        // poison the learned lists with unqueryable keys. Only learn host names.
        if !is_learnable(name) {
            return;
        }
        let lock = match kind {
            Kind::Realip => &self.learned.realip,
            Kind::Fakeip => &self.learned.fakeip,
            Kind::Nov4 => &self.learned.nov4,
            Kind::Nov6 => &self.learned.nov6,
            Kind::Sv4 => &self.learned.sv4,
        };
        let now = crate::rules::now_day();
        // A fresh entry needs no work at all: this is the common case (every
        // `geosite_cn` hit re-records its Realip mark), so it must stay a read.
        match lock.read() {
            Ok(set) => {
                if set.fresh_exact(name, now) {
                    return;
                }
            }
            Err(_) => return,
        }
        if let Ok(mut set) = lock.write() {
            // Insert when absent, refresh the day when stale — that is how a
            // name that fell out of the TTL window gets its clock restarted
            // after the re-classification that produced this call.
            let is_new = set.add_exact_day(name, now);
            if is_new {
                self.added.fetch_add(1, Ordering::Relaxed);
            }
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    pub fn flush_if_dirty(&self) {
        if self.dirty.swap(false, Ordering::Relaxed) {
            if let Err(e) = self.flush() {
                crate::log_warn!("learn flush failed: {e}");
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn flush(&self) -> Result<(), String> {
        let now = crate::rules::now_day();
        // Keep a few TTL windows of history before dropping an entry: a domain
        // that is visited once a month still deserves its learned mark until it
        // is clearly dead.
        let keep = crate::rules::learn_ttl_days().saturating_mul(4).max(30);
        let sets: [(Kind, &std::sync::RwLock<crate::rules::DomainSet>); 5] = [
            (Kind::Realip, &self.learned.realip),
            (Kind::Fakeip, &self.learned.fakeip),
            (Kind::Nov4, &self.learned.nov4),
            (Kind::Nov6, &self.learned.nov6),
            (Kind::Sv4, &self.learned.sv4),
        ];
        for (kind, lock) in sets {
            let lines = match lock.write() {
                Ok(mut set) => {
                    set.prune(now, keep);
                    set.dump_lines()
                }
                Err(_) => continue,
            };
            if lines.is_empty() {
                continue;
            }
            write_atomic(&self.dir.join(kind.file()), &lines)?;
        }
        Ok(())
    }

    pub fn counts(&self) -> Vec<(&'static str, usize)> {
        // Report what the mapper will actually honour: an entry past its TTL is
        // ignored until it is re-learned, so counting it would overstate the
        // "记忆" totals shown in the WebUI.
        let now = crate::rules::now_day();
        let f = |l: &std::sync::RwLock<crate::rules::DomainSet>| {
            l.read().map(|s| s.fresh_len(now)).unwrap_or(0)
        };
        vec![
            ("记忆直连", f(&self.learned.realip)),
            ("记忆代理", f(&self.learned.fakeip)),
            ("记忆无V4", f(&self.learned.nov4)),
            ("记忆无V6", f(&self.learned.nov6)),
            ("特殊域名", f(&self.learned.sv4)),
        ]
    }
}

/// A host name we are willing to persist into the learned lists.
fn is_learnable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

fn write_atomic(path: &Path, lines: &[String]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("create {tmp:?}: {e}"))?;
        for l in lines {
            f.write_all(l.as_bytes()).map_err(|e| e.to_string())?;
            f.write_all(b"\n").map_err(|e| e.to_string())?;
        }
        f.flush().ok();
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp:?}: {e}"))
}
