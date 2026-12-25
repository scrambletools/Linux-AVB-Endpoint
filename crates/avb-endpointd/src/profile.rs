//! The units the daemon runs on the interface, through systemd: gptpd's,
//! `gptpd@<interface>`, which keeps gPTP and decides between it and the
//! AVB Lite PTP profile (profile 2.2), started where no gptpd answers, so
//! installing the daemon and gptpd is all the network's time takes; and
//! two of the daemon's own, which a polkit rule lets the people at the
//! computer start. `avb-link@<interface>` keeps Energy-Efficient Ethernet
//! and PAUSE off the link, as the profile asks (6); the daemon runs it
//! again should they come back. `avb-link-reset@<interface>` takes the
//! interface down and up for a driver that keeps its time stamps on
//! received PTP frames. Where they are not installed, triib's and plaa's
//! units of the same kind stand in.

use std::io;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// How often the units and the link's power are looked at.
const POLL: Duration = Duration::from_secs(2);
/// How often the link is, so a stream stops before it comes up again.
const LINK_POLL: Duration = Duration::from_millis(100);

/// gptpd's unit on `interface`.
pub fn gptpd_unit(interface: &str) -> String {
    format!("gptpd@{interface}.service")
}

/// What the interface's link and gptpd's unit are doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// The link is up; `None` when the system does not say.
    pub carrier: Option<bool>,
    /// How often it went up or down, where the system says.
    pub changes: Option<u64>,
    /// gptpd's unit runs on the interface.
    pub gptpd: bool,
    /// What the interface does about EEE and PAUSE, where the system says.
    pub power: Option<avb_net::LinkPower>,
}

/// Whether `interface` names a unit as it is: what Linux allows in an
/// interface name, less what a unit name would need escaped.
pub use crate::unit::nameable;

fn active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether gptpd's unit runs on `interface`.
pub fn gptpd_running(interface: &str) -> bool {
    nameable(interface) && active(&gptpd_unit(interface))
}

/// Whether gptpd is installed where systemd looks for a unit's program.
pub fn gptpd_installed() -> bool {
    ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin"]
        .iter()
        .any(|folder| std::path::Path::new(folder).join("gptpd").exists())
}

/// Whether a ptp4l process names `interface` on its command line, as one
/// run by hand or by another unit does, which gptpd will not start
/// beside.
pub fn ptp4l_on(interface: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        std::fs::read(entry.path().join("cmdline"))
            .is_ok_and(|line| runs_ptp4l_on(&line, interface))
    })
}

/// Whether a process's command line, its arguments each ended by a zero,
/// runs ptp4l on `interface`.
fn runs_ptp4l_on(line: &[u8], interface: &str) -> bool {
    let args: Vec<&[u8]> = line.split(|&byte| byte == 0).collect();
    let program = args
        .first()
        .and_then(|program| program.rsplit(|&byte| byte == b'/').next());
    program == Some(b"ptp4l".as_slice())
        && args
            .windows(2)
            .any(|pair| pair[0] == b"-i" && pair[1] == interface.as_bytes())
}

/// Starts gptpd's unit on `interface`; gptpd locks to the network in a
/// few seconds.
pub fn start_gptpd(interface: &str) -> io::Result<()> {
    if !nameable(interface) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{interface} cannot name a unit"),
        ));
    }
    let output = Command::new("systemctl")
        .args(["start", "--no-block", "--no-ask-password"])
        .arg(gptpd_unit(interface))
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// The link units, the daemon's first, then those that ran the link
/// before it was its own: one that ran counts, and one installed stands
/// in for the daemon's where that is not.
const LINK_UNITS: [&str; 3] = ["avb-link", "triib-link", "plaa-link"];

/// The units taking an interface down and up again, as for the link
/// units; plaa has none.
const RESET_UNITS: [&str; 2] = ["avb-link-reset", "triib-link-reset"];

/// Whether systemd has `unit`'s file.
fn installed(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["show", "--property=LoadState", "--value", unit])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "loaded")
}

/// The first of `names` installed for `interface`, else the first.
fn first_installed(names: &[&str], interface: &str) -> String {
    names
        .iter()
        .map(|name| format!("{name}@{interface}.service"))
        .find(|unit| installed(unit))
        .unwrap_or_else(|| format!("{}@{interface}.service", names[0]))
}

/// Whether a link unit, the daemon's, triib's or plaa's, has run on
/// `interface` since it last started: running another would bounce a
/// link whose EEE was on.
pub fn link_ran(interface: &str) -> bool {
    nameable(interface)
        && LINK_UNITS
            .iter()
            .any(|name| active(&format!("{name}@{interface}.service")))
}

/// Runs the link unit for `interface` where it has not run: one transmit
/// queue for every CPU, which keeps a stream's frames in order, and EEE
/// and PAUSE off, the link renegotiating only where they change.
pub fn start_link(interface: &str) -> io::Result<()> {
    if !nameable(interface) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{interface} cannot name a unit"),
        ));
    }
    let output = Command::new("systemctl")
        .args(["start", "--no-block", "--no-ask-password"])
        .arg(link_unit(interface))
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// Runs the link unit for `interface` again, putting EEE and PAUSE off
/// once more; the link renegotiates.
pub fn apply_link(interface: &str) -> io::Result<()> {
    restart(interface, &link_unit(interface))
}

/// Takes `interface` down and up again through its unit, for a driver
/// that keeps its time stamps on received PTP frames until then; nothing
/// where no such unit is installed.
pub fn reset_link(interface: &str) -> io::Result<()> {
    let unit = reset_unit(interface);
    if nameable(interface) && !installed(&unit) {
        return Ok(());
    }
    restart(interface, &unit)
}

/// Runs `unit`, one of `interface`'s, again.
fn restart(interface: &str, unit: &str) -> io::Result<()> {
    if !nameable(interface) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{interface} cannot name a unit"),
        ));
    }
    let output = Command::new("systemctl")
        .args(["restart", "--no-block", "--no-ask-password"])
        .arg(unit)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// The unit keeping EEE and PAUSE off `interface`: the daemon's, or
/// triib's or plaa's where it is not installed.
pub fn link_unit(interface: &str) -> String {
    first_installed(&LINK_UNITS, interface)
}

/// The unit taking `interface` down and up again: the daemon's, or
/// triib's where it is not installed.
pub fn reset_unit(interface: &str) -> String {
    first_installed(&RESET_UNITS, interface)
}

/// Whether `interface` drops in hardware the frames of VLANs not
/// registered with it, as the I210 does, so CVU SRP, tagged in the media
/// VLAN, reaches a socket only with the interface promiscuous.
pub fn filters_vlans(interface: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        avb_net::interfaces::filters_vlans(interface).unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        false
    }
}

/// What `interface` does about EEE and PAUSE, where the system says.
pub fn power(interface: &str) -> Option<avb_net::LinkPower> {
    #[cfg(target_os = "linux")]
    {
        avb_net::interfaces::link_power(interface).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        None
    }
}

/// Whether `interface`'s link is up, where the system says.
pub fn carrier(interface: &str) -> Option<bool> {
    if !nameable(interface) {
        return None;
    }
    // An interface that is down itself answers with an error.
    let path = format!("/sys/class/net/{interface}/carrier");
    match std::fs::read_to_string(&path) {
        Ok(text) => match text.trim() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        },
        Err(_) => std::path::Path::new(&path).exists().then_some(false),
    }
}

/// How often `interface`'s link went up or down, where the system says.
fn carrier_changes(interface: &str) -> Option<u64> {
    if !nameable(interface) {
        return None;
    }
    let path = format!("/sys/class/net/{interface}/carrier_changes");
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Looks at the link ten times a second, and at the units and the link's
/// power every few seconds, and sends what changed, until `stop`.
pub fn watch<T: Send + 'static>(
    interface: String,
    stop: Arc<AtomicBool>,
    sender: Sender<T>,
    wrap: fn(Link) -> T,
) {
    let _ = std::thread::Builder::new()
        .name("link".into())
        .spawn(move || {
            let mut last: Option<Link> = None;
            let mut looked = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let slow = last.filter(|_| looked.elapsed() < POLL);
                if slow.is_none() {
                    looked = Instant::now();
                }
                let link = Link {
                    carrier: carrier(&interface),
                    changes: carrier_changes(&interface),
                    gptpd: slow.map_or_else(|| gptpd_running(&interface), |link| link.gptpd),
                    power: slow.map_or_else(|| power(&interface), |link| link.power),
                };
                if last != Some(link) {
                    if sender.send(wrap(link)).is_err() {
                        return;
                    }
                    last = Some(link);
                }
                std::thread::sleep(LINK_POLL);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ptp4l_on_the_interface_is_told_from_others() {
        let on = |line: &str| runs_ptp4l_on(line.replace(' ', "\0").as_bytes(), "enp2s0");
        assert!(on("ptp4l -f /etc/triib/ptp4l-gptp.cfg -i enp2s0"));
        assert!(on(
            "ptp4l -f /etc/triib/ptp4l-gptp.cfg -i enp2s0 --ptp_minor_version 0"
        ));
        assert!(on("/usr/sbin/ptp4l -i enp2s0 -m"));
        assert!(!on("ptp4l -i enp6s0"));
        assert!(!on("phc2sys -s enp2s0 -w"));
        assert!(!on("ptp4lx -i enp2s0"));
    }

    #[test]
    fn units_are_named_for_the_interface() {
        assert_eq!(gptpd_unit("enp2s0"), "gptpd@enp2s0.service");
        // Where none is installed, the daemon's own.
        assert_eq!(
            first_installed(&["avb-no-such", "triib-no-such"], "enp2s0"),
            "avb-no-such@enp2s0.service"
        );
        assert!(!installed("avb-no-such@enp2s0.service"));
        assert!(nameable("enp2s0.2"));
        assert!(!nameable("enp2s0 x"));
        assert!(!nameable("../x"));
        assert!(!nameable(""));
        assert!(!gptpd_running("no/such"));
    }
}
