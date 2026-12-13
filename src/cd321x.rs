/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 */

use crate::partner::{Guard, plug_present};
use crate::{Error, Result, ms};
use log::{error, info, warn};
use std::{
    str::FromStr,
    thread,
    time::{Duration, Instant},
};

pub(crate) trait BusDevice {
    fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()>;
    fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()>;

    /// Run a whole 4CC command (DATA1 + CMD1 + completion) if the transport does that
    /// itself, as the kernel tipd driver does.  `ControllerBusy` means that CMD1 was not
    /// idle and nothing was submitted.  `None` means the transport only moves
    /// register contents and `Device` drives CMD1 through `read_block`/`write_block`.
    fn exec_cmd(&mut self, _cmd_tag: &[u8; 4], _in_data: &[u8]) -> Option<Result<()>> {
        None
    }
}

/*
 * Reboot handshake timing, the values of macvdmtool's WaitConnected().  Neither wait has a
 * signal this tool can read instead: the tipd driver owns the controller's interrupt and
 * clears INT_EVENT, so no latched plug event is left to read, and POWER_STATUS cannot tell
 * the old contract from the new one until the old one has dropped.  After the reconnect the
 * target's acknowledgement of the next VDM is the only sign that it is ready for one.
 */
/// Time the target gets to drop its contract after acknowledging the reboot VDM.
const REBOOT_DROP_WAIT: Duration = ms(1000, 10);
/// How long the connection bit is polled for the target's new contract.
const RECONNECT_TIMEOUT: Duration = ms(3000, 100);
/// Interval between reads of the connection bit and reset/restore polls.
const POLL_WAIT: Duration = ms(100, 10);
/// Interval between reads of the connection bit during reconnect.
const RECONNECT_POLL: Duration = POLL_WAIT;
/// Time the target gets after its new contract before the next VDM is sent.
const CONTRACT_SETTLE_WAIT: Duration = ms(1000, 10);

/// Command budget of the kernel tipd driver's tps6598x_exec_cmd().
const CMD_TIMEOUT: Duration = ms(1000, 100);
/// VDMs budget, as in the kernel tipd debugfs command table.
const VDMS_TIMEOUT: Duration = ms(200, 50);
/// How long CMD1 may stay busy with the controller's own work before a command is written.
const CMD_IDLE_TIMEOUT: Duration = ms(2000, 100);
/// Interval between reads of CMD1 while it is busy before a command is written.
const CMD_IDLE_POLL: Duration = ms(10, 1);
/// MODE follows a completed DBMa command within this time (the kernel's cd321x_wait_dbma()).
const MODE_SWITCH_TIMEOUT: Duration = ms(100, 20);
/// Interval between reads of MODE while it switches (the kernel's cd321x_wait_dbma()).
const MODE_SWITCH_POLL: Duration = ms(1, 1);
/// How long a target that did not answer a reboot VDM gets to leave the port.
const DEPARTURE_WAIT: Duration = ms(3000, 200);
/// Reads without a plug in a row that mean it is gone.
const DEPARTURE_READS: u32 = 3;
const RESTORE_TIMEOUT: Duration = ms(5000, 200);
/// The controller restarts within this time, so its mode says something afterwards.
const RESET_WAIT: Duration = ms(1500, 10);
const RESET_TIMEOUT: Duration = ms(5000, 100);

pub(crate) const TPS_REG_MODE: u8 = 0x03;
pub(crate) const TPS_REG_CMD1: u8 = 0x08;
const TPS_REG_DATA1: u8 = 0x09;
const TPS_REG_POWER_STATUS: u8 = 0x3f;
const TPS_REG_VDM_RX_STATUS: u8 = 0x4d;
// 1 RX status/sequence byte + up to 7 4-byte VDOs (USB PD max VDM payload).
const TPS_REG_VDM_RX_STATUS_LEN: usize = 1 + 7 * 4;

const VDM_REPLY_TIMEOUT: Duration = ms(2000, 100);
/// Interval between reads of the VDM receive status while waiting for the reply.
const VDM_REPLY_POLL: Duration = ms(10, 1);

#[allow(dead_code)]
enum VdmSopType {
    Sop = 0b00,
    SopPrime = 0b01,
    SopPrimePrime = 0b10,
    SopStar = 0b11,
}

#[allow(dead_code)]
#[derive(Debug, PartialEq)]
enum TpsMode {
    App,
    Boot,
    Bist,
    Disc,
    Ptch,
    Dbma,
}

impl FromStr for TpsMode {
    type Err = ();
    fn from_str(input: &str) -> std::result::Result<TpsMode, ()> {
        match input {
            "APP " => Ok(TpsMode::App),
            "BOOT" => Ok(TpsMode::Boot),
            "BIST" => Ok(TpsMode::Bist),
            "DISC" => Ok(TpsMode::Disc),
            "PTCH" => Ok(TpsMode::Ptch),
            "DBMa" => Ok(TpsMode::Dbma),
            _ => Err(()),
        }
    }
}

fn is_invalid_cmd(val: u32) -> bool {
    val == 0x444d4321
}

/// The plug bit after a VDM: whether it went from present to absent.
#[derive(Default)]
struct PlugWatch {
    present: bool,
    absent: u32,
    gone: bool,
}

impl PlugWatch {
    fn sample(&mut self, plug: Option<bool>) -> bool {
        match plug {
            Some(false) if self.present => self.absent += 1,
            Some(true) => (self.present, self.absent) = (true, 0),
            _ => self.absent = 0,
        }
        self.gone |= self.absent >= DEPARTURE_READS;
        self.gone
    }
}

pub(crate) struct Device<'a> {
    bus_dev: Box<dyn BusDevice>,
    guard: &'a Guard<'a>,
    /// The plug was there before this session touched the controller.
    plug_before: bool,
    /// This session unlocked the controller and entered DBMa, so it has to leave
    /// it again.  A controller found in DBMa (e.g. a boot loader keeping Apple
    /// Debug USB armed on it) is left exactly as it was.
    entered_dbma: bool,
}

impl<'a> Device<'a> {
    fn bare(bus_dev: Box<dyn BusDevice>, guard: &'a Guard<'a>) -> Self {
        Self {
            bus_dev,
            guard,
            plug_before: false,
            entered_dbma: false,
        }
    }

    pub(crate) fn new(
        bus_dev: Box<dyn BusDevice>,
        code: &str,
        guard: &'a Guard<'a>,
    ) -> Result<Self> {
        let mut device = Self::bare(bus_dev, guard);
        guard.check(&mut *device.bus_dev)?;
        device.plug_before = device.plug() == Some(true);
        match device.get_mode()? {
            TpsMode::App => {
                let key: Vec<u8> = code.bytes().rev().collect();
                let locked = device.lock(&key);
                // A LOCK that timed out may still have unlocked the controller.
                device.entered_dbma = !matches!(locked, Err(Error::ControllerBusy));
                let entered = locked.and_then(|()| device.dbma(true));
                if entered.is_err() {
                    return Err(device.finish(entered).unwrap_err());
                }
            }
            TpsMode::Dbma => {
                info!("Controller already in DBMa mode; using it and leaving it in DBMa");
            }
            _ => return Err(Error::TypecController),
        }

        Ok(device)
    }

    fn plug(&mut self) -> Option<bool> {
        plug_present(&mut *self.bus_dev)
    }

    /// The plug bit, if this session's mode is still on.  A replug that somebody else asked
    /// for takes the controller to its own DISC mode, and the plug away as well.
    fn plug_in_dbma(&mut self) -> Option<bool> {
        let plug = self.plug();
        let dbma = matches!(self.get_mode(), Ok(TpsMode::Dbma));
        plug.filter(|&plug| plug || dbma)
    }

    /// Run a command, and wait for CMD1 to become idle first.  During a reconnect the PD
    /// controller can still be finishing its own VDM traffic; treating that normal transient
    /// as a hard error loses the early boot window.
    fn exec_cmd(&mut self, cmd_tag: &[u8; 4], in_data: &[u8]) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.exec_cmd_once(cmd_tag, in_data, CMD_TIMEOUT) {
                Err(Error::ControllerBusy) if start.elapsed() < CMD_IDLE_TIMEOUT => {
                    thread::sleep(CMD_IDLE_POLL);
                }
                result => return result,
            }
        }
    }

    fn exec_cmd_once(
        &mut self,
        cmd_tag: &[u8; 4],
        in_data: &[u8],
        cmd_timeout: Duration,
    ) -> Result<()> {
        // A transport that executes commands itself owns CMD1 and its timeouts.
        if let Some(result) = self.bus_dev.exec_cmd(cmd_tag, in_data) {
            return result;
        }

        // "!CMD" is what an earlier unrecognized command left behind: the
        // controller is idle (as the kernel tipd driver treats it too).
        let mut status_buf = [0u8; 4];
        self.bus_dev.read_block(TPS_REG_CMD1, &mut status_buf)?;
        match u32::from_le_bytes(status_buf) {
            0 => {}
            val if is_invalid_cmd(val) => {}
            _ => return Err(Error::ControllerBusy),
        }

        // Write input Data to DATA1
        if !in_data.is_empty() {
            self.bus_dev.write_block(TPS_REG_DATA1, in_data)?;
        }

        // Write 4-byte command tag
        self.bus_dev.write_block(TPS_REG_CMD1, cmd_tag)?;

        // Poll until CMD1 becomes zero or timeout
        let start = Instant::now();
        loop {
            let mut status_buf = [0u8; 4];
            self.bus_dev.read_block(TPS_REG_CMD1, &mut status_buf)?;
            let val = u32::from_le_bytes(status_buf);
            if is_invalid_cmd(val) {
                info!("Invalid Command");
                return Err(Error::TypecController);
            }
            if val == 0 {
                break;
            }
            if start.elapsed() > cmd_timeout {
                return Err(Error::ControllerTimeout);
            }
        }
        Ok(())
    }

    fn get_mode(&mut self) -> Result<TpsMode> {
        let mut buf = [0u8; 4];
        self.bus_dev.read_block(TPS_REG_MODE, &mut buf)?;
        let s = std::str::from_utf8(&buf).map_err(Error::Utf8)?;
        let m = TpsMode::from_str(s).map_err(|_| Error::TypecController)?;
        Ok(m)
    }

    fn lock(&mut self, key: &[u8]) -> Result<()> {
        self.exec_cmd(b"LOCK", key)
    }

    fn dbma(&mut self, debug: bool) -> Result<()> {
        let data: [u8; 1] = if debug { [1] } else { [0] };
        self.exec_cmd(b"DBMa", &data)?;
        // The command completes before MODE has switched; the firmware
        // reports the new mode once it is in it.
        let expected = if debug { TpsMode::Dbma } else { TpsMode::App };
        let start = Instant::now();
        loop {
            if self.get_mode()? == expected {
                return Ok(());
            }
            if start.elapsed() > MODE_SWITCH_TIMEOUT {
                return Err(Error::TypecController);
            }
            thread::sleep(MODE_SWITCH_POLL);
        }
    }

    fn vdms(&mut self, sop: VdmSopType, vdos: &[u32]) -> Result<()> {
        self.vdms_watched(sop, vdos, &mut PlugWatch::default())
    }

    fn vdms_watched(&mut self, sop: VdmSopType, vdos: &[u32], watch: &mut PlugWatch) -> Result<()> {
        if vdos.is_empty() || vdos.len() > 7 {
            return Err(Error::InvalidArgument);
        }
        if self.get_mode()? != TpsMode::Dbma {
            return Err(Error::TypecController);
        }

        /*
         * Match macvdmtool's AppleHPMLib transaction exactly.  CMD1 becoming
         * idle only means that the local CD321x accepted the VDMs command; it
         * does not mean that the partner received or acknowledged the VDM.
         * Record the receive-status generation before transmission, then wait
         * for a new reply and validate its structured-VDM header before DBMa
         * is torn down by Drop.
         */
        let mut reply = [0u8; TPS_REG_VDM_RX_STATUS_LEN];
        let data = [
            vec![((sop as u8) << 4) | vdos.len() as u8],
            vdos.iter().flat_map(|val| val.to_le_bytes()).collect(),
        ]
        .concat();
        let start = Instant::now();
        let rx_status = loop {
            self.bus_dev.read_block(TPS_REG_VDM_RX_STATUS, &mut reply)?;
            // Nothing may come between this check and the one try to submit the VDM.
            self.guard.check(&mut *self.bus_dev)?;
            match self.exec_cmd_once(b"VDMs", &data, VDMS_TIMEOUT) {
                Err(Error::ControllerBusy) if start.elapsed() < CMD_IDLE_TIMEOUT => {
                    thread::sleep(CMD_IDLE_POLL);
                }
                // The controller, or the kernel, did not take it
                Err(
                    err @ (Error::ControllerBusy | Error::TypecController | Error::FeatureMissing),
                ) => return Err(err),
                result => {
                    self.guard.sent.set(true);
                    result?;
                    break reply[0];
                }
            }
        };

        let start = Instant::now();
        loop {
            watch.sample(self.plug_in_dbma());
            self.bus_dev.read_block(TPS_REG_VDM_RX_STATUS, &mut reply)?;
            if reply[0] != rx_status {
                break;
            }
            if start.elapsed() > VDM_REPLY_TIMEOUT {
                error!("Target did not reply to VDM (RX status remained {rx_status:#04x})");
                return Err(Error::VdmReplyTimeout);
            }
            thread::sleep(VDM_REPLY_POLL);
        }

        let reply_header = u32::from_le_bytes(reply[1..5].try_into().unwrap());
        let expected_header = vdos[0] | 0x40;
        if reply_header != expected_header {
            error!(
                "Target rejected VDM: expected reply header {expected_header:#010x}, got {reply_header:#010x}"
            );
            return Err(Error::VdmRejected);
        }

        info!("Target acknowledged VDM (reply header {reply_header:#010x})");
        Ok(())
    }

    fn dven(&mut self, vdos: &[u32]) -> Result<()> {
        let data: Vec<u8> = vdos.iter().flat_map(|val| val.to_le_bytes()).collect();
        self.exec_cmd(b"DVEn", &data)
    }

    pub(crate) fn check_connected(&mut self) -> Result<bool> {
        let mut buf = [0u8; 2];
        self.bus_dev.read_block(TPS_REG_POWER_STATUS, &mut buf)?;
        let power_status = u16::from_le_bytes(buf);
        Ok((power_status & 1) != 0)
    }

    pub(crate) fn dfu(&mut self) -> Result<()> {
        let vdos: [u32; 3] = [0x5ac8012, 0x106, 0x80010000];
        info!("Rebooting target into DFU mode...");
        self.vdms(VdmSopType::SopStar, &vdos)
    }

    pub(crate) fn reboot(&mut self) -> Result<()> {
        let vdos: [u32; 3] = [0x5ac8012, 0x105, 0x80000000];
        info!("Rebooting target into normal mode...");
        let steady = self.plug_before && self.plug() == Some(true) && !self.guard.disturbed.get();
        let mut watch = PlugWatch::default();
        let completed = match self.vdms_watched(VdmSopType::SopStar, &vdos, &mut watch) {
            Err(Error::VdmReplyTimeout) => true,
            Err(Error::ControllerTimeout) => false,
            result => return result,
        };

        // A target that resets at once does not answer.  The proof is that its plug, steady
        // until then, goes away after the controller has sent the VDM.  Linux's partner is
        // none: it is registered anew for other reasons too, and late.
        let start = Instant::now();
        while !watch.gone && start.elapsed() < DEPARTURE_WAIT {
            thread::sleep(Duration::from_millis(10));
            watch.sample(self.plug_in_dbma());
        }
        let plug = if watch.gone {
            "its plug went away"
        } else {
            "its plug was not seen to go away"
        };
        match (completed, watch.gone, steady) {
            (true, true, true) => {
                info!("Target rebooted without answering the VDM: its plug went away");
                Ok(())
            }
            (true, true, false) => Err(Error::Unconfirmed(
                "no reply to the reboot VDM; the plug went away, but it was not steady before \
                 (or this run has rebound or replugged the port)"
                    .to_string(),
            )),
            (true, false, _) => Err(Error::Unconfirmed(format!(
                "no reply to the reboot VDM, and {plug}"
            ))),
            (false, ..) => Err(Error::Unconfirmed(format!(
                "the controller took the reboot VDM but did not complete it, and {plug}"
            ))),
        }
    }

    pub(crate) fn reboot_wait(&mut self) -> Result<()> {
        self.reboot()?;
        info!("Waiting for target connection...");

        /* Match macvdmtool: allow the target one second to reboot, then poll
         * for the fresh contract.  Requiring an observed disconnect races a
         * fast reconnect and misses the early serial/DebugUSB VDM window. */
        thread::sleep(REBOOT_DROP_WAIT);
        let reconnect_start = Instant::now();
        loop {
            if self.check_connected().unwrap_or(false) {
                break;
            }
            thread::sleep(RECONNECT_POLL);
            if reconnect_start.elapsed() > RECONNECT_TIMEOUT {
                error!("Target did not reconnect after reboot");
                return Err(Error::ReconnectTimeout);
            }
        }
        thread::sleep(CONTRACT_SETTLE_WAIT);
        info!("Target reconnected");
        Ok(())
    }

    /// Send the serial or DebugUSB arm.  Right after a reconnect the controller can still be
    /// busy, or not complete the VDM, so it is submitted again for a while.  Each attempt
    /// starts by waiting for CMD1 to go idle, so no fixed delay goes between them.  With
    /// `no_retry`, a VDM the controller took but did not complete is not submitted again: it
    /// may have gone out.
    fn arm(&mut self, vdos: &[u32], no_retry: bool) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.vdms(VdmSopType::SopStar, vdos) {
                Err(Error::ControllerTimeout) if no_retry => {
                    warn!("The controller did not complete the VDM; --no-retry: not resubmitting");
                    return Err(Error::ControllerTimeout);
                }
                Err(Error::ControllerTimeout | Error::ControllerBusy)
                    if start.elapsed() < RECONNECT_TIMEOUT =>
                {
                    info!("VDMs did not complete in time; sending it again");
                }
                result => return result,
            }
        }
    }

    pub(crate) fn serial(&mut self, no_retry: bool) -> Result<()> {
        let vdos: [u32; 2] = [0x5ac8012, 0x1840306];
        info!("Putting target into serial mode...");
        self.arm(&vdos, no_retry)?;
        info!("Putting local end into serial mode... ");
        if self.get_mode()? != TpsMode::Dbma {
            return Err(Error::TypecController);
        }
        self.dven(&vdos[1..2])
    }

    pub(crate) fn debugusb(&mut self, no_retry: bool) -> Result<()> {
        let vdos: [u32; 2] = [0x5ac8012, 0x1824606];
        info!("Putting target into DebugUSB mode...");
        self.arm(&vdos, no_retry)
    }

    pub(crate) fn disconnect(&mut self) -> Result<()> {
        let data: [u8; 1] = [3];
        self.exec_cmd(b"DISC", &data)?;
        Ok(())
    }

    pub(crate) fn reset_controller(
        bus_dev: Box<dyn BusDevice>,
        guard: &'a Guard<'a>,
    ) -> Result<()> {
        let mut device = Self::bare(bus_dev, guard);
        /*
         * Gaid resets the HPM itself.  Submit it directly in APP mode without
         * the normal teardown: the controller is intentionally unavailable
         * while firmware restarts.
         */
        let Some(result) = device.bus_dev.exec_cmd(b"Gaid", &[]) else {
            return device.bus_dev.write_block(TPS_REG_CMD1, b"Gaid");
        };
        match result {
            Err(Error::FeatureMissing) => {
                error!(
                    "This kernel's tipd command node does not accept Gaid, so the controller \
                     was not reset; it takes a kernel that has Gaid in its command list"
                );
                return Err(Error::FeatureMissing);
            }
            /* Submitted; the restart can take the completion with it. */
            Err(Error::ControllerTimeout) => {
                info!("Gaid was submitted, but its completion was not seen");
            }
            result => result?,
        }
        thread::sleep(RESET_WAIT);
        let start = Instant::now();
        while !matches!(device.get_mode(), Ok(TpsMode::App)) {
            if start.elapsed() > RESET_TIMEOUT {
                error!("Controller is not in APP mode after its reset");
                return Err(Error::ControllerTimeout);
            }
            thread::sleep(POLL_WAIT);
        }
        info!("Controller is back in APP mode");
        Ok(())
    }

    /// Take a controller out of the DBMa an earlier session was not able to leave.  The
    /// kernel refuses this for a DBMa it found at its probe, or that somebody else holds.
    pub(crate) fn leave_dbma(bus_dev: Box<dyn BusDevice>, guard: &'a Guard<'a>) -> bool {
        let mut device = Self::bare(bus_dev, guard);
        match device.get_mode() {
            Ok(TpsMode::Dbma) => {
                warn!("Controller is in DBMa mode; leaving it first");
                device.entered_dbma = true;
                device.restore()
            }
            mode => matches!(mode, Ok(TpsMode::App)),
        }
    }

    /// End the session: leave DBMa and lock the controller.  `result` is what the session's
    /// command came to.
    pub(crate) fn finish(mut self, result: Result<()>) -> Result<()> {
        if self.restore() {
            return result;
        }
        Err(Error::StuckInDbma(match result {
            Ok(()) => "the command succeeded".to_string(),
            Err(err) => format!("the command ended with {err}"),
        }))
    }

    /// Whether the controller is out of DBMa.  With CMD1 stuck behind a VDM this takes
    /// several tries.
    fn restore(&mut self) -> bool {
        if !std::mem::take(&mut self.entered_dbma) {
            return true;
        }
        let start = Instant::now();
        while let Err(err) = self.dbma(false).and_then(|()| self.lock(&[0; 4])) {
            if start.elapsed() > RESTORE_TIMEOUT {
                let left = matches!(self.get_mode(), Ok(TpsMode::App));
                warn!("Restoring the controller failed: {err}");
                return left;
            }
            thread::sleep(POLL_WAIT);
        }
        true
    }
}

impl Drop for Device<'_> {
    fn drop(&mut self) {
        if !self.restore() {
            error!("The controller is still in DBMa");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Hpm;
    use crate::testing::{Fake, MINI, OTHER, Reply, World};

    fn guard(fake: &Fake) -> Guard<'_> {
        Guard::new(fake, None, Instant::now() + Duration::from_secs(60))
    }

    fn session(fake: &Fake, reboot: bool) -> Result<()> {
        let guard = guard(fake);
        let mut device = Device::new(fake.open()?, "J700", &guard)?;
        let result = if reboot { device.reboot() } else { Ok(()) };
        device.finish(result)
    }

    const SESSION: [&str; 4] = ["LOCK 007J", "DBMa 1", "DBMa 0", "LOCK \0\0\0\0"];

    #[test]
    fn enters_and_leaves_dbma_from_app_mode() {
        let fake = Fake::new(MINI);
        session(&fake, false).unwrap();
        assert_eq!(fake.world().log, SESSION);
        assert_eq!(&fake.world().mode, b"APP ");
    }

    #[test]
    fn leaves_a_controller_found_in_dbma_alone() {
        let fake = Fake::new(MINI);
        fake.world().mode = *b"DBMa";
        session(&fake, false).unwrap();
        assert!(fake.world().log.is_empty());
        assert_eq!(&fake.world().mode, b"DBMa");
    }

    #[test]
    fn retries_leaving_dbma_and_fails_loudly() {
        let fake = Fake::new(MINI);
        fake.world().dbma_stuck = 3;
        session(&fake, false).unwrap();
        assert_eq!(&fake.world().mode, b"APP ");

        // Even a reboot that worked
        fake.world().dbma_stuck = u32::MAX;
        let result = session(&fake, true);
        assert!(matches!(result, Err(Error::StuckInDbma(what)) if what.contains("succeeded")));
        assert_eq!(&fake.world().mode, b"DBMa");
    }

    #[test]
    fn a_later_run_can_leave_dbma() {
        let fake = Fake::new(MINI);
        fake.world().mode = *b"DBMa";
        assert!(Device::leave_dbma(fake.open().unwrap(), &guard(&fake)));
        assert_eq!(fake.world().log, &SESSION[2..]);
        assert!(Device::leave_dbma(fake.open().unwrap(), &guard(&fake)));
        assert_eq!(fake.world().log.len(), 2);

        fake.world().mode = *b"DBMa";
        fake.world().dbma_stuck = u32::MAX;
        assert!(!Device::leave_dbma(fake.open().unwrap(), &guard(&fake)));
    }

    #[test]
    fn vdms_reads_29_byte_rx_status_register() {
        let fake = Fake::new(MINI);
        session(&fake, true).unwrap();
        assert_eq!(fake.world().rx_reads, [29, 29]);
    }

    /// One VDM in a session of its own, with the receive status register as given.
    fn one_vdm(fake: &Fake) -> Result<()> {
        let guard = guard(fake);
        let mut device = Device::new(fake.open()?, "J700", &guard)?;
        let result = device.vdms(VdmSopType::Sop, &[0x1234_8001, 0x105]);
        device.finish(result)
    }

    #[test]
    fn vdms_accepts_ack_after_rx_sequence_wraps() {
        let fake = Fake::new(MINI);
        fake.world().vdm_rx[0] = u8::MAX;
        one_vdm(&fake).unwrap();
        assert_eq!(fake.world().rx_reads, [29, 29]);
    }

    #[test]
    fn vdms_rejects_a_fresh_reply_for_a_different_command() {
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::WrongHeader);
        assert!(matches!(one_vdm(&fake), Err(Error::VdmRejected)));
    }

    #[test]
    fn vdms_times_out_with_an_ack_from_the_previous_exchange() {
        let fake = Fake::new(MINI);
        fake.world().vdm_rx[1..5].copy_from_slice(&0x1234_8041u32.to_le_bytes());
        fake.world().replies.push_back(Reply::Silent);
        assert!(matches!(one_vdm(&fake), Err(Error::VdmReplyTimeout)));
    }

    /// A reboot VDM without an answer.  The plug is read before LOCK, before the VDM, and
    /// then until it is gone or the time is over.
    fn unanswered(reply: Reply, plug_reads: &[bool]) -> Result<()> {
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(reply);
        fake.world().plug_reads = plug_reads.iter().copied().collect();
        fake.world().plug = *plug_reads.last().unwrap();
        session(&fake, true)
    }

    fn unconfirmed(result: Result<()>, why: &str) {
        match result {
            Err(Error::Unconfirmed(text)) => assert!(text.contains(why), "{text}"),
            result => panic!("{result:?}"),
        }
    }

    #[test]
    fn a_plug_that_goes_away_after_the_vdm_proves_the_reboot() {
        unanswered(Reply::Silent, &[true, true, true, false]).unwrap();
        // ... also when it is back at once
        unanswered(
            Reply::Silent,
            &[true, true, true, false, false, false, true],
        )
        .unwrap();
    }

    #[test]
    fn anything_weaker_is_unconfirmed() {
        let silent = |reads: &[bool], why| unconfirmed(unanswered(Reply::Silent, reads), why);
        silent(&[true], "not seen to go away");
        // Two bad reads are no detach.
        silent(
            &[true, true, true, false, false, true],
            "not seen to go away",
        );
        // Gone before the controller had sent the VDM
        silent(&[true, true, false], "not seen to go away");
        // Not there, or not steady, before
        silent(&[false, true, true, false], "not steady");
        silent(&[true, false, true, false], "not steady");
        silent(&[false], "not seen to go away");

        // Not completed by the controller: whatever the plug does
        unconfirmed(unanswered(Reply::Timeout, &[true]), "did not complete");
        let gone = [true, true, true, false];
        unconfirmed(unanswered(Reply::Timeout, &gone), "did not complete");
    }

    #[test]
    fn a_new_partner_in_linux_is_no_proof() {
        for partner in [None, Some(OTHER)] {
            let fake = Fake::new(MINI);
            fake.world().replies.push_back(Reply::Silent);
            fake.after("VDM reboot", move |world| {
                world.cached = partner;
                world.partner = partner.is_some();
            });
            unconfirmed(session(&fake, true), "not seen to go away");
        }
    }

    #[test]
    fn a_replug_by_somebody_else_is_no_proof() {
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::Silent);
        fake.after("VDM reboot", |world| {
            world.plug_reads.push_back(true);
            world.plug = false;
            world.mode = *b"DISC";
        });
        unconfirmed(session(&fake, true), "not seen to go away");
    }

    #[test]
    fn a_vdm_that_was_not_taken_is_no_reboot() {
        let gone = [true, true, true, false];
        let rejected = unanswered(Reply::Rejected, &gone);
        assert!(matches!(rejected, Err(Error::TypecController)));
        let refused = unanswered(Reply::Nak, &gone);
        assert!(matches!(refused, Err(Error::VdmRejected)));

        let fake = Fake::new(MINI);
        fake.world().replies = vec![Reply::Busy; 1000].into();
        fake.after("busy", |world| world.plug = false);
        assert!(matches!(session(&fake, true), Err(Error::ControllerBusy)));
        assert!(fake.world().vdms().is_empty());
    }

    #[test]
    fn a_busy_controller_is_waited_for() {
        let fake = Fake::new(MINI);
        fake.world().replies = vec![Reply::Busy, Reply::Busy, Reply::Ack].into();
        session(&fake, true).unwrap();
        assert_eq!(fake.world().vdms(), ["reboot"]);
    }

    /// The serial or DebugUSB arm, when the controller does not complete the first VDMs.
    fn arm_after_a_timeout(debugusb: bool, no_retry: bool) -> (Result<()>, Vec<String>) {
        let fake = Fake::new(MINI);
        fake.world().replies.push_back(Reply::Timeout);
        let guard = guard(&fake);
        let result = Device::new(fake.open().unwrap(), "J700", &guard).and_then(|mut device| {
            let result = match debugusb {
                false => device.serial(no_retry),
                true => device.debugusb(no_retry),
            };
            device.finish(result)
        });
        let vdms = fake
            .world()
            .vdms()
            .iter()
            .map(|vdm| vdm.to_string())
            .collect();
        (result, vdms)
    }

    #[test]
    fn an_arm_the_controller_did_not_complete_is_submitted_again() {
        for (debugusb, vdm) in [(false, "serial"), (true, "debugusb")] {
            let (result, vdms) = arm_after_a_timeout(debugusb, false);
            result.unwrap();
            assert_eq!(vdms, [vdm, vdm]);

            // With --no-retry it is not: the first one may have gone out.
            let (result, vdms) = arm_after_a_timeout(debugusb, true);
            assert!(matches!(result, Err(Error::ControllerTimeout)), "{vdm}");
            assert_eq!(vdms, [vdm]);
        }
    }

    #[test]
    fn a_busy_i2c_controller_gets_no_command() {
        let fake = Fake::new(MINI);
        fake.world().raw = true;
        fake.world().cmd1 = *b"VDMs";
        assert!(matches!(session(&fake, true), Err(Error::ControllerBusy)));
        assert!(fake.world().log.is_empty());
    }

    fn reset(setup: impl FnOnce(&mut World)) -> (Result<()>, Vec<String>) {
        let fake = Fake::new(MINI);
        setup(&mut fake.world());
        let result = Device::reset_controller(fake.open().unwrap(), &guard(&fake));
        let log = fake.world().log.clone();
        (result, log)
    }

    #[test]
    fn resets_the_controller() {
        let (result, log) = reset(|_| {});
        result.unwrap();
        assert_eq!(log, ["Gaid"]);

        // The restart took the completion with it
        reset(|world| world.gaid = Some(Error::ControllerTimeout))
            .0
            .unwrap();

        let (result, log) = reset(|world| world.raw = true);
        result.unwrap();
        assert_eq!(log, ["0x08 Gaid"]);
    }

    #[test]
    fn reports_a_reset_the_kernel_or_controller_did_not_do() {
        let gaid = |err| reset(|world| world.gaid = Some(err)).0;
        assert!(matches!(
            gaid(Error::FeatureMissing),
            Err(Error::FeatureMissing)
        ));
        assert!(matches!(
            gaid(Error::ControllerBusy),
            Err(Error::ControllerBusy)
        ));
        for mode in [*b"BOOT", [0xff; 4]] {
            let (result, _) = reset(|world| world.mode = mode);
            assert!(matches!(result, Err(Error::ControllerTimeout)));
        }
    }

    type CommandLog = std::rc::Rc<std::cell::RefCell<Vec<(String, Vec<u8>)>>>;

    /// A register-level transport (like raw i2c): CMD1 completes as soon as it is written,
    /// MODE follows DBMa only after `mode_lag` further reads, and every VDMs is answered.
    struct RegBus {
        cmd1: [u8; 4],
        mode: [u8; 4],
        pending_mode: Option<([u8; 4], usize)>,
        mode_lag: usize,
        rx_status: [u8; 5],
        data1: Vec<u8>,
        log: CommandLog,
    }

    impl RegBus {
        fn new(cmd1: &[u8; 4], mode: &[u8; 4], mode_lag: usize, log: CommandLog) -> Self {
            RegBus {
                cmd1: *cmd1,
                mode: *mode,
                pending_mode: None,
                mode_lag,
                rx_status: [0; 5],
                data1: Vec::new(),
                log,
            }
        }
    }

    impl BusDevice for RegBus {
        fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()> {
            match reg {
                TPS_REG_DATA1 => self.data1 = data.to_vec(),
                TPS_REG_CMD1 => {
                    let data1 = std::mem::take(&mut self.data1);
                    if data == b"DBMa" {
                        let mode = if data1[0] != 0 { *b"DBMa" } else { *b"APP " };
                        self.pending_mode = Some((mode, self.mode_lag));
                    }
                    if data == b"VDMs" {
                        self.rx_status[0] = self.rx_status[0].wrapping_add(1);
                        let header = u32::from_le_bytes(data1[1..5].try_into().unwrap()) | 0x40;
                        self.rx_status[1..5].copy_from_slice(&header.to_le_bytes());
                    }
                    self.log
                        .borrow_mut()
                        .push((String::from_utf8_lossy(data).into_owned(), data1));
                    self.cmd1 = [0; 4];
                }
                _ => return Err(Error::InvalidArgument),
            }
            Ok(())
        }

        fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
            buf.fill(0);
            match reg {
                TPS_REG_CMD1 => buf.copy_from_slice(&self.cmd1),
                TPS_REG_MODE => {
                    if let Some((mode, left)) = self.pending_mode {
                        if left == 0 {
                            self.mode = mode;
                            self.pending_mode = None;
                        } else {
                            self.pending_mode = Some((mode, left - 1));
                        }
                    }
                    buf.copy_from_slice(&self.mode);
                }
                TPS_REG_VDM_RX_STATUS => buf[..5].copy_from_slice(&self.rx_status),
                _ => {}
            }
            Ok(())
        }
    }

    fn commands(log: &CommandLog) -> Vec<String> {
        log.borrow().iter().map(|(cmd, _)| cmd.clone()).collect()
    }

    #[test]
    fn a_stale_invalid_command_in_cmd1_is_idle() {
        let fake = Fake::new(MINI);
        let guard = guard(&fake);
        let log = CommandLog::default();
        let bus = RegBus::new(b"!CMD", b"APP ", 0, log.clone());
        let device = Device::new(Box::new(bus), "J700", &guard).unwrap();
        drop(device);
        assert_eq!(commands(&log), ["LOCK", "DBMa", "DBMa", "LOCK"]);
    }

    #[test]
    fn waits_for_mode_to_follow_dbma() {
        let fake = Fake::new(MINI);
        let guard = guard(&fake);
        let log = CommandLog::default();
        let bus = RegBus::new(&[0; 4], b"APP ", 3, log.clone());
        let mut device = Device::new(Box::new(bus), "J700", &guard).unwrap();
        device.serial(false).unwrap();
        drop(device);
        assert_eq!(
            commands(&log),
            ["LOCK", "DBMa", "VDMs", "DVEn", "DBMa", "LOCK"]
        );
    }

    #[test]
    fn mode_that_never_switches_is_an_error() {
        let fake = Fake::new(MINI);
        let guard = guard(&fake);
        let log = CommandLog::default();
        let bus = RegBus::new(&[0; 4], b"APP ", usize::MAX, log.clone());
        assert!(matches!(
            Device::new(Box::new(bus), "J700", &guard),
            Err(Error::TypecController)
        ));
    }

    /// A command-level transport whose first VDMs misses its budget.
    struct SlowVdmBus {
        inner: RegBus,
        vdms_timeouts: usize,
    }

    impl BusDevice for SlowVdmBus {
        fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()> {
            self.inner.write_block(reg, data)
        }

        fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
            self.inner.read_block(reg, buf)
        }

        fn exec_cmd(&mut self, cmd: &[u8; 4], data: &[u8]) -> Option<Result<()>> {
            if cmd == b"VDMs" && self.vdms_timeouts > 0 {
                self.vdms_timeouts -= 1;
                self.inner
                    .log
                    .borrow_mut()
                    .push(("VDMs-timeout".into(), data.to_vec()));
                return Some(Err(Error::ControllerTimeout));
            }
            let write = self
                .inner
                .write_block(TPS_REG_DATA1, data)
                .and_then(|_| self.inner.write_block(TPS_REG_CMD1, cmd));
            Some(write)
        }
    }

    #[test]
    fn a_vdms_that_misses_its_budget_is_sent_again() {
        let fake = Fake::new(MINI);
        let guard = guard(&fake);
        let log = CommandLog::default();
        let bus = SlowVdmBus {
            inner: RegBus::new(&[0; 4], b"DBMa", 0, log.clone()),
            vdms_timeouts: 2,
        };
        let mut device = Device::new(Box::new(bus), "J700", &guard).unwrap();
        device.debugusb(false).unwrap();
        assert_eq!(commands(&log), ["VDMs-timeout", "VDMs-timeout", "VDMs"]);
    }
}
