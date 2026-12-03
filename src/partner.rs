/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 *
 * What is attached to the selected HPM: which machine it is, whether anything
 * may be sent to it, and how to get it back when the port cannot attach.
 */

use crate::cd321x::{BusDevice, TPS_REG_CMD1, TPS_REG_MODE};
use crate::run::Hpm;
use crate::{Error, Result, ms};
use log::{info, warn};
use std::cell::Cell;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

const TPS_REG_STATUS: u8 = 0x1a;
const TPS_STATUS_PLUG_PRESENT: u32 = 1 << 0;
const TPS_REG_RX_IDENTITY_SOP: u8 = 0x48;
const TPS_REG_TYPEC_STATE: u8 = 0x69;

/// How long an attached partner gets to answer Discover Identity.
const IDENTITY_WAIT: Duration = ms(3000, 100);
const IDENTITY_POLL: Duration = ms(100, 10);

/// A product VDO as sysfs prints it, with or without the 0x.
pub(crate) fn parse_product(value: &str) -> Option<u32> {
    let digits = value.strip_prefix("0x").unwrap_or(value);
    let hex = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit());
    hex.then(|| u32::from_str_radix(digits, 16).ok()).flatten()
}

/// The plug-present bit, or `None` if the status register cannot be read.
pub(crate) fn plug_present(bus: &mut dyn BusDevice) -> Option<bool> {
    let mut status = [0u8; 4];
    bus.read_block(TPS_REG_STATUS, &mut status).ok()?;
    Some(u32::from_le_bytes(status) & TPS_STATUS_PLUG_PRESENT != 0)
}

/// The product VDO in the controller's own copy of the partner's identity (a status byte,
/// then ID header, cert stat and product), `None` while it has none.
fn rx_product(bus: &mut dyn BusDevice) -> Result<Option<u32>> {
    let mut identity = [0u8; 25];
    bus.read_block(TPS_REG_RX_IDENTITY_SOP, &mut identity)?;
    let product = u32::from_le_bytes(identity[9..13].try_into().unwrap());
    Ok((product != 0).then_some(product))
}

/// Decides, before every single VDM, whether it may be sent.
pub(crate) struct Guard<'a> {
    pub(crate) hpm: &'a dyn Hpm,
    /// The only product anything is sent to.
    pub(crate) expected: Cell<Option<u32>>,
    /// Nothing is sent after this.
    pub(crate) deadline: Instant,
    /// A VDM has been submitted in this run.
    pub(crate) sent: Cell<bool>,
    /// This run has rebound or replugged the port, so a detach proves nothing.
    pub(crate) disturbed: Cell<bool>,
    /// The controller's identity register has been read in this run, so it has one.
    readable: Cell<bool>,
    reported: Cell<bool>,
}

impl<'a> Guard<'a> {
    pub(crate) fn new(hpm: &'a dyn Hpm, expected: Option<u32>, deadline: Instant) -> Self {
        Self {
            hpm,
            expected: Cell::new(expected),
            deadline,
            sent: Cell::new(false),
            disturbed: Cell::new(false),
            readable: Cell::new(false),
            reported: Cell::new(false),
        }
    }

    /// The product of what is plugged in now, and whether the controller itself told it
    /// (otherwise it is the identity Linux read at some earlier time, which counts only on a
    /// controller that has never shown its register).
    pub(crate) fn product(&self, bus: &mut dyn BusDevice) -> Option<(u32, bool)> {
        if plug_present(bus) != Some(true) {
            return None;
        }
        match rx_product(bus) {
            Ok(live) => {
                self.readable.set(true);
                Some((live?, true))
            }
            Err(_) if self.readable.get() => None,
            Err(_) => Some((self.hpm.cached_product()?, false)),
        }
    }

    /// To be called right before each send: refuse it when it is too late, or when the
    /// expected partner is not what is attached now.
    pub(crate) fn check(&self, bus: &mut dyn BusDevice) -> Result<()> {
        let start = Instant::now();
        loop {
            let seen = match self.expected.get() {
                Some(_) => self.product(bus),
                None => None,
            };
            if Instant::now() >= self.deadline {
                return Err(Error::DeadlinePassed);
            }
            let Some(expected) = self.expected.get() else {
                return Ok(());
            };
            let wrong = |found| Error::WrongPartner { expected, found };
            match seen {
                Some((found, _)) if found != expected => return Err(wrong(Some(found))),
                Some((found, live)) => {
                    // Linux can still show an earlier partner; then they disagree.
                    let cached = self.hpm.cached_product();
                    if cached.is_some_and(|cached| cached != expected) {
                        return Err(wrong(cached));
                    }
                    self.report(found, live);
                    return Ok(());
                }
                None if start.elapsed() >= IDENTITY_WAIT => return Err(wrong(None)),
                None => thread::sleep(IDENTITY_POLL),
            }
        }
    }

    fn report(&self, product: u32, live: bool) {
        if self.reported.replace(true) {
        } else if live {
            info!("Partner product {product:#010x} is the expected one (read from the controller)");
        } else {
            warn!(
                "Partner product {product:#010x} is the expected one by Linux's cached identity \
                 only; the controller does not show one"
            );
        }
    }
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

/// One line about why the port has no partner.
pub(crate) fn describe_port(bus: &mut dyn BusDevice) -> String {
    let plug = match plug_present(bus) {
        Some(true) => "plug present",
        Some(false) => "no plug present",
        None => "plug status unreadable",
    };
    let mut state = [0u8; 4];
    if let Err(err) = bus.read_block(TPS_REG_TYPEC_STATE, &mut state) {
        return format!("{plug}, Type-C state unreadable: {err}");
    }
    let [_, cc1, cc2, port] = state;
    let hint = match (port, cc1.max(cc2)) {
        (0x65, 3..=5) => {
            "; the partner offers to be the source but there is no VBUS yet, so the attach \
             cannot complete: the machine at the other end is off, or hung with VBUS off"
        }
        (0x66 | 0x67, 0) => "; nothing on the CC pins: no cable, or the partner is unpowered",
        _ => "",
    };
    format!(
        "{plug}, Type-C state {TPS_REG_TYPEC_STATE:#04x} = {:08x}: port state {port:#04x} {}, \
         CC1 {}, CC2 {}{hint}",
        u32::from_be_bytes(state),
        port_state(port),
        cc_pin_state(cc1),
        cc_pin_state(cc2)
    )
}

const REPLUG_TRIES: u32 = 40;
const REPLUG_LOG_EVERY: u32 = 5;
/// How long a port gets to attach after a replug.  Longer than the kernel needs to end the
/// replug (2 s for the mode, then LOCK).
const REPLUG_ATTACH_WAIT: Duration = Duration::from_secs(4);
/// The port has to be at rest for this long before it is used or replugged again.  Longer
/// than the kernel's pause between two LOCK tries at the end of a replug (0.5 s); a replug
/// that was queued behind that one starts at once, and is seen.
const REPLUG_QUIET: Duration = Duration::from_secs(1);
const REPLUG_POLL: Duration = Duration::from_millis(50);

/// The port, between two replugs.
pub(crate) struct Look {
    /// A plug, and the identity of what is behind it.
    pub(crate) attached: bool,
    /// In APP mode with no command running, as it is not while the kernel replugs it.
    pub(crate) idle: bool,
}

/// What the replug loop needs from a port.
pub(crate) trait ReplugPort {
    /// Disconnect the port for `seconds` and let it attach again.
    fn replug(&mut self, seconds: u8) -> io::Result<()>;
    fn look(&mut self) -> Look;
    /// The time to wait for a partner is over.
    fn expired(&self) -> bool;
    fn sleep(&mut self, time: Duration) {
        thread::sleep(if cfg!(test) { time / 100 } else { time });
    }
}

/// The real one.
pub(crate) struct LivePort<'a> {
    pub(crate) guard: &'a Guard<'a>,
    pub(crate) bus: Box<dyn BusDevice>,
    pub(crate) until: Instant,
}

impl ReplugPort for LivePort<'_> {
    fn replug(&mut self, seconds: u8) -> io::Result<()> {
        self.guard.hpm.replug(seconds)
    }

    fn look(&mut self) -> Look {
        let mut read = |reg| {
            let mut value = [0u8; 4];
            self.bus.read_block(reg, &mut value).ok().map(|()| value)
        };
        // "!CMD", left by a rejected command, is idle for the kernel as well.
        let cmd1_idle = matches!(
            read(TPS_REG_CMD1),
            Some([0, 0, 0, 0] | [b'!', b'C', b'M', b'D'])
        );
        let idle = cmd1_idle && read(TPS_REG_MODE) == Some(*b"APP ");
        Look {
            attached: self.guard.product(&mut *self.bus).is_some(),
            idle,
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.until
    }
}

/// Replug the port until a partner stays attached.
///
/// A hung machine can hold its CC pins as a source with VBUS off.  This port then
/// stays in AttachWait.SNK for good, and neither a driver rebind nor a controller
/// reset changes that.  Each replug runs the Type-C role toggling again, and some
/// time this port wins the source role.
///
/// Returns the number of replugs it took, or `None` if no partner stayed.
pub(crate) fn replug_until_attached(name: &str, port: &mut dyn ReplugPort) -> Option<u32> {
    for attempt in 0..=REPLUG_TRIES {
        let mut wait = REPLUG_QUIET;
        if attempt > 0 {
            let seconds = ((attempt - 1) % 3 + 1) as u8;
            if attempt % REPLUG_LOG_EVERY == 0 || attempt == 1 {
                info!("{name}: replug try {attempt}/{REPLUG_TRIES} ({seconds} s)");
            }
            match port.replug(seconds) {
                // Somebody else's is queued; it counts as this try.
                Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {}
                Err(err) => {
                    warn!("{name}: cannot replug the port: {err}");
                    return None;
                }
                Ok(()) => {}
            }
            port.sleep(Duration::from_secs(seconds.into()));
            wait = REPLUG_ATTACH_WAIT;
        }
        if settle(port, wait) {
            return Some(attempt);
        }
        if port.expired() {
            break;
        }
    }
    None
}

/// Wait until a partner stays attached to a port at rest (true), or until the port is at
/// rest without one (false).
fn settle(port: &mut dyn ReplugPort, wait: Duration) -> bool {
    let (mut waited, mut idle, mut attached) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    loop {
        let now = port.look();
        let held = |time: Duration, holds| {
            if holds {
                time + REPLUG_POLL
            } else {
                Duration::ZERO
            }
        };
        idle = held(idle, now.idle);
        attached = held(attached, now.idle && now.attached);
        if attached >= REPLUG_QUIET {
            return true;
        }
        if waited >= wait && idle >= REPLUG_QUIET && attached.is_zero() || port.expired() {
            return false;
        }
        port.sleep(REPLUG_POLL);
        waited += REPLUG_POLL;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fake, MINI, OTHER};

    /// A port in simulated time.  `states` is what it looks like from some time after its
    /// Nth replug on; before the first entry it is at rest with nothing attached.
    struct Port {
        replugs: Vec<u8>,
        since: Duration,
        slept: Duration,
        limit: Duration,
        states: Vec<(usize, u64, bool, bool)>,
        error: Option<i32>,
    }

    fn port(states: &[(usize, u64, bool, bool)]) -> Port {
        Port {
            replugs: Vec::new(),
            since: Duration::ZERO,
            slept: Duration::ZERO,
            limit: Duration::from_secs(600),
            states: states.to_vec(),
            error: None,
        }
    }

    impl ReplugPort for Port {
        fn replug(&mut self, seconds: u8) -> io::Result<()> {
            if let Some(errno) = self.error {
                return Err(io::Error::from_raw_os_error(errno));
            }
            assert!(self.look().idle, "replugged while a replug was running");
            self.replugs.push(seconds);
            self.since = Duration::ZERO;
            Ok(())
        }

        fn look(&mut self) -> Look {
            let now = (self.replugs.len(), self.since.as_millis() as u64);
            let state = self.states.iter().rev().find(|s| (s.0, s.1) <= now);
            let &(_, _, attached, idle) = state.unwrap_or(&(0, 0, false, true));
            Look { attached, idle }
        }

        fn expired(&self) -> bool {
            self.slept >= self.limit
        }

        fn sleep(&mut self, time: Duration) {
            self.since += time;
            self.slept += time;
            let late = self.limit + Duration::from_secs(60);
            assert!(self.slept < late, "waits on after the time is over");
        }
    }

    #[test]
    fn replugs_until_the_partner_attaches() {
        // The J714s/J516s case: the 7th replug won the source role.
        let mut port = port(&[(7, 1200, true, true)]);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(7));
        assert_eq!(port.replugs, vec![1, 2, 3, 1, 2, 3, 1]);
    }

    #[test]
    fn leaves_an_attached_port_alone() {
        let mut port = port(&[(0, 0, true, true)]);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(0));
        assert!(port.replugs.is_empty());
    }

    #[test]
    fn goes_on_after_an_attach_that_does_not_stay() {
        let mut port = port(&[
            (2, 2100, true, true),
            (2, 2900, false, true),
            (3, 3100, true, true),
        ]);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(3));
    }

    #[test]
    fn does_not_use_a_port_whose_replug_is_still_running() {
        // Attached at 1.1 s, but a queued replug runs from 1.6 s to 5 s and ends attached.
        let mut port = port(&[
            (1, 1100, true, true),
            (1, 1600, false, false),
            (1, 5000, true, false),
            (1, 9000, true, true),
        ]);
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(1));
        assert!(
            port.since >= Duration::from_millis(9900),
            "{:?}",
            port.since
        );
    }

    #[test]
    fn replugs_again_only_at_rest() {
        // The first one takes 12 s to end; Port::replug() asserts that it did.
        let mut port = port(&[(1, 0, false, false), (1, 12000, false, true)]);
        port.limit = Duration::from_secs(20);
        assert_eq!(replug_until_attached("2-0c", &mut port), None);
        assert!(port.replugs.len() >= 2);
    }

    #[test]
    fn replugging_is_bounded_by_tries_and_time() {
        let mut tries = port(&[]);
        assert_eq!(replug_until_attached("2-0c", &mut tries), None);
        assert_eq!(tries.replugs.len(), 40);

        let mut time = port(&[]);
        time.limit = Duration::from_secs(30);
        assert_eq!(replug_until_attached("2-0c", &mut time), None);
        assert!(time.slept < Duration::from_secs(37), "{:?}", time.slept);

        // A controller that is never at rest
        let mut busy = port(&[(0, 0, true, false)]);
        busy.limit = Duration::from_secs(30);
        assert_eq!(replug_until_attached("2-0c", &mut busy), None);
        assert!(busy.replugs.is_empty());

        // A port that flickers for good
        let flicker: Vec<_> = (0..4000).map(|i| (0, i * 100, i % 2 == 0, true)).collect();
        let mut flicker = port(&flicker);
        flicker.limit = Duration::from_secs(30);
        assert_eq!(replug_until_attached("2-0c", &mut flicker), None);
        assert!(flicker.slept < Duration::from_secs(37));
    }

    #[test]
    fn a_busy_replug_is_a_try_and_a_refused_one_the_end() {
        for (errno, replugs) in [(16, Some(40)), (95, Some(0)), (2, Some(0))] {
            let mut port = port(&[]);
            port.error = Some(errno);
            assert_eq!(replug_until_attached("2-0c", &mut port), None);
            let long = port.slept > Duration::from_secs(100);
            assert_eq!(long, replugs == Some(40), "errno {errno}");
        }
    }

    #[test]
    fn parses_product_vdos() {
        assert_eq!(parse_product("0x74223068"), Some(0x74223068));
        assert_eq!(parse_product("74223068"), Some(0x74223068));
        for bad in ["", "0x", "mini", "0x742230680", "+74223068"] {
            assert_eq!(parse_product(bad), None, "{bad:?}");
        }
    }

    fn check(fake: &Fake) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        Guard::new(fake, Some(MINI), deadline).check(&mut *fake.open().unwrap())
    }

    #[test]
    fn accepts_only_the_expected_partner() {
        let fake = Fake::new(MINI);
        check(&fake).unwrap();

        // The controller knows better than Linux, and the other way round
        for (live, cached) in [(OTHER, Some(MINI)), (OTHER, None), (MINI, Some(OTHER))] {
            fake.world().live = Some(Some(live));
            fake.world().cached = cached;
            let found = Some(OTHER);
            assert!(
                matches!(check(&fake), Err(Error::WrongPartner { expected: MINI, found: f }) if f == found)
            );
        }

        // Linux has not read it yet
        fake.world().live = Some(Some(MINI));
        fake.world().cached = None;
        check(&fake).unwrap();
    }

    #[test]
    fn refuses_a_partner_that_cannot_be_told() {
        // No plug, whatever the stale identities say
        let fake = Fake::new(MINI);
        fake.world().plug = false;
        assert!(matches!(
            check(&fake),
            Err(Error::WrongPartner { found: None, .. })
        ));

        // The controller has no identity (yet); Linux's is an earlier partner's
        let fake = Fake::new(MINI);
        fake.world().live = Some(None);
        assert!(matches!(
            check(&fake),
            Err(Error::WrongPartner { found: None, .. })
        ));

        // A controller without the register: Linux's identity is all there is
        let fake = Fake::new(MINI);
        fake.world().live = None;
        check(&fake).unwrap();
        fake.world().cached = None;
        assert!(matches!(
            check(&fake),
            Err(Error::WrongPartner { found: None, .. })
        ));
    }

    #[test]
    fn linux_does_not_stand_in_for_a_register_that_was_readable() {
        let fake = Fake::new(MINI);
        let guard = Guard::new(&fake, Some(MINI), Instant::now() + Duration::from_secs(60));
        guard.check(&mut *fake.open().unwrap()).unwrap();
        fake.world().live = None;
        assert!(matches!(
            guard.check(&mut *fake.open().unwrap()),
            Err(Error::WrongPartner { found: None, .. })
        ));
    }

    #[test]
    fn refuses_after_the_deadline() {
        let fake = Fake::new(MINI);
        for expected in [None, Some(MINI)] {
            let guard = Guard::new(&fake, expected, Instant::now());
            let result = guard.check(&mut *fake.open().unwrap());
            assert!(matches!(result, Err(Error::DeadlinePassed)));
        }
    }

    #[test]
    fn explains_the_cc_state() {
        // A hung J516s holding 3 A Rp with VBUS off
        let fake = Fake::new(MINI);
        fake.world().plug = false;
        fake.world().typec_state = [0x00, 0x00, 0x05, 0x65];
        let stuck = describe_port(&mut *fake.open().unwrap());
        for part in [
            "no plug present",
            "0x69 = 00000565",
            "0x65 AttachWait.SNK",
            "CC2 3.0 A Rp",
            "no VBUS",
        ] {
            assert!(stuck.contains(part), "{stuck}");
        }

        // The same port after the replug that won the source role
        fake.world().plug = true;
        fake.world().typec_state = [0x02, 0x00, 0x02, 0x60];
        let attached = describe_port(&mut *fake.open().unwrap());
        for part in [
            "plug present",
            "0x69 = 02000260",
            "0x60 Attached.SRC",
            "CC2 Rd",
        ] {
            assert!(attached.contains(part), "{attached}");
        }
        assert!(!attached.contains("no VBUS"), "{attached}");
    }
}
