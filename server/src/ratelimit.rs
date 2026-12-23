//! A small in-memory token bucket per client address for the sign-in endpoints (`/auth/*`).
//! One process only: with several Barycenter instances each keeps its own buckets.
//!
//! The client address is the TCP peer. `X-Forwarded-For` is believed only when the peer is in
//! `trusted_proxies` (empty by default): then the address is the right-most entry that is not
//! itself a trusted proxy (a `:port` on an entry is ignored). A client cannot pick its bucket
//! by sending the header.
//!
//! IPv6 clients are counted per /64 (one customer network usually gets a /64 or more, so
//! counting single addresses would let one client rotate through 2^64 of them). At most
//! [`MAX_BUCKETS`] buckets are kept: idle (full) ones are dropped first, then the oldest.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;

use axum::http::HeaderMap;
use ipnet::IpNet;

/// Most buckets kept at once.
pub const MAX_BUCKETS: usize = 10_000;

/// The bucket of an address: IPv4 as it is (also when written IPv4-mapped), IPv6 by its /64.
pub fn bucket_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(std::net::Ipv6Addr::from(
                u128::from(v6) & !((1u128 << 64) - 1),
            )),
        },
    }
}

/// One `X-Forwarded-For` entry: an address, maybe with a port (`192.0.2.1:5000`,
/// `[2001:db8::1]:443`).
fn parse_hop(hop: &str) -> Option<IpAddr> {
    let h = hop.trim();
    h.parse::<IpAddr>()
        .ok()
        .or_else(|| h.parse::<SocketAddr>().ok().map(|s| s.ip()))
}

/// The TCP peer of a connection (set by `http::serve`; absent in in-process tests).
#[derive(Debug, Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

/// The address requests are counted under. `None` (no peer known) shares one bucket.
pub fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[IpNet]) -> Option<IpAddr> {
    let peer = peer?;
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|n| n.contains(ip));
    if !is_trusted(&peer) {
        return Some(peer);
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .collect();
    // From the right: skip trusted proxies; an entry that is not an address ends the walk
    // (nothing left of it can be believed) and the peer is used.
    for hop in hops.into_iter().rev() {
        match parse_hop(hop).ok_or(()) {
            Ok(ip) if is_trusted(&ip) => continue,
            Ok(ip) => return Some(ip),
            Err(_) => break,
        }
    }
    Some(peer)
}

/// A token bucket per key: client addresses (`Limiter`, the default) or anything else that
/// is `Copy + Eq + Hash` (browser sessions by the hash of their id).
pub struct Limiter<K = Option<IpAddr>> {
    per_minute: f64,
    /// The bucket's size (requests at once after a quiet spell); `per_minute` unless set.
    burst: f64,
    cap: usize,
    buckets: Mutex<HashMap<K, (f64, Instant)>>,
}

impl Limiter {
    pub fn new(per_minute: u32) -> Limiter {
        Limiter::with_cap(per_minute, MAX_BUCKETS)
    }

    pub fn with_cap(per_minute: u32, cap: usize) -> Limiter {
        Limiter::keyed_with_cap(per_minute, cap)
    }

    /// Take one token for the address `key` (IPv6 counted per /64); `Err(seconds)` to wait.
    pub fn take(&self, key: Option<IpAddr>) -> Result<(), u64> {
        self.take_at(key, Instant::now())
    }

    fn take_at(&self, key: Option<IpAddr>, now: Instant) -> Result<(), u64> {
        self.take_key_at(key.map(bucket_key), now)
    }
}

impl<K: Copy + Eq + std::hash::Hash> Limiter<K> {
    pub fn keyed(per_minute: u32) -> Limiter<K> {
        Limiter::keyed_with_cap(per_minute, MAX_BUCKETS)
    }

    pub fn keyed_with_cap(per_minute: u32, cap: usize) -> Limiter<K> {
        Limiter {
            per_minute: f64::from(per_minute.max(1)),
            burst: f64::from(per_minute.max(1)),
            cap: cap.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// A bucket of `burst` requests refilled at `per_minute` (the board API's limiter).
    pub fn keyed_burst(per_minute: u32, burst: u32) -> Limiter<K> {
        let mut l = Limiter::keyed(per_minute);
        l.burst = f64::from(burst.max(1));
        l
    }

    /// Buckets held now (tests).
    pub fn len(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Take one token for `key`; `Err(seconds)` to wait when the bucket is empty.
    pub fn take_key(&self, key: K) -> Result<(), u64> {
        self.take_key_at(key, Instant::now())
    }

    fn take_key_at(&self, key: K, now: Instant) -> Result<(), u64> {
        let rate = self.per_minute / 60.0;
        let mut b = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() >= self.cap && !b.contains_key(&key) {
            let full = self.burst;
            b.retain(|_, (tokens, at)| {
                *tokens + now.saturating_duration_since(*at).as_secs_f64() * rate < full
            });
            // Still full of busy buckets: drop the one used longest ago.
            while b.len() >= self.cap {
                let oldest = b.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k);
                match oldest {
                    Some(k) => {
                        b.remove(&k);
                    }
                    None => break,
                }
            }
        }
        let (tokens, at) = b.entry(key).or_insert((self.burst, now));
        *tokens =
            (*tokens + now.saturating_duration_since(*at).as_secs_f64() * rate).min(self.burst);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - *tokens) / rate).ceil().max(1.0) as u64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::time::Duration;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_full_map_drops_idle_buckets_before_the_oldest_busy_one() {
        let l: Limiter<u8> = Limiter::keyed_with_cap(60, 2);
        let t = Instant::now();
        // k1: busy and the oldest (30 of 60 used at t); k2: one used a second later.
        for _ in 0..30 {
            l.take_key_at(1, t).unwrap();
        }
        l.take_key_at(2, t + Duration::from_secs(1)).unwrap();
        // Three seconds on, k2 has refilled (idle) and k1 has not: k2 goes, k1 stays.
        l.take_key_at(3, t + Duration::from_secs(3)).unwrap();
        let b = l.buckets.lock().unwrap();
        assert!(b.contains_key(&1) && b.contains_key(&3) && !b.contains_key(&2));
        drop(b);
        // No idle bucket left: the one used longest ago goes.
        l.take_key_at(4, t + Duration::from_secs(3)).unwrap();
        let b = l.buckets.lock().unwrap();
        assert!(b.contains_key(&3) && b.contains_key(&4) && !b.contains_key(&1));
    }

    #[test]
    fn a_bucket_allows_its_burst_then_refills() {
        let l = Limiter::new(3);
        let t = Instant::now();
        let k = Some(ip("192.0.2.1"));
        for _ in 0..3 {
            assert!(l.take_at(k, t).is_ok());
        }
        let wait = l.take_at(k, t).unwrap_err();
        assert!((1..=20).contains(&wait), "{wait}");
        // Another address has its own bucket.
        assert!(l.take_at(Some(ip("192.0.2.2")), t).is_ok());
        // 3 a minute: one token back after 20 s.
        assert!(l.take_at(k, t + Duration::from_secs(21)).is_ok());
        assert!(l.take_at(k, t + Duration::from_secs(21)).is_err());
    }

    #[test]
    fn ipv6_is_counted_per_64_and_the_bucket_count_is_capped() {
        let l = Limiter::with_cap(1, 3);
        let t = Instant::now();
        assert!(l.take_at(Some(ip("2001:db8:1:2::1")), t).is_ok());
        // Same /64, another address: same bucket, already empty.
        assert!(l.take_at(Some(ip("2001:db8:1:2:ffff::9")), t).is_err());
        assert!(l
            .take_at(Some(ip("2001:db8:1:3::1")), t + Duration::from_micros(500))
            .is_ok());
        assert_eq!(bucket_key(ip("::ffff:192.0.2.7")), ip("192.0.2.7"));
        // Busy buckets beyond the cap: the oldest goes.
        assert!(l
            .take_at(Some(ip("192.0.2.1")), t + Duration::from_millis(1))
            .is_ok());
        assert_eq!(l.len(), 3);
        assert!(l
            .take_at(Some(ip("192.0.2.2")), t + Duration::from_millis(2))
            .is_ok());
        assert_eq!(l.len(), 3);
        // The /64 used first was evicted, so it starts full again.
        assert!(l
            .take_at(Some(ip("2001:db8:1:2::5")), t + Duration::from_millis(3))
            .is_ok());
        assert_eq!(l.len(), 3);
    }

    #[test]
    fn forwarded_for_entries_may_carry_ports() {
        let trusted: Vec<IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7:5123, [2001:db8::5]:443"),
        );
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &h, &trusted),
            Some(ip("2001:db8::5"))
        );
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7:5123"),
        );
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &h, &trusted),
            Some(ip("198.51.100.7"))
        );
    }

    #[test]
    fn forwarded_for_is_ignored_unless_the_peer_is_a_trusted_proxy() {
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 198.51.100.7, 10.0.0.2"),
        );
        let none: Vec<IpNet> = vec![];
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &h, &none),
            Some(ip("10.0.0.1"))
        );
        let trusted: Vec<IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        // The right-most address that is not a trusted proxy.
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &h, &trusted),
            Some(ip("198.51.100.7"))
        );
        // A peer outside the list cannot choose its address.
        assert_eq!(
            client_ip(Some(ip("192.0.2.5")), &h, &trusted),
            Some(ip("192.0.2.5"))
        );
        assert_eq!(client_ip(None, &h, &trusted), None);
        let mut junk = HeaderMap::new();
        junk.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &junk, &trusted),
            Some(ip("10.0.0.1"))
        );
    }
}
