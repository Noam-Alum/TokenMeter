use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};

/// Source IPs that have sent requests, kept in memory until identity
/// resolution (spec section 1.1) maps them to users.
///
/// Safe to share between tasks; every method takes `&self`. Entries are lost
/// on restart.
#[derive(Debug, Default)]
pub struct ClientRegistry {
    ips: Mutex<BTreeSet<IpAddr>>,
}

impl ClientRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a request's source IP. Returns `true` the first time an IP is
    /// seen.
    ///
    /// IPv4 clients reaching a dual-stack listener arrive as IPv4-mapped
    /// IPv6 addresses (`::ffff:a.b.c.d`); they are stored as plain IPv4 so
    /// one machine has one entry.
    pub fn record(&self, ip: IpAddr) -> bool {
        self.lock().insert(ip.to_canonical())
    }

    /// The recorded IPs, sorted.
    pub fn ips(&self) -> Vec<IpAddr> {
        self.lock().iter().copied().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<IpAddr>> {
        // A panic while holding the lock cannot leave a set of IPs
        // inconsistent, so keep using it rather than propagating poison.
        self.ips.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn records_each_ip_once() {
        let registry = ClientRegistry::new();
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
        assert!(registry.record(ip));
        assert!(!registry.record(ip));
        assert_eq!(registry.ips(), [ip]);
    }

    #[test]
    fn stores_ipv4_mapped_ipv6_as_ipv4() {
        let registry = ClientRegistry::new();
        let v4 = Ipv4Addr::new(10, 0, 0, 7);
        assert!(registry.record(IpAddr::V6(v4.to_ipv6_mapped())));
        assert!(!registry.record(IpAddr::V4(v4)));
        assert_eq!(registry.ips(), [IpAddr::V4(v4)]);
    }

    #[test]
    fn keeps_real_ipv6_addresses() {
        let registry = ClientRegistry::new();
        let ip = IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 7));
        registry.record(ip);
        assert_eq!(registry.ips(), [ip]);
    }
}
