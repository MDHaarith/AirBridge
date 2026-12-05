//! Direct link: a Wi-Fi network this computer hosts on a second interface, so
//! a phone can pair and share by QR without both being on the same Wi-Fi and
//! without this computer leaving its own Wi-Fi.
//!
//! Hosting next to a Wi-Fi connection needs a card that allows a client and an
//! access point at once; most do, on the channel they are already using.

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tokio::process::Command;

const IFACE: &str = "airbridge0";
const PROFILE: &str = "AirBridge Direct Link";

/// Creates the second interface and lets phones reach AirBridge through the
/// firewall zone NetworkManager gives shared networks. Arguments only, never
/// interpolated: $1 parent, $2 MAC, $3 new interface, then ports.
const SETUP: &str = r#"set -e
parent="$1"; mac="$2"; iface="$3"; shift 3
phy() { cat "/sys/class/net/$1/phy80211/name" 2>/dev/null; }
# Left on another adapter by an earlier run.
if [ -e "/sys/class/net/$iface" ] && [ "$(phy "$iface")" != "$(phy "$parent")" ]; then iw dev "$iface" del; fi
[ -e "/sys/class/net/$iface" ] || iw dev "$parent" interface add "$iface" type __ap addr "$mac"
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  for port in "$@"; do
    firewall-cmd --zone=nm-shared --add-port="$port" >/dev/null
    firewall-cmd --permanent --zone=nm-shared --add-port="$port" >/dev/null
  done
fi"#;

#[derive(Debug, Clone)]
pub struct Link {
    pub ssid: String,
    pub password: String,
    pub ip: Ipv4Addr,
}

/// Starts the network; `ports` are the TCP ports phones must reach.
pub async fn start(ports: &[u16]) -> Result<Link> {
    if !cfg!(target_os = "linux") {
        bail!("Direct link is only available on Linux");
    }
    for tool in ["nmcli", "iw", "pkexec"] {
        if !tool_exists(tool) {
            bail!("Direct link needs `{tool}`. Install it, then try again.");
        }
    }
    let devices = wifi_devices().await?;
    let (parent, spare) =
        choose_parent(&devices).ok_or_else(|| anyhow!("No Wi-Fi adapter found"))?;
    let freq = if spare {
        // Its own radio: free to host on 5 GHz. Keep NetworkManager from
        // joining a network on it, which would pull it to that channel (until reboot).
        let _ = nmcli(&["device", "set", &parent, "autoconnect", "no"]).await;
        None
    } else {
        current_freq(&parent).await
    };
    let (band, channel) = pick_channel(freq)?;

    let existing = phy(IFACE);
    if existing.is_none() || existing != phy(&parent) {
        let mut command = Command::new("pkexec");
        command
            .args(["/bin/sh", "-c", SETUP, "sh", &parent, &random_mac(), IFACE])
            .args(
                ports
                    .iter()
                    .flat_map(|p| [format!("{p}/tcp"), format!("{p}/udp")]),
            );
        let status = command
            .status()
            .await
            .context("Could not ask for admin rights")?;
        match status.code() {
            Some(0) => {}
            Some(126 | 127) => bail!("Direct link needs your admin password once"),
            _ => bail!("Could not create a second Wi-Fi interface. This adapter may not support hosting while connected."),
        }
    }

    // NetworkManager notices the new interface a moment later.
    let mut managed = false;
    for _ in 0..20 {
        if nmcli(&["device", "set", IFACE, "managed", "yes"])
            .await
            .is_ok()
        {
            managed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !managed {
        bail!("NetworkManager did not pick up the new Wi-Fi interface");
    }

    let ssid = format!("DIRECT-{}-AirBridge", random_alnum(2));
    let password = random_alnum(24);
    let _ = nmcli(&["connection", "delete", PROFILE]).await;
    // psk-flags 2: NetworkManager never saves the password; it comes from the file below.
    nmcli(&[
        "connection",
        "add",
        "type",
        "wifi",
        "ifname",
        IFACE,
        "con-name",
        PROFILE,
        "autoconnect",
        "no",
        "ssid",
        &ssid,
        "802-11-wireless.mode",
        "ap",
        "802-11-wireless.band",
        band,
        "802-11-wireless.channel",
        &channel.to_string(),
        "wifi-sec.key-mgmt",
        "wpa-psk",
        "wifi-sec.proto",
        "rsn",
        "wifi-sec.pairwise",
        "ccmp",
        "wifi-sec.group",
        "ccmp",
        "wifi-sec.psk-flags",
        "2",
        "ipv4.method",
        "shared",
        "ipv6.method",
        "disabled",
    ])
    .await?;

    let secrets = secrets_file(&password)?;
    let up = nmcli(&[
        "--wait",
        "30",
        "connection",
        "up",
        PROFILE,
        "passwd-file",
        &secrets.to_string_lossy(),
    ])
    .await;
    let _ = std::fs::remove_file(&secrets);
    if let Err(e) = up {
        stop().await;
        let hint = match freq {
            Some(f) => format!(" (your Wi-Fi uses {f} MHz; hosting must share that channel)"),
            None => String::new(),
        };
        bail!("Could not start the network{hint}: {e}");
    }

    let ip = interface_ip().ok_or_else(|| anyhow!("The network started without an address"))?;
    Ok(Link { ssid, password, ip })
}

/// Takes the network down; the interface stays until reboot so the next start
/// needs no password, but NetworkManager stops using it.
pub async fn stop() {
    let _ = nmcli(&["connection", "down", PROFILE]).await;
    let _ = nmcli(&["connection", "delete", PROFILE]).await;
    let _ = nmcli(&["device", "set", IFACE, "managed", "no"]).await;
}

/// Band and channel to host on. On a radio that is also connected, it must be
/// the channel the Wi-Fi already uses: a card is on one channel at a time.
fn pick_channel(freq: Option<u32>) -> Result<(&'static str, u32)> {
    // Channel 36 needs no radar detection anywhere and is the fastest common choice.
    let Some(freq) = freq else {
        return Ok(("a", 36));
    };
    match freq {
        2484 => Ok(("bg", 14)),
        2412..=2472 => Ok(("bg", (freq - 2407) / 5)),
        // shortcut: the common radar-detection range; a few countries differ.
        5250..=5730 => bail!(
            "Your Wi-Fi uses 5 GHz channel {}, a radar channel this adapter can't host on. Plug in a second (USB) Wi-Fi adapter to host on 5 GHz, or connect to a network on channel 36–48 or 149–165.",
            (freq - 5000) / 5
        ),
        5150..=5895 => Ok(("a", (freq - 5000) / 5)),
        _ => bail!("Your Wi-Fi uses {freq} MHz, where this computer can't host a network"),
    }
}

/// Wi-Fi adapters as (name, connected, radio).
async fn wifi_devices() -> Result<Vec<(String, bool, Option<String>)>> {
    let out = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "device"]).await?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(':');
            let (name, kind, state) = (parts.next()?, parts.next()?, parts.next()?);
            (kind == "wifi" && name != IFACE)
                .then(|| (name.to_string(), state.starts_with("connected"), phy(name)))
        })
        .collect())
}

/// The adapter to host on, and whether it is a spare radio that no Wi-Fi
/// connection uses (so it can pick any channel). Otherwise the connected one.
fn choose_parent(devices: &[(String, bool, Option<String>)]) -> Option<(String, bool)> {
    let busy: Vec<_> = devices.iter().filter(|d| d.1).map(|d| &d.2).collect();
    // A lone adapter that isn't connected hosts on 5 GHz anyway; it is not "spare".
    if let Some(spare) = devices
        .iter()
        .find(|d| !busy.is_empty() && !d.1 && d.2.is_some() && !busy.contains(&&d.2))
    {
        return Some((spare.0.clone(), true));
    }
    devices
        .iter()
        .find(|d| d.1)
        .or(devices.first())
        .map(|d| (d.0.clone(), false))
}

/// The radio (phy) behind a network interface.
fn phy(iface: &str) -> Option<String> {
    let path = Path::new("/sys/class/net")
        .join(iface)
        .join("phy80211/name");
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

async fn current_freq(device: &str) -> Option<u32> {
    let out = Command::new("iw")
        .args(["dev", device, "link"])
        .output()
        .await
        .ok()?;
    parse_freq(&String::from_utf8_lossy(&out.stdout))
}

fn parse_freq(link: &str) -> Option<u32> {
    let value = link.lines().find_map(|l| l.trim().strip_prefix("freq:"))?;
    value.trim().parse::<f32>().ok().map(|f| f as u32)
}

fn interface_ip() -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if i.name == IFACE => Some(v4.ip),
            _ => None,
        })
}

async fn nmcli(args: &[&str]) -> Result<String> {
    let out = Command::new("nmcli")
        .args(args)
        .output()
        .await
        .context("nmcli failed to run")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.trim().trim_start_matches("Error: "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn tool_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
        || Path::new("/usr/sbin").join(name).is_file()
}

/// Owner-only file for `nmcli … passwd-file`, so the password is never on a command line.
fn secrets_file(password: &str) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("airbridge-link-{}", random_alnum(12)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path)?;
    writeln!(file, "802-11-wireless-security.psk:{password}")?;
    Ok(path)
}

fn random_alnum(len: usize) -> String {
    use rand::distributions::{Alphanumeric, DistString};
    Alphanumeric.sample_string(&mut rand::thread_rng(), len)
}

/// Locally administered, unicast: never clashes with a real adapter's address.
fn random_mac() -> String {
    let mut bytes: [u8; 6] = rand::random();
    bytes[0] = (bytes[0] & 0xfc) | 0x02;
    bytes.map(|b| format!("{b:02x}")).join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_on_the_wifi_channel() {
        assert_eq!(pick_channel(None).unwrap(), ("a", 36));
        assert_eq!(pick_channel(Some(2437)).unwrap(), ("bg", 6));
        assert_eq!(pick_channel(Some(2484)).unwrap(), ("bg", 14));
        assert_eq!(pick_channel(Some(5180)).unwrap(), ("a", 36));
        assert_eq!(pick_channel(Some(5745)).unwrap(), ("a", 149));
        assert!(pick_channel(Some(5320))
            .unwrap_err()
            .to_string()
            .contains("channel 64"));
        assert!(pick_channel(Some(5500)).is_err());
        assert!(pick_channel(Some(5975)).is_err());
    }

    #[test]
    fn prefers_a_spare_radio() {
        let d =
            |name: &str, connected, phy: &str| (name.to_string(), connected, Some(phy.to_string()));
        let builtin = d("wlo1", true, "phy0");
        // A USB adapter hosts on its own radio; the built-in card keeps its Wi-Fi.
        assert_eq!(
            choose_parent(&[builtin.clone(), d("wlp0s20u1", false, "phy1")]),
            Some(("wlp0s20u1".into(), true))
        );
        assert_eq!(
            choose_parent(std::slice::from_ref(&builtin)),
            Some(("wlo1".into(), false))
        );
        // Same radio is not spare.
        assert_eq!(
            choose_parent(&[builtin, d("wlo2", false, "phy0")]),
            Some(("wlo1".into(), false))
        );
        // Nothing connected: the lone card, not treated as spare.
        assert_eq!(
            choose_parent(&[d("wlo1", false, "phy0")]),
            Some(("wlo1".into(), false))
        );
        assert_eq!(choose_parent(&[]), None);
    }

    #[test]
    fn reads_the_frequency() {
        let link = "Connected to aa:bb:cc:dd:ee:ff (on wlo1)\n\tSSID: Home\n\tfreq: 5320.0\n\tsignal: -50 dBm\n";
        assert_eq!(parse_freq(link), Some(5320));
        assert_eq!(parse_freq("\tfreq: 2437\n"), Some(2437));
        assert_eq!(parse_freq("Not connected.\n"), None);
    }

    #[test]
    fn mac_is_local_unicast() {
        let mac = random_mac();
        let first = u8::from_str_radix(&mac[..2], 16).unwrap();
        assert_eq!(first & 0x03, 0x02);
        assert_eq!(mac.len(), 17);
    }
}
