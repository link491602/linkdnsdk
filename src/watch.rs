//! macOS self-healing: detect network changes and wake-from-sleep, then reset
//! all upstream connection pools so stale sockets never linger.

use crate::engine::Engine;
use std::ffi::CStr;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub fn iface_fingerprint() -> u64 {
    unsafe {
        let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut addrs) != 0 {
            return 0;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut cur = addrs;
        while !cur.is_null() {
            let ifa = &*cur;
            let flags = ifa.ifa_flags;
            let up = flags & (libc::IFF_UP as u32) != 0;
            let loopback = flags & (libc::IFF_LOOPBACK as u32) != 0;
            if up && !loopback && !ifa.ifa_addr.is_null() {
                let family = (*ifa.ifa_addr).sa_family as i32;
                if family == libc::AF_INET || family == libc::AF_INET6 {
                    if let Ok(name) = CStr::from_ptr(ifa.ifa_name).to_str() {
                        name.hash(&mut hasher);
                    }
                    if family == libc::AF_INET {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        sin.sin_addr.s_addr.hash(&mut hasher);
                    } else {
                        let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                        sin6.sin6_addr.s6_addr.hash(&mut hasher);
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(addrs);
        hasher.finish()
    }
}

pub async fn watch(engine: Arc<Engine>) {
    let mut last_fp = iface_fingerprint();
    let mut last_sys = SystemTime::now();
    let mut last_inst = Instant::now();
    let mut pending: Option<Instant> = None;

    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        let now_sys = SystemTime::now();
        let now_inst = Instant::now();
        let sys_delta = now_sys
            .duration_since(last_sys)
            .unwrap_or_default()
            .as_secs();
        let inst_delta = now_inst.duration_since(last_inst).as_secs();

        // On macOS the monotonic clock does not advance while the machine is
        // asleep, so a large wall-clock jump means we just woke up.
        if sys_delta > inst_delta + 15 {
            crate::log_info!(
                "wake detected (wall {sys_delta}s vs monotonic {inst_delta}s), resetting upstreams"
            );
            engine.reset_upstreams();
            pending = None;
        }

        let fp = iface_fingerprint();
        if fp != last_fp {
            last_fp = fp;
            // debounce: network stacks settle within ~1s
            pending = Some(Instant::now());
        } else if let Some(t) = pending {
            if t.elapsed() >= Duration::from_millis(1200) {
                crate::log_info!("network change settled, resetting upstreams");
                engine.reset_upstreams();
                pending = None;
            }
        }

        last_sys = now_sys;
        last_inst = now_inst;
    }
}
