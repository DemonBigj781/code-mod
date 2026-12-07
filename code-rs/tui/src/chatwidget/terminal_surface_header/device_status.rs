use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
static SAMPLE: Mutex<Option<(Instant, DeviceStatus)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::chatwidget) struct DeviceStatus {
    wifi: Option<bool>,
    battery: Option<Battery>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Battery {
    percent: u8,
    charging: bool,
}

fn read(path: PathBuf) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn entries(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
}

fn read_device(power_supply: &Path, net: &Path) -> DeviceStatus {
    let mut batteries: Vec<PathBuf> = entries(power_supply)
        .filter(|path| read(path.join("type")).as_deref() == Some("Battery"))
        .filter(|path| read(path.join("scope")).as_deref() != Some("Device"))
        .collect();
    batteries.sort();
    let battery = batteries.into_iter().find_map(|path| {
        let percent = read(path.join("capacity"))?.parse::<u8>().ok()?;
        if percent > 100 {
            return None;
        }
        Some(Battery {
            percent,
            charging: read(path.join("status")).as_deref() == Some("Charging"),
        })
    });

    let mut wifi = None;
    for interface in entries(net)
        .filter(|path| path.join("wireless").is_dir() || path.join("phy80211").exists())
    {
        let connected = match read(interface.join("carrier")).as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => read(interface.join("operstate")).as_deref() == Some("up"),
        };
        wifi = Some(wifi.unwrap_or(false) || connected);
    }
    DeviceStatus { wifi, battery }
}

pub(in crate::chatwidget) fn sample() -> (DeviceStatus, Option<Duration>) {
    let mut cached = SAMPLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if let Some((until, status)) = *cached
        && now < until
    {
        return (status, None);
    }
    let status = read_device(
        Path::new("/sys/class/power_supply"),
        Path::new("/sys/class/net"),
    );
    *cached = Some((now + POLL_INTERVAL, status));
    (status, Some(POLL_INTERVAL))
}

impl DeviceStatus {
    pub(in crate::chatwidget) fn label(self, clock: &str, width: usize) -> Option<String> {
        let battery = self.battery.map(|battery| {
            if battery.charging {
                format!("BAT {}%+", battery.percent)
            } else {
                format!("BAT {}%", battery.percent)
            }
        });
        let wifi = self.wifi.map(|connected| if connected { "Wi-Fi" } else { "No Wi-Fi" });
        let parts = [wifi, battery.as_deref(), Some(clock)];
        // Preserve the clock when space runs out; the strip never takes a second row.
        (0..parts.len())
            .map(|start| parts[start..].iter().flatten().copied().collect::<Vec<_>>().join(" | "))
            .find(|text| text.len() <= width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_right_strip_keeps_clock_and_omits_unavailable_metrics() {
        let device = DeviceStatus { wifi: Some(true), battery: Some(Battery { percent: 88, charging: true }) };
        assert_eq!(device.label("4:30 PM", 34).as_deref(), Some("Wi-Fi | BAT 88%+ | 4:30 PM"));
        assert_eq!(device.label("4:30 PM", 18).as_deref(), Some("BAT 88%+ | 4:30 PM"));
        assert_eq!(device.label("4:30 PM", 10).as_deref(), Some("4:30 PM"));
        assert_eq!(device.label("4:30 PM", 6), None);
        assert_eq!(DeviceStatus::default().label("4:30 PM", 80).as_deref(), Some("4:30 PM"));
    }

    #[test]
    fn reads_system_battery_and_wireless_association_without_shelling_out() {
        let root = std::env::temp_dir().join(format!(
            "code-device-status-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let power = root.join("power");
        let net = root.join("net");
        fs::create_dir_all(power.join("BAT1")).unwrap();
        fs::create_dir_all(power.join("AA-mouse")).unwrap();
        fs::create_dir_all(net.join("wlan0/wireless")).unwrap();
        fs::create_dir_all(net.join("eth0")).unwrap();
        for (rel, value) in [
            ("power/BAT1/type", "Battery\n"), ("power/BAT1/capacity", "88\n"),
            ("power/BAT1/status", "Charging\n"), ("power/AA-mouse/type", "Battery\n"),
            ("power/AA-mouse/scope", "Device\n"), ("power/AA-mouse/capacity", "99\n"),
            ("net/wlan0/carrier", "0\n"), ("net/eth0/carrier", "1\n"),
        ] {
            fs::write(root.join(rel), value).unwrap();
        }
        let disconnected = read_device(&power, &net);
        assert_eq!(disconnected.wifi, Some(false));
        assert_eq!(disconnected.battery, Some(Battery { percent: 88, charging: true }));
        fs::write(net.join("wlan0/carrier"), "1\n").unwrap();
        assert_eq!(read_device(&power, &net).wifi, Some(true));
        fs::remove_dir_all(root).unwrap();
    }
}
