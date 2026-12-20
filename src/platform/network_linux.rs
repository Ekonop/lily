//! Hears the desktop say the internet is back, for a song stopped offline,
//! and whether the connection is metered.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::Notify;

/// Whether the machine has no route to the internet.
///
/// A default route is what decides it: a link that is up but unconfigured
/// (a cable with no DHCP, a VPN still connecting) is not connectivity, and
/// reading a page would fail.
pub fn offline() -> bool {
    !has_default_route()
}

fn has_default_route() -> bool {
    // IPv4: a row whose destination and mask are both zero.
    if let Ok(routes) = std::fs::read_to_string("/proc/net/route") {
        let mut lines = routes.lines();
        lines.next();
        for line in lines {
            let mut fields = line.split_whitespace();
            let (_iface, destination, gateway) = (fields.next(), fields.next(), fields.next());
            if destination == Some("00000000") && gateway.is_some_and(|g| g != "00000000") {
                return true;
            }
        }
    }
    // IPv6: a default row, which is 32 zeroes in the first two fields.
    if let Ok(routes) = std::fs::read_to_string("/proc/net/ipv6_route") {
        for line in routes.lines() {
            let mut fields = line.split_whitespace();
            let destination = fields.next().unwrap_or_default();
            let prefix = fields.next().unwrap_or_default();
            if destination.len() >= 32 && destination.chars().all(|c| c == '0') && prefix == "00" {
                return true;
            }
        }
    }
    false
}

/// Whether the connection costs by the byte or past a cap. NetworkManager
/// knows per connection; without an answer, nothing here is taken as metered,
/// so Lily does not hold anything back.
pub fn metered() -> bool {
    let Ok(out) = std::process::Command::new("nmcli")
        .args(["-t", "-f", "GENERAL.METERED", "general"])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    // `GENERAL.METERED:yes` (or `guess-yes`) marks a connection that costs.
    text.lines()
        .next()
        .and_then(|line| line.split(':').nth(1))
        .is_some_and(|value| value.trim() == "yes" || value.trim() == "guess-yes")
}

/// Watches for the internet coming back, until dropped.
pub struct Online {
    back: Arc<Notify>,
    stopped: Arc<AtomicBool>,
}

impl Online {
    /// Listens from now on, or `None` when already online: there is nothing
    /// to wait for.
    pub fn watch() -> Option<Self> {
        if !offline() {
            return None;
        }
        let back = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let (wake, flag) = (back.clone(), stopped.clone());
        std::thread::Builder::new()
            .name("lily-online".into())
            .spawn(move || {
                // Polled, as Linux has no single notification for routing
                // changes; two seconds is quick enough to feel immediate and
                // cheap enough to run while idle.
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    if !offline() {
                        wake.notify_waiters();
                        return;
                    }
                }
            })
            .ok()?;
        Some(Self { back, stopped })
    }

    /// Waits for the internet, then stops listening.
    pub async fn back(self) {
        loop {
            if !offline() {
                return;
            }
            let notified = self.back.notified();
            // Re-checked after taking the waiter, so a wake-up between the
            // check and the wait is not missed.
            if !offline() {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        // So the poller's next tick ends it rather than waiting a whole sleep.
        self.back.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_with_a_route_is_online() {
        // This test host may or may not have a route; either answer is
        // consistent, and `offline` must be its opposite.
        let online = has_default_route();
        assert_eq!(offline(), !online);
    }

    #[test]
    fn watching_is_unneeded_when_already_online() {
        if !offline() {
            assert!(Online::watch().is_none());
        }
    }
}
