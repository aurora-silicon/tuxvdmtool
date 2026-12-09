/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 *
 * One run of the tool on the selected HPM: recovery, sessions and retries.
 */

use crate::cd321x::{BusDevice, Device, TPS_REG_MODE};
use crate::partner::{Guard, LivePort, describe_port, plug_present, replug_until_attached};
use crate::{Error, Result};
use log::{error, info, warn};
use std::time::{Duration, Instant};

/// The selected HPM, and nothing else.
pub(crate) trait Hpm {
    fn name(&self) -> String;
    fn open(&self) -> Result<Box<dyn BusDevice>>;
    /// Linux shows a partner.
    fn has_partner(&self) -> bool;
    /// The product of the partner Linux shows.
    fn cached_product(&self) -> Option<u32>;
    /// Rebind the driver, which rereads a live contract.
    fn rebind(&self) -> Result<()>;
    /// Rebinding puts the controller to sleep and wakes it.  Never do that to one in DBMa:
    /// on hosts whose boot loader keeps Apple Debug USB armed (DBMa from boot), it could take
    /// that mode down.
    fn rebind_drops_dbma(&self) -> bool;
    fn replug(&self, seconds: u8) -> std::io::Result<()>;
    /// Wait for Apple Debug USB to enumerate on the port.
    fn wait_for_debugusb(&self) -> Result<bool>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Command {
    Nop,
    Reboot,
    RebootSerial,
    RebootDebugUsb,
    Serial,
    DebugUsb,
    Dfu,
    Disconnect,
    ResetController,
}

use Command::*;

impl Command {
    fn sends_vdm(self) -> bool {
        !matches!(self, Nop | Disconnect | ResetController)
    }

    /// What may be sent once more when a VDM had no reply: never one that resets the target.
    fn retry(self) -> Option<Command> {
        match self {
            RebootSerial => Some(Serial),
            RebootDebugUsb => Some(DebugUsb),
            Serial | DebugUsb => Some(self),
            _ => None,
        }
    }

    fn arms_debugusb(self) -> bool {
        matches!(self, DebugUsb | RebootDebugUsb)
    }
}

pub(crate) struct Options {
    /// Send only to the partner with this product VDO.
    pub(crate) expected: Option<u32>,
    /// How long to rebind and replug for a missing partner; only with `expected`.
    pub(crate) wait: Option<Duration>,
    /// Send nothing after this.
    pub(crate) deadline: Instant,
    /// Send every VDM at most once: no rebind and resend after a missing reply, and no
    /// resubmit of an arm the controller did not complete.
    pub(crate) no_retry: bool,
}

pub(crate) fn run(hpm: &dyn Hpm, code: &str, command: Command, options: &Options) -> Result<()> {
    let guard = Guard::new(hpm, options.expected, options.deadline);
    match run_guarded(&guard, code, command, options.wait, options.no_retry) {
        // A refusal or a timeout after something was sent must not read as "nothing sent".
        Err(err) if guard.sent.get() && !err.is_definite() => {
            Err(Error::Unconfirmed(err.to_string()))
        }
        result => result,
    }
}

fn run_guarded(
    guard: &Guard,
    code: &str,
    command: Command,
    wait: Option<Duration>,
    no_retry: bool,
) -> Result<()> {
    let mut partner = None;
    if command.sends_vdm() {
        partner = find_partner(guard, wait)?;
    }

    let mut result = execute(guard, code, command, no_retry);
    let mut unconfirmed = None;
    if no_retry && let Err(Error::VdmReplyTimeout | Error::Unconfirmed(_)) = result {
        warn!("VDM got no reply, or the controller did not complete it; --no-retry: not resending");
    }
    if let Err(Error::VdmReplyTimeout | Error::Unconfirmed(_)) = result
        && !no_retry
        && let Some(retry) = command.retry()
    {
        warn!("VDM received no reply; rebinding the selected HPM before one retry ({retry:?})");
        if let Err(Error::Unconfirmed(reason)) = result {
            unconfirmed = Some(reason);
        }
        rebind(guard, partner)?;
        result = execute(guard, code, retry, no_retry);
    }
    result?;

    if command.arms_debugusb() && !guard.hpm.wait_for_debugusb()? {
        warn!("DebugUSB VDM was acknowledged, but no USB device enumerated");
        if no_retry {
            return Err(Error::DebugUsbEnumerationTimeout);
        }
        warn!("Retrying only the DebugUSB arm after rebinding the selected HPM");
        rebind(guard, partner)?;
        execute(guard, code, DebugUsb, no_retry)?;
        if !guard.hpm.wait_for_debugusb()? {
            error!("DebugUSB never enumerated after an acknowledged VDM and one scoped recovery");
            return Err(Error::DebugUsbEnumerationTimeout);
        }
    }

    // The target may not have rebooted, whatever worked afterwards.
    unconfirmed.map_or(Ok(()), |reason| Err(Error::Unconfirmed(reason)))
}

/// One session with the controller.  With `no_retry`, no VDM in it is submitted twice.
fn execute(guard: &Guard, code: &str, command: Command, no_retry: bool) -> Result<()> {
    let mut bus = guard.hpm.open()?;
    if command == ResetController {
        // This concerns only the local controller, so it needs no partner.
        if plug_present(&mut *bus) != Some(false) {
            guard.check(&mut *bus)?;
        }
        return Device::reset_controller(bus, guard);
    }

    let mut device = Device::new(bus, code, guard)?;
    let result = match command {
        Nop | ResetController => Ok(()),
        Reboot => device.reboot(),
        RebootSerial => device.reboot_wait().and_then(|()| device.serial(no_retry)),
        RebootDebugUsb => device
            .reboot_wait()
            .and_then(|()| device.debugusb(no_retry)),
        Serial => device.serial(no_retry),
        DebugUsb => device.debugusb(no_retry),
        Dfu => device.dfu(),
        Disconnect => device.disconnect(),
    };
    device.finish(result)
}

/// Rebind before a retry, which then goes to the partner this run started with, or to none.
fn rebind(guard: &Guard, partner: Option<u32>) -> Result<()> {
    guard.expected.set(guard.expected.get().or(partner));
    if guard.hpm.rebind_drops_dbma() {
        let mut mode = [0u8; 4];
        guard.hpm.open()?.read_block(TPS_REG_MODE, &mut mode)?;
        if &mode == b"DBMa" {
            warn!("Not rebinding the HPM: it is in DBMa, which that could drop");
            return Ok(());
        }
    }
    guard.hpm.rebind()?;
    find_partner(guard, None).map(drop)
}

/// Make sure something is attached before anything is sent.  Returns its product, if known.
fn find_partner(guard: &Guard, wait: Option<Duration>) -> Result<Option<u32>> {
    let name = guard.hpm.name();
    let mut bus = guard.hpm.open()?;
    let partner = guard.product(&mut *bus).map(|(product, _)| product);
    let plug = plug_present(&mut *bus) == Some(true);
    let expected = guard.expected.get().is_some();
    if partner.is_some() || plug && wait.is_none() || !expected && guard.hpm.has_partner() {
        return Ok(partner);
    }

    warn!("{name}: no Type-C partner; {}", describe_port(&mut *bus));
    let Some(wait) = wait.filter(|_| expected) else {
        return Err(Error::PartnerMissing);
    };
    let until = Instant::now() + wait;
    if guard.hpm.rebind_drops_dbma() && !Device::leave_dbma(bus, guard) {
        return Err(Error::StuckInDbma(
            "the port was neither rebound nor replugged, and nothing was sent".to_string(),
        ));
    }
    guard.disturbed.set(true);
    guard.hpm.rebind()?;
    // Opened only now: the rebind made the debugfs nodes anew.
    let mut port = LivePort {
        guard,
        bus: guard.hpm.open()?,
        until,
    };
    let replugs = replug_until_attached(&name, &mut port);
    let mut bus = port.bus;
    let Some(replugs) = replugs else {
        warn!("{name}: still no partner; {}", describe_port(&mut *bus));
        return Err(Error::PartnerMissing);
    };
    let partner = guard.product(&mut *bus).map(|(product, _)| product);
    info!(
        "{name}: partner product {:#010x} attached after {replugs} replugs",
        partner.unwrap_or(0)
    );
    Ok(partner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fake, MINI, OTHER, Reply, World};

    fn options(expected: Option<u32>, wait: Option<Duration>) -> Options {
        Options {
            expected,
            wait,
            deadline: Instant::now() + Duration::from_secs(60),
            no_retry: false,
        }
    }

    const ANYONE: (Option<u32>, Option<Duration>) = (None, None);
    const ONLY_MINI: (Option<u32>, Option<Duration>) = (Some(MINI), None);
    const WAIT: (Option<u32>, Option<Duration>) = (Some(MINI), Some(Duration::from_secs(2)));

    fn go(fake: &Fake, command: Command, how: (Option<u32>, Option<Duration>)) -> Result<()> {
        run(fake, "J700", command, &options(how.0, how.1))
    }

    /// Another machine on the cable
    fn swap(world: &mut World) {
        world.live = Some(Some(OTHER));
        world.cached = Some(OTHER);
    }

    fn missing() -> Fake {
        let fake = Fake::new(MINI);
        detach(&mut fake.world());
        fake
    }

    fn detach(world: &mut World) {
        (world.plug, world.partner, world.live, world.cached) = (false, false, Some(None), None);
    }

    fn attach(product: u32) -> impl FnOnce(&mut World) {
        move |world| {
            (world.plug, world.partner) = (true, true);
            (world.live, world.cached) = (Some(Some(product)), Some(product));
        }
    }

    const VDM_COMMANDS: [Command; 6] =
        [Reboot, RebootSerial, RebootDebugUsb, Serial, DebugUsb, Dfu];

    #[test]
    fn sends_to_the_expected_partner() {
        for how in [ANYONE, ONLY_MINI, WAIT] {
            for (command, vdms) in [
                (Reboot, &["reboot"][..]),
                (RebootSerial, &["reboot", "serial"]),
                (RebootDebugUsb, &["reboot", "debugusb"]),
                (Serial, &["serial"]),
                (DebugUsb, &["debugusb"]),
                (Dfu, &["dfu"]),
                (Nop, &[]),
                (Disconnect, &[]),
            ] {
                let fake = Fake::new(MINI);
                go(&fake, command, how).unwrap();
                assert_eq!(fake.world().vdms(), vdms, "{command:?}");
                assert!(!fake.world().log.contains(&"rebind".to_string()));
            }
        }
    }

    #[test]
    fn a_missing_partner_is_refused_at_once() {
        for how in [ANYONE, ONLY_MINI] {
            for command in VDM_COMMANDS {
                let fake = missing();
                let result = go(&fake, command, how);
                assert!(matches!(result, Err(Error::PartnerMissing)), "{command:?}");
                assert!(fake.world().log.is_empty(), "{command:?}");
            }
        }
    }

    #[test]
    fn a_wrong_partner_is_refused_before_anything_is_done() {
        for how in [ONLY_MINI, WAIT] {
            for command in VDM_COMMANDS
                .iter()
                .chain(&[Nop, Disconnect, ResetController])
            {
                let fake = Fake::new(OTHER);
                let result = go(&fake, *command, how);
                assert!(
                    matches!(result, Err(Error::WrongPartner { .. })),
                    "{command:?}"
                );
                assert!(fake.world().log.is_empty(), "{command:?}");
            }
        }
    }

    #[test]
    fn local_commands_need_no_partner() {
        for command in [Nop, Disconnect, ResetController] {
            go(&missing(), command, ANYONE).unwrap();
        }
        go(&missing(), ResetController, ONLY_MINI).unwrap();
    }

    #[test]
    fn a_reset_is_one_command_on_the_checked_port() {
        // No unlock before it, no teardown after it
        let fake = Fake::new(MINI);
        go(&fake, ResetController, ONLY_MINI).unwrap();
        assert_eq!(fake.world().log, ["Gaid"]);

        // Another machine came before it was sent
        let fake = Fake::new(MINI);
        swap(&mut fake.world());
        let result = go(&fake, ResetController, ONLY_MINI);
        assert!(matches!(result, Err(Error::WrongPartner { .. })));
        assert!(fake.world().log.is_empty());

        // A kernel that refuses it (DBMa, a command or a replug in progress) reset nothing.
        let fake = Fake::new(MINI);
        fake.world().gaid = Some(Error::ControllerBusy);
        let result = go(&fake, ResetController, ONLY_MINI);
        assert!(matches!(result, Err(Error::ControllerBusy)));
    }

    #[test]
    fn waits_for_the_expected_partner_and_sends() {
        let fake = missing();
        fake.world().cmd1 = *b"!CMD";
        fake.after("replug", attach(MINI));
        go(&fake, Reboot, WAIT).unwrap();
        let log = fake.world().log.clone();
        assert_eq!(log[..4], ["rebind", "replug", "LOCK 007J", "DBMa 1"]);
        assert_eq!(fake.world().vdms(), ["reboot"]);

        // Linux had only missed it
        let fake = missing();
        fake.after("rebind", attach(MINI));
        go(&fake, Reboot, WAIT).unwrap();
        assert!(!fake.world().log.contains(&"replug".to_string()));

        // A plug that never tells who it is
        let fake = Fake::new(MINI);
        fake.world().live = Some(None);
        fake.after("replug", attach(MINI));
        go(&fake, Reboot, WAIT).unwrap();
    }

    #[test]
    fn sends_nothing_when_the_wait_brings_nobody_or_another_machine() {
        let fake = missing();
        fake.after("replug", attach(OTHER));
        let result = go(&fake, Reboot, WAIT);
        assert!(matches!(
            result,
            Err(Error::WrongPartner {
                found: Some(OTHER),
                ..
            })
        ));
        assert_eq!(fake.world().log, ["rebind", "replug"]);

        let fake = missing();
        let result = go(&fake, Reboot, WAIT);
        assert!(matches!(result, Err(Error::PartnerMissing)));
        assert!(
            fake.world()
                .log
                .iter()
                .all(|e| e == "rebind" || e == "replug")
        );
    }

    #[test]
    fn a_detach_after_a_replug_proves_no_reboot() {
        let fake = missing();
        fake.world().replies.push_back(Reply::Silent);
        fake.after("replug", attach(MINI));
        fake.after("VDM reboot", |world| {
            world.plug_reads = [true, true].into();
            world.plug = false;
        });
        let result = go(&fake, Reboot, WAIT);
        assert!(matches!(result, Err(Error::Unconfirmed(why)) if why.contains("not steady")));
    }

    #[test]
    fn leaves_a_leftover_dbma_before_it_rebinds_and_replugs() {
        let fake = missing();
        fake.world().mode = *b"DBMa";
        fake.after("replug", attach(MINI));
        go(&fake, Reboot, WAIT).unwrap();
        let log = fake.world().log.clone();
        assert_eq!(log[..4], ["DBMa 0", "LOCK \0\0\0\0", "rebind", "replug"]);

        // Somebody else's, as the kernel tells
        let fake = missing();
        fake.world().mode = *b"DBMa";
        fake.world().dbma_stuck = u32::MAX;
        let result = go(&fake, Reboot, WAIT);
        assert!(matches!(result, Err(Error::StuckInDbma(_))));
        assert!(fake.world().log.iter().all(|e| e == "DBMa 0"));
    }

    #[test]
    fn checks_the_partner_before_the_second_vdm() {
        for command in [RebootSerial, RebootDebugUsb] {
            for how in [ONLY_MINI, WAIT] {
                let fake = Fake::new(MINI);
                fake.after("VDM reboot", swap);
                let result = go(&fake, command, how);
                // Something was sent, so this is no refusal any more.
                assert!(
                    matches!(result, Err(Error::Unconfirmed(why)) if why.contains("WrongPartner"))
                );
                assert_eq!(fake.world().vdms(), ["reboot"]);
            }
        }
    }

    #[test]
    fn checks_the_partner_before_every_resend() {
        for (command, vdm) in [(Serial, "VDM serial"), (DebugUsb, "VDM debugusb")] {
            let fake = Fake::new(MINI);
            fake.world().replies.push_back(Reply::Timeout);
            fake.after(vdm, swap);
            assert!(matches!(
                go(&fake, command, ONLY_MINI),
                Err(Error::Unconfirmed(_))
            ));
            assert_eq!(fake.world().vdms().len(), 1);

            // While CMD1 is busy with something else
            let fake = Fake::new(MINI);
            fake.world().replies.push_back(Reply::Busy);
            fake.after("busy", swap);
            assert!(matches!(
                go(&fake, command, ONLY_MINI),
                Err(Error::WrongPartner { .. })
            ));
            assert!(fake.world().vdms().is_empty());

            // Between LOCK and the VDM
            let fake = Fake::new(MINI);
            fake.after("DBMa 1", swap);
            assert!(matches!(
                go(&fake, command, ONLY_MINI),
                Err(Error::WrongPartner { .. })
            ));
            assert!(fake.world().vdms().is_empty());
        }
    }

    #[test]
    fn the_retry_goes_to_the_same_partner_only() {
        for (command, vdm) in [(Serial, "serial"), (DebugUsb, "debugusb")] {
            let fake = Fake::new(MINI);
            fake.world().replies.push_back(Reply::Silent);
            go(&fake, command, ANYONE).unwrap();
            assert_eq!(fake.world().vdms(), [vdm, vdm]);
            assert!(fake.world().log.contains(&"rebind".to_string()));

            // Nobody knows who it was, but it is gone.
            let fake = Fake::new(MINI);
            (fake.world().live, fake.world().cached) = (Some(None), None);
            fake.world().replies.push_back(Reply::Silent);
            fake.after("rebind", detach);
            assert!(matches!(
                go(&fake, command, ANYONE),
                Err(Error::Unconfirmed(why)) if why.contains("PartnerMissing")
            ));
            assert_eq!(fake.world().vdms(), [vdm]);

            for how in [ANYONE, ONLY_MINI] {
                for gone in [swap, detach] {
                    let fake = Fake::new(MINI);
                    fake.world().replies.push_back(Reply::Silent);
                    fake.after("rebind", gone);
                    assert!(matches!(
                        go(&fake, command, how),
                        Err(Error::Unconfirmed(_))
                    ));
                    assert_eq!(fake.world().vdms(), [vdm]);
                }
            }
        }
    }

    #[test]
    fn the_debugusb_arm_is_repeated_for_the_same_partner_only() {
        for command in [DebugUsb, RebootDebugUsb] {
            let fake = Fake::new(MINI);
            fake.world().enumerates.push_back(false);
            go(&fake, command, ANYONE).unwrap();
            assert!(fake.world().vdms().ends_with(&["debugusb", "debugusb"]));

            for how in [ANYONE, ONLY_MINI] {
                for gone in [swap, detach] {
                    let fake = Fake::new(MINI);
                    fake.world().enumerates.push_back(false);
                    fake.after("rebind", gone);
                    assert!(matches!(
                        go(&fake, command, how),
                        Err(Error::Unconfirmed(_))
                    ));
                    let vdms = fake.world().vdms().len();
                    assert_eq!(vdms, if command == DebugUsb { 1 } else { 2 });
                }
            }
        }

        let fake = Fake::new(MINI);
        fake.world().enumerates = [false, false].into();
        let result = go(&fake, DebugUsb, ANYONE);
        assert!(matches!(result, Err(Error::DebugUsbEnumerationTimeout)));
    }

    #[test]
    fn a_retry_does_not_rebind_a_controller_in_dbma() {
        for (drops, rebinds) in [(true, false), (false, true)] {
            for reply in [Reply::Silent, Reply::Ack] {
                let fake = Fake::new(MINI);
                fake.world().mode = *b"DBMa";
                fake.world().rebind_drops_dbma = drops;
                fake.world().replies.push_back(reply);
                fake.world().enumerates.push_back(false);
                go(&fake, DebugUsb, ANYONE).unwrap();
                assert_eq!(fake.world().log.contains(&"rebind".to_string()), rebinds);
                assert_eq!(&fake.world().mode, b"DBMa");
            }
        }
    }

    #[test]
    fn no_retry_sends_every_command_once() {
        use Reply::{Ack, Silent, Timeout};
        // Without a reply, the serial or DebugUSB arm after a reboot would be the retry.  An
        // arm the controller took and did not complete would be submitted again.
        let cases: [(Command, &[Reply], &[&str], &str); 12] = [
            (Reboot, &[Silent], &["reboot"], "no reply"),
            (Reboot, &[Timeout], &["reboot"], "did not complete"),
            (RebootSerial, &[Silent], &["reboot"], "no reply"),
            (RebootSerial, &[Timeout], &["reboot"], "did not complete"),
            (RebootDebugUsb, &[Silent], &["reboot"], "no reply"),
            (RebootDebugUsb, &[Timeout], &["reboot"], "did not complete"),
            (Serial, &[Silent], &["serial"], "VdmReplyTimeout"),
            (Serial, &[Timeout], &["serial"], "ControllerTimeout"),
            (DebugUsb, &[Silent], &["debugusb"], "VdmReplyTimeout"),
            (DebugUsb, &[Timeout], &["debugusb"], "ControllerTimeout"),
            (
                RebootSerial,
                &[Ack, Timeout],
                &["reboot", "serial"],
                "ControllerTimeout",
            ),
            (
                RebootDebugUsb,
                &[Ack, Timeout],
                &["reboot", "debugusb"],
                "ControllerTimeout",
            ),
        ];
        for (command, replies, sent, why) in cases {
            let fake = Fake::new(MINI);
            fake.world().replies.extend(replies);
            let mut once = options(Some(MINI), None);
            once.no_retry = true;
            let result = run(&fake, "J700", command, &once);
            assert!(
                matches!(&result, Err(Error::Unconfirmed(text)) if text.contains(why)),
                "{command:?} {replies:?}: {result:?}"
            );
            assert_eq!(fake.world().vdms(), sent, "{command:?} {replies:?}");
            assert!(
                !fake.world().log.contains(&"rebind".to_string()),
                "{command:?} {replies:?}"
            );
        }
    }

    #[test]
    fn a_reboot_is_never_sent_twice() {
        for reply in [Reply::Silent, Reply::Timeout] {
            let fake = Fake::new(MINI);
            fake.world().replies.push_back(reply);
            assert!(matches!(
                go(&fake, Reboot, ANYONE),
                Err(Error::Unconfirmed(_))
            ));
            assert_eq!(fake.world().vdms(), ["reboot"]);
            assert!(!fake.world().log.contains(&"rebind".to_string()));

            // The rest is done, and the result stays unknown.
            for (command, vdm) in [(RebootSerial, "serial"), (RebootDebugUsb, "debugusb")] {
                let fake = Fake::new(MINI);
                fake.world().replies.push_back(reply);
                let result = go(&fake, command, ONLY_MINI);
                assert!(
                    matches!(result, Err(Error::Unconfirmed(why)) if why.contains("reboot VDM"))
                );
                assert_eq!(fake.world().vdms(), ["reboot", vdm]);
            }
        }
    }

    #[test]
    fn nothing_is_sent_after_the_deadline() {
        for how in [ANYONE, ONLY_MINI] {
            let fake = Fake::new(MINI);
            let mut late = options(how.0, how.1);
            late.deadline = Instant::now();
            let result = run(&fake, "J700", Reboot, &late);
            assert!(matches!(result, Err(Error::DeadlinePassed)));
            assert!(fake.world().log.is_empty());

            // It passes in the middle: before the first VDM, before the second, in a retry
            for (when, reply, sent) in [
                ("DBMa 1", Reply::Ack, 0),
                ("VDM reboot", Reply::Ack, 1),
                ("rebind", Reply::Silent, 1),
            ] {
                let fake = Fake::new(MINI);
                fake.world().replies.push_back(reply);
                let mut soon = options(how.0, how.1);
                soon.deadline = Instant::now() + Duration::from_secs(2);
                fake.after(when, |_| std::thread::sleep(Duration::from_millis(2100)));
                let result = run(&fake, "J700", RebootSerial, &soon);
                match sent {
                    0 => assert!(matches!(result, Err(Error::DeadlinePassed))),
                    _ => assert!(
                        matches!(result, Err(Error::Unconfirmed(why)) if why.contains("DeadlinePassed"))
                    ),
                }
                assert_eq!(fake.world().vdms().len(), sent, "{when}");
            }
        }
    }

    #[test]
    fn refusals_mean_that_nothing_was_sent() {
        // An error in the middle of the VDM: it may have gone out
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::IoError);
        assert!(matches!(
            go(&fake, Reboot, ANYONE),
            Err(Error::Unconfirmed(_))
        ));

        let fake = Fake::new(MINI);
        fake.world().replies = vec![Reply::Silent; 2].into();
        assert!(matches!(go(&fake, Dfu, ANYONE), Err(Error::Unconfirmed(_))));
        assert_eq!(fake.world().vdms(), ["dfu"]);

        // A definite answer stays one
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::Nak);
        assert!(matches!(go(&fake, Dfu, ANYONE), Err(Error::VdmRejected)));

        // Nothing was sent
        let fake = Fake::new(MINI);
        fake.world().replies = vec![Reply::Busy; 1000].into();
        assert!(matches!(
            go(&fake, Reboot, ANYONE),
            Err(Error::ControllerBusy)
        ));
    }

    #[test]
    fn a_controller_stuck_in_dbma_is_a_failure_of_its_own() {
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::Silent);
        fake.world().dbma_stuck = u32::MAX;
        let result = go(&fake, Reboot, ANYONE);
        assert!(matches!(result, Err(Error::StuckInDbma(what)) if what.contains("Unconfirmed")));
    }
}
