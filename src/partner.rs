/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 *
 * The Type-C partner on the selected HPM: which machine it is, whether it is
 * still the same attach, and how to get one back when the port cannot attach.
 *
 * Everything here works on the one HPM it is given (its sysfs device, its
 * debugfs node, its registers); no other port is looked at.
 */

use crate::cd321x::BusDevice;
use crate::{Error, Result};
use log::{info, warn};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const TPS_REG_STATUS: u8 = 0x1a;
const TPS_STATUS_PLUG_PRESENT: u32 = 1 << 0;
const TPS_REG_TYPEC_STATE: u8 = 0x69;

pub(crate) const REPLUG_TRIES: u32 = 40;
const REPLUG_LOG_EVERY: u32 = 5;
/// How long a port gets to attach once the replug has let it go again.
const REPLUG_ATTACH_WAIT: Duration = Duration::from_millis(2500);
/// With the plug present, how long Linux gets to register the partner.
const REPLUG_PARTNER_WAIT: Duration = Duration::from_secs(3);
const REPLUG_POLL: Duration = Duration::from_millis(250);
/// The kernel locks the controller again at the end of a replug.  Stay away from
/// it until then, so that its LOCK does not end a session opened meanwhile.
const REPLUG_RELOCK_WAIT: Duration = Duration::from_millis(1500);
const IDENTITY_WAIT: Duration = Duration::from_secs(3);
const IDENTITY_POLL: Duration = Duration::from_millis(100);

/// The partner directory of the HPM, e.g. .../0-0c/typec/port0/port0-partner.
fn partner_dir(device: &Path) -> Option<PathBuf> {
    let ports = fs::read_dir(device.join("typec")).ok()?;
    ports.filter_map(|entry| entry.ok()).find_map(|port| {
        let children = fs::read_dir(port.path()).ok()?;
        children
            .filter_map(|entry| entry.ok())
            .find(|child| {
                child
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with("-partner"))
            })
            .map(|child| child.path())
    })
}

pub(crate) fn has_typec_partner(device: &Path) -> bool {
    partner_dir(device).is_some()
}

/// Identifies one registration of the partner: the kernel gives the partner of a
/// fresh attach a new sysfs directory, and with it a new inode number.
pub(crate) fn partner_generation(device: &Path) -> Option<u64> {
    Some(fs::metadata(partner_dir(device)?).ok()?.ino())
}

/// The partner's product VDO, e.g. 0x74223068.  `None` without a partner, and
/// until the partner has answered Discover Identity.
pub(crate) fn partner_product(device: &Path) -> Option<u32> {
    let product = fs::read_to_string(partner_dir(device)?.join("identity/product")).ok()?;
    parse_product(product.trim()).ok().filter(|&vdo| vdo != 0)
}

/// A product VDO as sysfs prints it, with or without the 0x.
pub(crate) fn parse_product(value: &str) -> Result<u32> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if digits.starts_with('+') {
        return Err(Error::InvalidArgument);
    }
    u32::from_str_radix(digits, 16).map_err(Error::Parse)
}

/// The partner's product VDO, waiting a moment for an identity that is still to come.
pub(crate) fn wait_for_product(device: &Path) -> Option<u32> {
    wait_for_product_with(device, &mut |wait| thread::sleep(wait))
}

fn wait_for_product_with(device: &Path, sleep: &mut dyn FnMut(Duration)) -> Option<u32> {
    let mut waited = Duration::ZERO;
    loop {
        let product = partner_product(device);
        if product.is_some() || !has_typec_partner(device) || waited >= IDENTITY_WAIT {
            return product;
        }
        sleep(IDENTITY_POLL);
        waited += IDENTITY_POLL;
    }
}

/// Refuse a partner that is not the expected machine, or cannot be told.
pub(crate) fn require_product(device: &Path, expected: u32) -> Result<()> {
    require_product_with(device, expected, &mut |wait| thread::sleep(wait))
}

fn require_product_with(
    device: &Path,
    expected: u32,
    sleep: &mut dyn FnMut(Duration),
) -> Result<()> {
    match wait_for_product_with(device, sleep) {
        Some(found) if found == expected => {
            info!("Type-C partner product {found:#010x} is the expected one");
            Ok(())
        }
        found => Err(Error::WrongPartner { expected, found }),
    }
}

/// The plug-present bit, or `None` if the status register cannot be read.
pub(crate) fn plug_present(bus: &mut dyn BusDevice) -> Option<bool> {
    let mut status = [0u8; 4];
    bus.read_block(TPS_REG_STATUS, &mut status).ok()?;
    Some(u32::from_le_bytes(status) & TPS_STATUS_PLUG_PRESENT != 0)
}

/*
 * 0x69 TypeC State, TI SLVUBH2B (TPS65987/8 host interface TRM), table 3-91:
 * CC pin used for PD, CC1 pin state, CC2 pin state, port state.
 */
fn cc_pin_state(state: u8) -> &'static str {
    match state {
        0 => "not connected",
        1 => "Ra",
        2 => "Rd (partner is a sink)",
        3 => "default USB Rp (partner is a source)",
        4 => "1.5 A Rp (partner is a source)",
        5 => "3.0 A Rp (partner is a source)",
        _ => "reserved",
    }
}

fn port_state(state: u8) -> &'static str {
    match state {
        0x00 => "Disabled",
        0x05 => "ErrorRecovery",
        0x24 => "Unattached.Accessory",
        0x2b => "AttachWait.Accessory",
        0x45 => "Try.SRC",
        0x4e => "TryWait.SNK",
        0x4f => "Try.SNK",
        0x50 => "TryWait.SRC",
        0x60 => "Attached.SRC",
        0x61 => "Attached.SNK",
        0x62 => "AudioAccessory",
        0x63 => "DebugAccessory",
        0x64 => "AttachWait.SRC",
        0x65 => "AttachWait.SNK",
        0x66 => "Unattached.SNK",
        0x67 => "Unattached.SRC",
        _ => "reserved",
    }
}

/// The Type-C state register in words, bytes printed in register order.
fn describe_typec_state(state: [u8; 4]) -> String {
    let [pd_pin, cc1, cc2, port] = state;
    let pd_pin = match pd_pin {
        0 => "none",
        1 => "CC1",
        2 => "CC2",
        _ => "reserved",
    };
    let hint = match (port, cc1.max(cc2)) {
        (0x65, 3..=5) => {
            "; the partner offers to be the source but there is no VBUS yet, so the attach \
             cannot complete: the machine at the other end is off, or hung with VBUS off"
        }
        (0x66 | 0x67, 0) => "; nothing on the CC pins: no cable, or the partner is unpowered",
        _ => "",
    };
    format!(
        "port state {port:#04x} {}, CC1 {}, CC2 {}, PD on {pd_pin}{hint}",
        port_state(port),
        cc_pin_state(cc1),
        cc_pin_state(cc2)
    )
}

/// One line about why the port has no partner.
pub(crate) fn describe_port(bus: &mut dyn BusDevice) -> String {
    let plug = match plug_present(bus) {
        Some(true) => "plug present",
        Some(false) => "no plug present",
        None => "plug status unreadable",
    };
    let mut state = [0u8; 4];
    match bus.read_block(TPS_REG_TYPEC_STATE, &mut state) {
        Ok(()) => {
            let hex: String = state.iter().map(|byte| format!("{byte:02x}")).collect();
            format!(
                "{plug}, Type-C state {TPS_REG_TYPEC_STATE:#04x} = {hex}: {}",
                describe_typec_state(state)
            )
        }
        Err(err) => format!("{plug}, Type-C state {TPS_REG_TYPEC_STATE:#04x} unreadable: {err:?}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Attach {
    None,
    /// The controller sees a plug; Linux has no partner (yet).
    Plug,
    Partner,
}

/// What the replug loop needs from a port; the real one is in main.rs.
pub(crate) trait ReplugPort {
    /// Disconnect the port for `seconds` and let it attach again.
    fn replug(&mut self, seconds: u8) -> io::Result<()>;
    fn attach(&mut self) -> Attach;
    fn sleep(&mut self, time: Duration) {
        thread::sleep(time);
    }
}

/// Replug the port until a partner attaches.
///
/// A hung machine can hold its CC pins as a source with VBUS off.  This port then
/// stays in AttachWait.SNK for good, and neither a driver rebind nor a controller
/// reset changes that.  Each replug runs the Type-C role toggling again, and some
/// time this port wins the source role.
///
/// Returns the number of replugs it took, or `None` if no partner attached.
pub(crate) fn replug_until_attached(name: &str, port: &mut dyn ReplugPort) -> Option<u32> {
    if port.attach() != Attach::None {
        return Some(0);
    }
    warn!("{name}: replugging the port until a partner attaches (up to {REPLUG_TRIES} tries)");
    for attempt in 1..=REPLUG_TRIES {
        let seconds = ((attempt - 1) % 3 + 1) as u8;
        if attempt % REPLUG_LOG_EVERY == 0 {
            info!("{name}: replug try {attempt}/{REPLUG_TRIES} ({seconds} s)");
        }
        match port.replug(seconds) {
            Ok(()) => {}
            /* One is queued already; it counts as this try */
            Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {}
            Err(err) => {
                warn!("{name}: the kernel refused the replug: {err}");
                return None;
            }
        }
        port.sleep(Duration::from_secs(seconds.into()));
        if wait_for_attach(port) != Attach::None {
            port.sleep(REPLUG_RELOCK_WAIT);
            if port.attach() != Attach::None {
                info!("{name}: attached after {attempt} replugs");
                return Some(attempt);
            }
        }
    }
    None
}

/// Wait for an attach; once there is a plug, for its partner as well.
fn wait_for_attach(port: &mut dyn ReplugPort) -> Attach {
    let mut left = REPLUG_ATTACH_WAIT;
    let mut plugged = false;
    loop {
        let attach = port.attach();
        match attach {
            Attach::Partner => return attach,
            Attach::Plug if !plugged => {
                plugged = true;
                left = REPLUG_PARTNER_WAIT;
            }
            _ => {}
        }
        if left.is_zero() {
            return attach;
        }
        port.sleep(REPLUG_POLL);
        left = left.saturating_sub(REPLUG_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Log {
        replugs: Vec<u8>,
        slept: Duration,
    }

    /// Attaches on the `attach_on`th replug, or for a moment on the `blip_on`th.
    struct MockPort {
        log: Rc<RefCell<Log>>,
        attach_on: usize,
        attach_as: Attach,
        blip_on: usize,
        busy_on: usize,
        blips_left: u32,
        error: Option<i32>,
    }

    fn mock_port(attach_on: usize) -> (MockPort, Rc<RefCell<Log>>) {
        let log = Rc::new(RefCell::new(Log::default()));
        let port = MockPort {
            log: log.clone(),
            attach_on,
            attach_as: Attach::Partner,
            blip_on: 0,
            busy_on: 0,
            blips_left: 2,
            error: None,
        };
        (port, log)
    }

    impl ReplugPort for MockPort {
        fn replug(&mut self, seconds: u8) -> io::Result<()> {
            if let Some(errno) = self.error {
                return Err(io::Error::from_raw_os_error(errno));
            }
            let mut log = self.log.borrow_mut();
            log.replugs.push(seconds);
            if log.replugs.len() == self.busy_on {
                return Err(io::Error::from_raw_os_error(16));
            }
            Ok(())
        }

        fn attach(&mut self) -> Attach {
            let replugs = self.log.borrow().replugs.len();
            if replugs == self.blip_on && self.blips_left > 0 && replugs > 0 {
                self.blips_left -= 1;
                return Attach::Plug;
            }
            if replugs >= self.attach_on {
                self.attach_as
            } else {
                Attach::None
            }
        }

        fn sleep(&mut self, time: Duration) {
            self.log.borrow_mut().slept += time;
        }
    }

    #[test]
    fn replugs_until_the_partner_attaches() {
        /* The J714s/J516s case: the 7th replug won the source role */
        let (mut port, log) = mock_port(7);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(7));
        assert_eq!(log.borrow().replugs, vec![1, 2, 3, 1, 2, 3, 1]);
    }

    #[test]
    fn accepts_a_plug_that_linux_has_no_partner_for() {
        let (mut port, log) = mock_port(2);
        port.attach_as = Attach::Plug;
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(2));
        assert_eq!(log.borrow().replugs, vec![1, 2]);
    }

    #[test]
    fn goes_on_after_a_plug_that_does_not_stay() {
        let (mut port, log) = mock_port(5);
        port.blip_on = 2;
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(5));
        assert_eq!(log.borrow().replugs, vec![1, 2, 3, 1, 2]);
    }

    #[test]
    fn counts_a_busy_replug_as_a_try() {
        let (mut port, log) = mock_port(3);
        port.busy_on = 1;
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(3));
        assert_eq!(log.borrow().replugs, vec![1, 2, 3]);
    }

    #[test]
    fn replugging_is_bounded() {
        let (mut port, log) = mock_port(usize::MAX);
        assert_eq!(replug_until_attached("2-0c", &mut port), None);
        let log = log.borrow();
        assert_eq!(log.replugs.len(), 40);
        assert!(log.replugs.iter().all(|s| (1..=3).contains(s)));
        assert!(log.slept < Duration::from_secs(240));
    }

    #[test]
    fn stops_when_the_kernel_refuses_a_replug() {
        let (mut port, log) = mock_port(1);
        port.error = Some(95); // EOPNOTSUPP
        assert_eq!(replug_until_attached("2-0c", &mut port), None);
        assert!(log.borrow().replugs.is_empty());
    }

    #[test]
    fn leaves_an_attached_port_alone() {
        let (mut port, log) = mock_port(0);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(0));
        assert!(log.borrow().replugs.is_empty());
    }

    fn add_partner(device: &Path, product: &str) -> PathBuf {
        let partner = device.join("typec/port3/port3-partner");
        fs::create_dir_all(partner.join("identity")).unwrap();
        fs::write(partner.join("identity/product"), product).unwrap();
        partner
    }

    #[test]
    fn reads_the_partner_of_the_selected_hpm_only() {
        let root = scratch("partner");
        let selected = root.join("2-0c");
        let other = root.join("0-0a");
        fs::create_dir_all(selected.join("typec/port3/port3-cable")).unwrap();
        add_partner(&other, "0x74223068\n");

        assert!(!has_typec_partner(&selected));
        assert_eq!(partner_product(&selected), None);
        assert_eq!(partner_generation(&selected), None);
        assert!(has_typec_partner(&other));
        assert_eq!(partner_product(&other), Some(0x74223068));

        let partner = add_partner(&selected, "0x73122087\n");
        assert_eq!(partner_product(&selected), Some(0x73122087));

        /* A fresh attach is a new directory; made first so that no inode is reused */
        let first = partner_generation(&selected).unwrap();
        let fresh = root.join("fresh");
        fs::create_dir_all(&fresh).unwrap();
        fs::remove_dir_all(&partner).unwrap();
        assert_eq!(partner_generation(&selected), None);
        fs::rename(&fresh, &partner).unwrap();
        assert!(partner_generation(&selected).is_some_and(|second| second != first));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_a_partner_that_is_not_the_expected_one() {
        let root = scratch("expect");
        let device = root.join("2-0c");
        fs::create_dir_all(device.join("typec/port3")).unwrap();
        let no_wait = &mut |_: Duration| panic!("nothing to wait for");

        assert!(matches!(
            require_product_with(&device, 0x74223068, no_wait),
            Err(Error::WrongPartner {
                expected: 0x74223068,
                found: None
            })
        ));

        add_partner(&device, "0x73122087\n");
        assert!(matches!(
            require_product_with(&device, 0x74223068, no_wait),
            Err(Error::WrongPartner {
                expected: 0x74223068,
                found: Some(0x73122087)
            })
        ));
        require_product_with(&device, 0x73122087, no_wait).unwrap();

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn waits_for_the_identity_and_refuses_without_one() {
        let root = scratch("identity");
        let device = root.join("2-0c");
        /* sysfs shows 0x0 until Discover Identity was answered */
        let partner = add_partner(&device, "0x0\n");

        let mut slept = Duration::ZERO;
        assert!(matches!(
            require_product_with(&device, 0x74223068, &mut |time| slept += time),
            Err(Error::WrongPartner { found: None, .. })
        ));
        assert_eq!(slept, IDENTITY_WAIT);

        let mut sleeps = 0;
        require_product_with(&device, 0x74223068, &mut |_| {
            sleeps += 1;
            if sleeps == 3 {
                fs::write(partner.join("identity/product"), "0x74223068\n").unwrap();
            }
        })
        .unwrap();
        assert_eq!(sleeps, 3);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_product_vdos() {
        assert_eq!(parse_product("0x74223068").unwrap(), 0x74223068);
        assert_eq!(parse_product("74223068").unwrap(), 0x74223068);
        for bad in ["", "0x", "mini", "0x742230680", "+74223068"] {
            assert!(parse_product(bad).is_err(), "{bad:?}");
        }
    }

    struct Registers {
        status: u32,
        typec_state: Option<[u8; 4]>,
    }

    impl BusDevice for Registers {
        fn write_block(&mut self, _reg: u8, _data: &[u8]) -> Result<()> {
            Err(Error::FeatureMissing)
        }

        fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
            match (reg, self.typec_state) {
                (TPS_REG_STATUS, _) => buf.copy_from_slice(&self.status.to_le_bytes()),
                (TPS_REG_TYPEC_STATE, Some(state)) => buf.copy_from_slice(&state),
                _ => return Err(Error::I2C),
            }
            Ok(())
        }
    }

    #[test]
    fn explains_the_cc_state() {
        /* A hung J516s holding 3 A Rp with VBUS off */
        let stuck = describe_port(&mut Registers {
            status: 0,
            typec_state: Some([0x00, 0x00, 0x05, 0x65]),
        });
        assert!(stuck.contains("no plug present"), "{stuck}");
        assert!(stuck.contains("0x69 = 00000565"), "{stuck}");
        assert!(stuck.contains("0x65 AttachWait.SNK"), "{stuck}");
        assert!(stuck.contains("CC2 3.0 A Rp"), "{stuck}");
        assert!(stuck.contains("no VBUS"), "{stuck}");

        /* The same port after the replug that won the source role */
        let attached = describe_port(&mut Registers {
            status: 1,
            typec_state: Some([0x02, 0x00, 0x02, 0x60]),
        });
        assert!(attached.starts_with("plug present"), "{attached}");
        assert!(attached.contains("0x60 Attached.SRC"), "{attached}");
        assert!(attached.contains("CC2 Rd"), "{attached}");
        assert!(attached.contains("PD on CC2"), "{attached}");
        assert!(!attached.contains("no VBUS"), "{attached}");

        let unreadable = describe_port(&mut Registers {
            status: 0,
            typec_state: None,
        });
        assert!(unreadable.contains("unreadable"), "{unreadable}");
    }
}
