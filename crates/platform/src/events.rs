//! Noticing that the computer woke from sleep or that the network changed,
//! by comparing snapshots: call [`SystemWatch::check`] now and then (the
//! engine does it once a minute).
//!
//! - **Wake:** the monotonic clock stops while the computer sleeps (macOS,
//!   Linux), the wall clock doesn't. When the wall clock moved much further
//!   than the monotonic one since the last check, the computer slept. Setting
//!   the clock forward looks the same, which costs one extra full sync.
//! - **Network:** the set of the computer's IP addresses (loopback left
//!   out) changed: another Wi-Fi, a VPN, a cable plugged in.
//!
//! Native notifications (NSWorkspace and NWPathMonitor on macOS, the power
//! and network events of Windows, logind and NetworkManager on Linux) would
//! be quicker and need no timer. They can replace this later behind the same
//! API.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime};

/// Something that happened to the computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemEvent {
    /// The computer woke up after sleeping about this long (or the clock was
    /// set forward).
    Woke {
        /// How long it slept.
        slept: Duration,
    },
    /// The IP addresses changed.
    NetworkChanged,
}

/// A gap between the clocks larger than this counts as sleep.
const SLEEP_THRESHOLD: Duration = Duration::from_secs(30);

/// Remembers the clocks and addresses from the last check.
#[derive(Debug)]
pub struct SystemWatch {
    wall: SystemTime,
    mono: Instant,
    addrs: BTreeSet<IpAddr>,
}

impl Default for SystemWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemWatch {
    /// Start watching from now.
    pub fn new() -> Self {
        Self {
            wall: SystemTime::now(),
            mono: Instant::now(),
            addrs: addresses(),
        }
    }

    /// What happened since the last check.
    pub fn check(&mut self) -> Vec<SystemEvent> {
        let (wall, mono) = (SystemTime::now(), Instant::now());
        let mut events = Vec::new();
        let wall_passed = wall.duration_since(self.wall).unwrap_or_default();
        let mono_passed = mono.duration_since(self.mono);
        let slept = wall_passed.saturating_sub(mono_passed);
        if slept > SLEEP_THRESHOLD {
            events.push(SystemEvent::Woke { slept });
        }
        self.wall = wall;
        self.mono = mono;
        let addrs = addresses();
        if addrs != self.addrs {
            self.addrs = addrs;
            events.push(SystemEvent::NetworkChanged);
        }
        events
    }

    /// For tests: pretend the last check was `ago` earlier on the wall clock
    /// only, as if the computer had slept that long.
    #[doc(hidden)]
    pub fn pretend_slept(&mut self, ago: Duration) {
        self.wall -= ago;
    }
}

/// The computer's IP addresses, loopback left out. Empty if they can't be
/// read.
fn addresses() -> BTreeSet<IpAddr> {
    if_addrs::get_if_addrs()
        .map(|list| {
            list.into_iter()
                .filter(|i| !i.is_loopback())
                .map(|i| i.ip())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_happens_between_quick_checks() {
        let mut w = SystemWatch::new();
        // Addresses can genuinely change while the test runs; sleep can't.
        assert!(
            !w.check()
                .iter()
                .any(|e| matches!(e, SystemEvent::Woke { .. }))
        );
    }

    #[test]
    fn a_wall_clock_jump_is_a_wake() {
        let mut w = SystemWatch::new();
        w.pretend_slept(Duration::from_secs(600));
        let events = w.check();
        let slept = events.iter().find_map(|e| match e {
            SystemEvent::Woke { slept } => Some(*slept),
            SystemEvent::NetworkChanged => None,
        });
        assert!(
            slept.is_some_and(|s| s >= Duration::from_secs(599)),
            "{events:?}"
        );
        // Reported once.
        assert!(
            !w.check()
                .iter()
                .any(|e| matches!(e, SystemEvent::Woke { .. }))
        );
    }
}
