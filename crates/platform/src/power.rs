//! The power source: on battery, how full, and whether the user asked the
//! computer to save energy. The engine holds syncing back while the battery
//! is low (docs/PLAN.md §3.5).
//!
//! - **macOS:** `pmset -g batt` (source and charge) and `pmset -g` (Low
//!   Power Mode). Two quick processes; the engine asks once a minute.
//! - **Linux:** `/sys/class/power_supply`: batteries and mains adapters.
//! - **Windows:** not read yet ([`read`] says nothing, so nothing is held).
//!
//! Metered networks aren't detected yet: that needs NWPathMonitor on macOS,
//! the network cost API on Windows and NetworkManager on Linux.

/// What [`read`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Power {
    /// Running on battery (no charger connected).
    pub on_battery: bool,
    /// The battery's charge in percent, if there is a battery.
    pub percent: Option<u8>,
    /// macOS Low Power Mode is on.
    pub low_power_mode: bool,
}

impl Power {
    /// Why syncing should wait, if it should: Low Power Mode, or on battery
    /// at `low` percent or less.
    pub fn hold_reason(&self, low: u8) -> Option<&'static str> {
        if self.low_power_mode {
            return Some("Low Power Mode is on");
        }
        (self.on_battery && self.percent.is_some_and(|p| p <= low)).then_some("the battery is low")
    }
}

/// The power source now. `None` if it can't be read (or on a system where
/// it isn't read yet).
pub fn read() -> Option<Power> {
    #[cfg(target_os = "macos")]
    {
        read_macos()
    }
    #[cfg(target_os = "linux")]
    {
        read_linux(std::path::Path::new("/sys/class/power_supply"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn read_macos() -> Option<Power> {
    let run = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("/usr/bin/pmset")
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let mut power = parse_pmset_batt(&run(&["-g", "batt"])?);
    power.low_power_mode = run(&["-g"]).is_some_and(|s| parse_low_power_mode(&s));
    Some(power)
}

/// `pmset -g batt`:
///
/// (`<TAB>` is a tab.)
///
/// ```text
/// Now drawing from 'Battery Power'
///  -InternalBattery-0 (id=23527523)<TAB>49%; discharging; 3:04 remaining present: true
/// ```
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pmset_batt(out: &str) -> Power {
    let on_battery = out
        .lines()
        .next()
        .is_some_and(|l| l.contains("'Battery Power'"));
    let percent = out.lines().find_map(|l| {
        let (before, _) = l.split_once('%')?;
        let digits: String = before
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        digits.parse().ok()
    });
    Power {
        on_battery,
        percent,
        low_power_mode: false,
    }
}

/// `pmset -g` has a line ` lowpowermode         1` when it's on.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_low_power_mode(out: &str) -> bool {
    out.lines().any(|l| {
        let mut words = l.split_whitespace();
        words.next() == Some("lowpowermode") && words.next() == Some("1")
    })
}

/// Batteries (`type` "Battery", with `status` and `capacity`) and mains
/// adapters (`type` "Mains", with `online`). On battery when no adapter is
/// online and a battery is discharging. Batteries of a mouse, keyboard or
/// headset (`scope` "Device") don't power the computer and are left out.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_linux(dir: &std::path::Path) -> Option<Power> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
    let mut mains_online = false;
    let mut discharging = false;
    let mut percent: Option<u8> = None;
    let mut any = false;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        match read(p.join("type")).as_deref() {
            Some("Mains") => {
                any = true;
                mains_online |= read(p.join("online")).as_deref() == Some("1");
            }
            Some("Battery") if read(p.join("scope")).as_deref() != Some("Device") => {
                any = true;
                discharging |= read(p.join("status")).as_deref() == Some("Discharging");
                if let Some(c) = read(p.join("capacity")).and_then(|c| c.parse::<u8>().ok()) {
                    // With two batteries, the emptier one.
                    percent = Some(percent.map_or(c, |p| p.min(c)));
                }
            }
            _ => {}
        }
    }
    any.then_some(Power {
        on_battery: discharging && !mains_online,
        percent,
        low_power_mode: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_output() {
        let batt = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=23527523)\t49%; discharging; 3:04 remaining present: true\n";
        assert_eq!(
            parse_pmset_batt(batt),
            Power {
                on_battery: true,
                percent: Some(49),
                low_power_mode: false
            }
        );
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; 0:00 remaining present: true\n";
        assert_eq!(
            parse_pmset_batt(ac),
            Power {
                on_battery: false,
                percent: Some(100),
                low_power_mode: false
            }
        );
        // A desktop Mac: no battery line.
        assert_eq!(
            parse_pmset_batt("Now drawing from 'AC Power'\n").percent,
            None
        );

        assert!(parse_low_power_mode(
            "Currently in use:\n lowpowermode         1\n"
        ));
        assert!(!parse_low_power_mode(" lowpowermode         0\n"));
        assert!(!parse_low_power_mode("Currently in use:\n"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pmset_is_read() {
        let p = read().expect("pmset answers on every Mac");
        assert!(p.percent.is_none_or(|p| p <= 100), "{p:?}");
    }

    #[test]
    fn when_to_hold() {
        let p = |on_battery, percent, low_power_mode| Power {
            on_battery,
            percent,
            low_power_mode,
        };
        assert_eq!(
            p(true, Some(15), false).hold_reason(20),
            Some("the battery is low")
        );
        assert_eq!(
            p(true, Some(20), false).hold_reason(20),
            Some("the battery is low")
        );
        assert_eq!(p(true, Some(21), false).hold_reason(20), None);
        assert_eq!(p(false, Some(5), false).hold_reason(20), None, "charging");
        assert_eq!(p(true, None, false).hold_reason(20), None);
        assert_eq!(
            p(false, Some(90), true).hold_reason(20),
            Some("Low Power Mode is on")
        );
    }

    #[test]
    fn linux_power_supply() {
        let dir = tempfile::tempdir().unwrap();
        let supply = |name: &str, files: &[(&str, &str)]| {
            let d = dir.path().join(name);
            std::fs::create_dir(&d).unwrap();
            for (f, v) in files {
                std::fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
        };
        supply("AC", &[("type", "Mains"), ("online", "0")]);
        supply(
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "12"),
            ],
        );
        assert_eq!(
            read_linux(dir.path()),
            Some(Power {
                on_battery: true,
                percent: Some(12),
                low_power_mode: false
            })
        );
        std::fs::write(dir.path().join("AC/online"), "1\n").unwrap();
        assert!(!read_linux(dir.path()).unwrap().on_battery);

        // A desktop: no battery, no adapter listed.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(read_linux(empty.path()), None);
    }

    #[test]
    fn linux_peripheral_batteries_dont_count() {
        let dir = tempfile::tempdir().unwrap();
        let supply = |name: &str, files: &[(&str, &str)]| {
            let d = dir.path().join(name);
            std::fs::create_dir(&d).unwrap();
            for (f, v) in files {
                std::fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
        };
        // A desktop with a wireless mouse running low.
        let mouse = [
            ("type", "Battery"),
            ("scope", "Device"),
            ("status", "Discharging"),
            ("capacity", "10"),
        ];
        supply("hidpp_battery_0", &mouse);
        assert_eq!(read_linux(dir.path()), None);

        // A laptop on a full battery: the mouse doesn't lower the charge.
        supply(
            "BAT0",
            &[
                ("type", "Battery"),
                ("scope", "System"),
                ("status", "Discharging"),
                ("capacity", "80"),
            ],
        );
        assert_eq!(
            read_linux(dir.path()),
            Some(Power {
                on_battery: true,
                percent: Some(80),
                low_power_mode: false
            })
        );
    }
}
