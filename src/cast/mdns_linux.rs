//! mDNS browser for Cast receivers.
//!
//! Windows' browser asks its own adapter API where the local networks are and
//! binds a socket per address. Linux has no such enumeration Lily needs for
//! playback, so this desktop browses once the Cast feature is ported; until
//! then the picker simply finds no receivers rather than failing.

use std::net::IpAddr;

/// A Cast receiver found on the local network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastDevice {
    pub id: String,
    pub name: String,
    /// The TXT `md`, left out when it only repeats the name.
    pub model: Option<String>,
    pub addr: IpAddr,
    pub port: u16,
}

/// Only LAN addresses, so a forged record can't point a cast at the internet.
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            (head & 0xfe00) == 0xfc00 || (head & 0xffc0) == 0xfe80
        }
    }
}

/// Browses until the returned handle is aborted.
pub fn browse(on_change: impl Fn(Vec<CastDevice>) + Send + 'static) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        // No receivers to report, so the picker stays empty.
        on_change(Vec::new());
        std::future::pending::<()>().await;
    })
    .abort_handle()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lan_addresses_are_local() {
        assert!(is_local_ip("192.168.1.4".parse().unwrap()));
        assert!(is_local_ip("10.0.0.9".parse().unwrap()));
        assert!(is_local_ip("169.254.3.2".parse().unwrap()));
        assert!(!is_local_ip("8.8.8.8".parse().unwrap()));
        assert!(is_local_ip("fe80::1".parse().unwrap()));
        assert!(is_local_ip("fd00::1".parse().unwrap()));
        assert!(!is_local_ip("2001:4860::1".parse().unwrap()));
    }
}
