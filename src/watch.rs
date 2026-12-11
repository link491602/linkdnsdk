//! macOS self-healing: detect network changes and wake-from-sleep, then reset
//! all upstream connection pools so stale sockets never linger.

use crate::engine::Engine;
use std::ffi::CStr;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// 这些前缀的接口不参与「网络变化」判定 —— 它们都是 macOS 的虚拟/临时接口：
///
///   awdl* / llw*  AirDrop / AirPlay，随用随起，几分钟就变一次
///   utun*         VPN / TUN（sing-box 自己重启就会重建）
///   bridge*       虚拟机/容器网桥
///   anpi* / ap*   Apple 私有网络接口、个人热点
///   pktap* / gif* / stf*  抓包与隧道伪接口
///
/// 把它们算进指纹的后果是：AWDL 启停、sing-box 重启都会触发一次「网络变化」，
/// 进而 reset 上游连接池、丢掉已建立的 TLS 会话与 HTTP/2 连接，
/// 下一次查询要重新握手。
fn is_virtual_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "awdl", "llw", "nan", "utun", "bridge", "anpi", "ap", "pktap", "gif", "stf", "vmenet",
        "vmnet",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

pub fn iface_fingerprint() -> u64 {
    unsafe {
        let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut addrs) != 0 {
            return 0;
        }
        let mut items: Vec<(String, [u8; 16], usize)> = Vec::new();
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
                        if !is_virtual_iface(name) {
                            let mut raw = [0u8; 16];
                            let len: usize = if family == libc::AF_INET {
                                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                                raw[..4].copy_from_slice(&sin.sin_addr.s_addr.to_ne_bytes());
                                4
                            } else {
                                let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                                raw.copy_from_slice(&sin6.sin6_addr.s6_addr);
                                16
                            };
                            items.push((name.to_string(), raw, len));
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(addrs);
        fingerprint_of(&mut items)
    }
}

/// 把一组 `(接口名, 地址字节, 有效长度)` 归一化成一个 u64。
///
/// 抽成独立的纯函数是为了**能被测试真正覆盖**：指纹的关键性质（顺序无关）只
/// 存在于这里的 `sort` 上，如果测试自己重写一遍排序再断言，把生产代码的
/// `sort` 删掉测试照样绿。采集逻辑（`getifaddrs`）单独留在 `iface_fingerprint`。
fn fingerprint_of(items: &mut [(String, [u8; 16], usize)]) -> u64 {
    // 排序后再 hash：`getifaddrs` 的返回顺序在接口增删时可能变化，
    // 同一个地址集合会算出不同指纹，表现为「什么都没变却重建了连接池」。
    items.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, raw, len) in items.iter() {
        name.hash(&mut hasher);
        raw[..*len].hash(&mut hasher);
    }
    hasher.finish()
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
                "wake detected (wall {sys_delta}s vs monotonic {inst_delta}s)"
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
                crate::log_info!("network change settled");
                engine.reset_upstreams();
                pending = None;
            }
        }

        last_sys = now_sys;
        last_inst = now_inst;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 虚拟接口必须排除，物理接口必须保留。
    ///
    /// 算进指纹的代价不是"多算一次"，而是 AWDL 启停 / sing-box 重启都会
    /// 触发一次 reset：境外 DoH 的 reqwest Client 被重建，已建立的 TLS 会话
    /// 和 HTTP/2 连接全部丢弃，下一次查询要重新握手。
    #[test]
    fn virtual_ifaces_are_excluded_physical_kept() {
        for n in ["awdl0", "llw0", "utun3", "bridge0", "anpi1", "pktap0", "ap1"] {
            assert!(is_virtual_iface(n), "{n} 应视为虚拟接口");
        }
        for n in ["en0", "en1", "lo0"] {
            assert!(!is_virtual_iface(n), "{n} 是物理接口，不该排除");
        }
    }

    /// 指纹必须与接口枚举顺序无关：同样的集合，顺序打乱也要得到同一个值。
    ///
    /// 关键点是这里**调用生产代码的 `fingerprint_of`**，不自己重写排序。否则把
    /// `fingerprint_of` 里的 `items.sort()` 删掉，这个测试仍然会绿。
    #[test]
    fn fingerprint_is_order_independent() {
        fn item(name: &str, last: u8) -> (String, [u8; 16], usize) {
            let mut raw = [0u8; 16];
            raw[0] = last;
            (name.to_string(), raw, 4)
        }
        let mut a = vec![item("en0", 1), item("en1", 2), item("en2", 3)];
        let mut b = vec![item("en2", 3), item("en0", 1), item("en1", 2)];
        assert_eq!(
            fingerprint_of(&mut a),
            fingerprint_of(&mut b),
            "顺序不同的同一集合必须得到同一个指纹"
        );

        // 反过来：内容变了就必须变，否则「网卡换了」这件事会被漏掉。
        let mut c = vec![item("en0", 1), item("en1", 2), item("en2", 9)];
        assert_ne!(
            fingerprint_of(&mut a),
            fingerprint_of(&mut c),
            "地址变化必须改变指纹"
        );
    }
}
