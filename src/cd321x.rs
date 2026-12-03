/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 */

use crate::partner::plug_present;
use crate::{Error, Result};
use log::{error, info};
use std::{
    str::FromStr,
    thread,
    time::{Duration, Instant},
};

pub(crate) trait BusDevice {
    fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()>;
    fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()>;

    /// Run a whole 4CC command (DATA1 + CMD1 + completion) if the transport does that
    /// itself, as the kernel tipd driver does.  `None` means the transport only moves
    /// register contents and `Device` drives CMD1 through `read_block`/`write_block`.
    fn exec_cmd(&mut self, _cmd_tag: &[u8; 4], _in_data: &[u8]) -> Option<Result<()>> {
        None
    }
}

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_WAIT: Duration = Duration::from_millis(100);
const RECONNECT_WAIT: Duration = Duration::from_secs(1);
const CMD_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

const TPS_REG_MODE: u8 = 0x03;
const TPS_REG_CMD1: u8 = 0x08;
const TPS_REG_DATA1: u8 = 0x09;
const TPS_REG_POWER_STATUS: u8 = 0x3f;
const TPS_REG_VDM_RX_STATUS: u8 = 0x4d;
// 1 RX status/sequence byte + up to 7 4-byte VDOs (USB PD max VDM payload).
const TPS_REG_VDM_RX_STATUS_LEN: usize = 1 + 7 * 4;

/* The test suite has no partner to wait for */
const VDM_REPLY_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });
/// How long a target that did not answer a reboot VDM gets to leave the port.
const DEPARTURE_WAIT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 3000 });
const DEPARTURE_POLL: Duration = Duration::from_millis(50);
/// Reads without a plug in a row that mean the partner is gone.
const DEPARTURE_READS: u32 = 3;
/// The controller restarts within this time, so its mode says something afterwards.
const RESET_WAIT: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1500 });
const RESET_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 5000 });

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

/// The partner as the controller and Linux see it.
#[derive(Clone, Copy)]
struct Attachment {
    plug: Option<bool>,
    partner: Option<u64>,
}

pub(crate) struct Device {
    bus_dev: Box<dyn BusDevice>,
    key: Vec<u8>,
    /// Linux' partner on this controller: a different number after a fresh attach,
    /// `None` without a partner.
    partner: Box<dyn Fn() -> Option<u64>>,
    skip_shutdown: bool,
    /// This session unlocked the controller and entered DBMa, so it has to leave
    /// it again.  A controller found in DBMa (e.g. a boot loader keeping Apple
    /// Debug USB armed on it) is left exactly as it was.
    entered_dbma: bool,
}

impl Device {
    pub(crate) fn new_for_reset(bus_dev: Box<dyn BusDevice>, code: String) -> Self {
        Self {
            bus_dev,
            key: code.into_bytes().into_iter().rev().collect::<Vec<u8>>(),
            partner: Box::new(|| None),
            skip_shutdown: true,
            entered_dbma: false,
        }
    }

    /// Watch Linux' view of the partner as well as the controller's.
    pub(crate) fn watch_partner(&mut self, partner: Box<dyn Fn() -> Option<u64>>) {
        self.partner = partner;
    }

    pub(crate) fn new(bus_dev: Box<dyn BusDevice>, code: String) -> Result<Self> {
        let mut device = Self {
            bus_dev,
            key: code.into_bytes().into_iter().rev().collect::<Vec<u8>>(),
            partner: Box::new(|| None),
            skip_shutdown: false,
            entered_dbma: false,
        };
        match device.get_mode()? {
            TpsMode::App => {
                device.lock(device.key.clone().as_slice())?;
                device.entered_dbma = true;
                device.dbma(true)?;
            }
            TpsMode::Dbma => {
                info!("Controller already in DBMa mode; using it and leaving it in DBMa");
            }
            _ => return Err(Error::TypecController),
        }

        Ok(device)
    }

    fn exec_cmd(&mut self, cmd_tag: &[u8; 4], in_data: &[u8]) -> Result<()> {
        self.exec_cmd_with_timing(cmd_tag, in_data, Duration::from_secs(1), Duration::ZERO)
    }

    fn exec_cmd_with_timing(
        &mut self,
        cmd_tag: &[u8; 4],
        in_data: &[u8],
        cmd_timeout: Duration,
        res_delay: Duration,
    ) -> Result<()> {
        // A transport that executes commands itself owns CMD1 and its timeouts.
        if let Some(result) = self.bus_dev.exec_cmd(cmd_tag, in_data) {
            result?;
            thread::sleep(res_delay);
            return Ok(());
        }

        // First: wait for CMD1 to become idle.  During a reconnect the PD
        // controller can still be finishing its own VDM traffic; treating
        // that normal transient as a hard error loses the early boot window.
        let idle_start = Instant::now();
        loop {
            let mut status_buf = [0u8; 4];
            self.bus_dev.read_block(TPS_REG_CMD1, &mut status_buf)?;
            let val = u32::from_le_bytes(status_buf);
            if val == 0 {
                break;
            }
            if is_invalid_cmd(val) {
                info!("Invalid Command");
                return Err(Error::TypecController);
            }
            if idle_start.elapsed() > CMD_IDLE_TIMEOUT {
                info!("Busy Check Timed Out with VAL = {val:#x}");
                return Err(Error::ControllerBusy);
            }
            thread::sleep(Duration::from_millis(10));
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
        thread::sleep(res_delay);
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
        let expected = if debug { TpsMode::Dbma } else { TpsMode::App };
        if self.get_mode()? != expected {
            return Err(Error::TypecController);
        }
        Ok(())
    }

    fn vdms(&mut self, sop: VdmSopType, vdos: &[u32]) -> Result<()> {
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
        self.bus_dev.read_block(TPS_REG_VDM_RX_STATUS, &mut reply)?;
        let rx_status = reply[0];
        let data = [
            vec![((sop as u8) << 4) | vdos.len() as u8],
            vdos.iter().flat_map(|val| val.to_le_bytes()).collect(),
        ]
        .concat();
        self.exec_cmd_with_timing(b"VDMs", &data, Duration::from_millis(200), Duration::ZERO)?;

        let start = Instant::now();
        loop {
            self.bus_dev.read_block(TPS_REG_VDM_RX_STATUS, &mut reply)?;
            if reply[0] != rx_status {
                break;
            }
            if start.elapsed() > VDM_REPLY_TIMEOUT {
                error!("Target did not reply to VDM (RX status remained {rx_status:#04x})");
                return Err(Error::VdmReplyTimeout);
            }
            thread::sleep(Duration::from_millis(10));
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
        let before = self.attachment();
        info!("Rebooting target into normal mode...");
        match self.vdms(VdmSopType::SopStar, &vdos) {
            Err(
                err @ (Error::ControllerBusy | Error::ControllerTimeout | Error::VdmReplyTimeout),
            ) => match self.departure(before) {
                Some(how) => {
                    info!(
                        "Taken as rebooted: the VDM had no answer ({err:?}), but the partner {how}"
                    );
                    Ok(())
                }
                None => Err(err),
            },
            result => result,
        }
    }

    fn attachment(&mut self) -> Attachment {
        Attachment {
            plug: plug_present(&mut *self.bus_dev),
            partner: (self.partner)(),
        }
    }

    /// Whether the partner that was attached `before` a command left because of it.
    ///
    /// A target that resets right away takes the VDM with it: the controller never
    /// completes the command, or no reply comes.  Either its partner is gone then,
    /// or it has attached again by the time the command timed out.
    fn departure(&mut self, before: Attachment) -> Option<&'static str> {
        let start = Instant::now();
        let mut unplugged = 0;
        loop {
            let now = self.attachment();
            match (before.partner, now.partner) {
                (Some(_), None) => return Some("went away"),
                (Some(old), Some(new)) if old != new => return Some("came back as a fresh attach"),
                _ => {}
            }
            if before.plug == Some(true) && now.plug == Some(false) {
                unplugged += 1;
            } else {
                unplugged = 0;
            }
            if unplugged >= DEPARTURE_READS {
                return Some("went away");
            }
            if start.elapsed() > DEPARTURE_WAIT {
                return None;
            }
            thread::sleep(DEPARTURE_POLL);
        }
    }

    pub(crate) fn reboot_wait(&mut self) -> Result<()> {
        self.reboot()?;
        info!("Waiting for target connection...");

        /* Match macvdmtool: allow the target one second to reboot, then poll
         * for the fresh contract.  Requiring an observed disconnect races a
         * fast reconnect and misses the early serial/DebugUSB VDM window. */
        thread::sleep(RECONNECT_WAIT);
        let reconnect_start = Instant::now();
        loop {
            if self.check_connected().unwrap_or(false) {
                break;
            }
            thread::sleep(POLL_WAIT);
            if reconnect_start.elapsed() > RECONNECT_TIMEOUT {
                error!("Target did not reconnect after reboot");
                return Err(Error::ReconnectTimeout);
            }
        }
        thread::sleep(RECONNECT_WAIT);
        info!("Target reconnected");
        Ok(())
    }

    pub(crate) fn serial(&mut self) -> Result<()> {
        let vdos: [u32; 2] = [0x5ac8012, 0x1840306];
        info!("Putting target into serial mode...");
        let start = Instant::now();
        loop {
            match self.vdms(VdmSopType::SopStar, &vdos) {
                Ok(()) => break,
                Err(Error::ControllerTimeout | Error::ControllerBusy)
                    if start.elapsed() < RECONNECT_TIMEOUT =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        }
        info!("Putting local end into serial mode... ");
        if self.get_mode()? != TpsMode::Dbma {
            return Err(Error::TypecController);
        }
        self.dven(&vdos[1..2])
    }

    pub(crate) fn debugusb(&mut self) -> Result<()> {
        let vdos: [u32; 2] = [0x5ac8012, 0x1824606];
        info!("Putting target into DebugUSB mode...");
        let start = Instant::now();
        loop {
            match self.vdms(VdmSopType::SopStar, &vdos) {
                Ok(()) => return Ok(()),
                Err(Error::ControllerTimeout | Error::ControllerBusy)
                    if start.elapsed() < RECONNECT_TIMEOUT =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub(crate) fn disconnect(&mut self) -> Result<()> {
        let data: [u8; 1] = [3];
        self.exec_cmd(b"DISC", &data)?;
        Ok(())
    }

    pub(crate) fn reset_controller_nowait(&mut self) -> Result<()> {
        self.skip_shutdown = true;
        /* A transport that executes commands itself has to know this one. */
        if let Some(result) = self.bus_dev.exec_cmd(b"Gaid", &[]) {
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
            return self.wait_for_app_mode();
        }
        /*
         * Gaid resets the HPM itself.  Submit it directly in APP mode without
         * polling or running the normal Drop teardown: the I2C endpoint is
         * intentionally unavailable while firmware restarts.
         */
        self.bus_dev.write_block(TPS_REG_CMD1, b"Gaid")
    }

    fn wait_for_app_mode(&mut self) -> Result<()> {
        thread::sleep(RESET_WAIT);
        let start = Instant::now();
        loop {
            if matches!(self.get_mode(), Ok(TpsMode::App)) {
                info!("Controller is back in APP mode");
                return Ok(());
            }
            if start.elapsed() > RESET_TIMEOUT {
                error!("Controller is not in APP mode after its reset");
                return Err(Error::ControllerTimeout);
            }
            thread::sleep(POLL_WAIT);
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.skip_shutdown || !self.entered_dbma {
            return;
        }
        let lock: [u8; 4] = [0, 0, 0, 0];
        let _ = self.dbma(false);
        let _ = self.lock(&lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    type Mode = Rc<RefCell<[u8; 4]>>;
    type CommandLog = Rc<RefCell<Vec<(String, Vec<u8>)>>>;

    /// A command-level transport (like the kernel tipd interface) that records commands
    /// and models MODE for LOCK/DBMa.
    struct MockBus {
        mode: Mode,
        log: CommandLog,
        vdm_rx: Rc<RefCell<[u8; TPS_REG_VDM_RX_STATUS_LEN]>>,
        vdm_rx_reads: Rc<RefCell<Vec<usize>>>,
    }

    impl BusDevice for MockBus {
        fn write_block(&mut self, _reg: u8, _data: &[u8]) -> Result<()> {
            Err(Error::FeatureMissing)
        }

        fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
            buf.fill(0);
            if reg == TPS_REG_MODE {
                buf.copy_from_slice(&*self.mode.borrow());
            } else if reg == TPS_REG_VDM_RX_STATUS {
                self.vdm_rx_reads.borrow_mut().push(buf.len());
                if buf.len() > TPS_REG_VDM_RX_STATUS_LEN {
                    return Err(Error::Io(std::io::Error::from_raw_os_error(5)));
                }
                buf.copy_from_slice(&self.vdm_rx.borrow()[..buf.len()]);
            }
            Ok(())
        }

        fn exec_cmd(&mut self, cmd: &[u8; 4], data: &[u8]) -> Option<Result<()>> {
            if cmd == b"DBMa" {
                *self.mode.borrow_mut() = if data[0] != 0 { *b"DBMa" } else { *b"APP " };
            } else if cmd == b"VDMs" && data.len() >= 5 {
                let mut rx = self.vdm_rx.borrow_mut();
                rx[0] = rx[0].wrapping_add(1);
                let header = u32::from_le_bytes(data[1..5].try_into().unwrap()) | 0x40;
                rx[1..5].copy_from_slice(&header.to_le_bytes());
            }
            self.log
                .borrow_mut()
                .push((String::from_utf8_lossy(cmd).into_owned(), data.to_vec()));
            Some(Ok(()))
        }
    }

    fn mock_bus(mode: &[u8; 4]) -> (MockBus, Mode, CommandLog, Rc<RefCell<Vec<usize>>>) {
        let mode = Rc::new(RefCell::new(*mode));
        let log = Rc::new(RefCell::new(Vec::new()));
        let vdm_rx = Rc::new(RefCell::new([0u8; TPS_REG_VDM_RX_STATUS_LEN]));
        let vdm_rx_reads = Rc::new(RefCell::new(Vec::new()));
        let bus = MockBus {
            mode: mode.clone(),
            log: log.clone(),
            vdm_rx,
            vdm_rx_reads: vdm_rx_reads.clone(),
        };
        (bus, mode, log, vdm_rx_reads)
    }

    fn session(mode: &[u8; 4]) -> (Mode, CommandLog) {
        let (bus, mode, log, _) = mock_bus(mode);
        let device = Device::new(Box::new(bus), "J700".to_string()).unwrap();
        drop(device);
        (mode, log)
    }

    #[test]
    fn enters_and_leaves_dbma_from_app_mode() {
        let (mode, log) = session(b"APP ");
        assert_eq!(
            *log.borrow(),
            vec![
                ("LOCK".to_string(), b"007J".to_vec()),
                ("DBMa".to_string(), vec![1]),
                ("DBMa".to_string(), vec![0]),
                ("LOCK".to_string(), vec![0, 0, 0, 0]),
            ]
        );
        assert_eq!(&*mode.borrow(), b"APP ");
    }

    #[test]
    fn leaves_a_controller_found_in_dbma_alone() {
        let (mode, log) = session(b"DBMa");
        assert!(log.borrow().is_empty());
        assert_eq!(&*mode.borrow(), b"DBMa");
    }

    #[test]
    fn vdms_reads_29_byte_rx_status_register() {
        let (bus, _, _, vdm_rx_reads) = mock_bus(b"APP ");
        let mut device = Device::new(Box::new(bus), "J713".to_string()).unwrap();
        device.reboot().unwrap();
        assert_eq!(*vdm_rx_reads.borrow(), vec![29, 29]);
    }

    /// The target and its port, as a reboot VDM changes them.
    #[derive(Default)]
    struct World {
        plug: bool,
        partner: Option<u64>,
        /// What "VDMs" returns; `None` with `silent` is a VDM nobody answers.
        vdm_error: Option<Error>,
        silent: bool,
        after_vdm: Option<(bool, Option<u64>)>,
        /// Status reads without a plug left before it is back (a glitch).
        glitches: u32,
        gaid: Option<Error>,
        mode_after_gaid: Option<[u8; 4]>,
        vdms: u32,
    }

    struct TargetBus {
        inner: MockBus,
        world: Rc<RefCell<World>>,
    }

    impl BusDevice for TargetBus {
        fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()> {
            self.inner.write_block(reg, data)
        }

        fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
            if reg == 0x1a {
                let mut world = self.world.borrow_mut();
                let mut plug = world.plug;
                if world.vdms > 0 && world.glitches > 0 {
                    world.glitches -= 1;
                    plug = false;
                }
                buf.fill(0);
                buf[0] = plug.into();
                return Ok(());
            }
            self.inner.read_block(reg, buf)
        }

        fn exec_cmd(&mut self, cmd: &[u8; 4], data: &[u8]) -> Option<Result<()>> {
            let mut world = self.world.borrow_mut();
            match cmd {
                b"VDMs" => {
                    world.vdms += 1;
                    if let Some((plug, partner)) = world.after_vdm {
                        world.plug = plug;
                        world.partner = partner;
                    }
                    if let Some(err) = world.vdm_error.take() {
                        return Some(Err(err));
                    }
                    if world.silent {
                        return Some(Ok(()));
                    }
                }
                b"Gaid" => {
                    if let Some(mode) = world.mode_after_gaid {
                        *self.inner.mode.borrow_mut() = mode;
                    }
                    if let Some(err) = world.gaid.take() {
                        return Some(Err(err));
                    }
                }
                _ => {}
            }
            drop(world);
            self.inner.exec_cmd(cmd, data)
        }
    }

    fn target(world: World) -> (Device, Rc<RefCell<World>>, CommandLog) {
        let (inner, _, log, _) = mock_bus(b"APP ");
        let world = Rc::new(RefCell::new(world));
        let bus = TargetBus {
            inner,
            world: world.clone(),
        };
        let mut device = Device::new(Box::new(bus), "J714".to_string()).unwrap();
        let view = world.clone();
        device.watch_partner(Box::new(move || view.borrow().partner));
        (device, world, log)
    }

    fn attached() -> World {
        World {
            plug: true,
            partner: Some(100),
            ..Default::default()
        }
    }

    fn unanswered() -> [World; 3] {
        [
            World {
                vdm_error: Some(Error::ControllerBusy),
                ..attached()
            },
            World {
                vdm_error: Some(Error::ControllerTimeout),
                ..attached()
            },
            World {
                silent: true,
                ..attached()
            },
        ]
    }

    fn is_unanswered(result: Result<()>) -> bool {
        matches!(
            result,
            Err(Error::ControllerBusy | Error::ControllerTimeout | Error::VdmReplyTimeout)
        )
    }

    #[test]
    fn reboot_succeeds_when_the_partner_leaves_without_an_answer() {
        /* gone in both views, only in Linux, only in the controller, fresh attach */
        for after in [
            (false, None),
            (true, None),
            (false, Some(100)),
            (true, Some(101)),
        ] {
            for mut world in unanswered() {
                world.after_vdm = Some(after);
                let (mut device, world, _) = target(world);
                device.reboot().unwrap();
                assert_eq!(world.borrow().vdms, 1, "one VDM only");
            }
        }
    }

    #[test]
    fn reboot_fails_when_the_partner_stays_attached() {
        for world in unanswered() {
            let (mut device, _, _) = target(world);
            assert!(is_unanswered(device.reboot()));
        }
        /* Timeouts keep telling whether the command was submitted */
        let [busy, timeout, silent] = unanswered();
        assert!(matches!(
            target(busy).0.reboot(),
            Err(Error::ControllerBusy)
        ));
        assert!(matches!(
            target(timeout).0.reboot(),
            Err(Error::ControllerTimeout)
        ));
        assert!(matches!(
            target(silent).0.reboot(),
            Err(Error::VdmReplyTimeout)
        ));
    }

    #[test]
    fn reboot_fails_without_a_partner_to_leave() {
        for mut world in unanswered() {
            world.plug = false;
            world.partner = None;
            /* A partner that shows up later is no proof of a reboot */
            world.after_vdm = Some((true, Some(1)));
            let (mut device, _, _) = target(world);
            assert!(is_unanswered(device.reboot()));
        }
    }

    #[test]
    fn a_single_bad_status_read_is_no_departure() {
        for mut world in unanswered() {
            world.glitches = DEPARTURE_READS - 1;
            let (mut device, _, _) = target(world);
            assert!(is_unanswered(device.reboot()));
        }
    }

    #[test]
    fn a_rejected_reboot_vdm_is_a_failure_even_if_the_partner_leaves() {
        let (mut device, _, _) = target(World {
            vdm_error: Some(Error::TypecController),
            after_vdm: Some((false, None)),
            ..attached()
        });
        assert!(matches!(device.reboot(), Err(Error::TypecController)));
    }

    #[test]
    fn other_vdms_do_not_take_a_departure_for_success() {
        let (mut device, _, _) = target(World {
            silent: true,
            after_vdm: Some((false, None)),
            ..attached()
        });
        assert!(matches!(device.dfu(), Err(Error::VdmReplyTimeout)));
    }

    fn reset(
        gaid: Option<Error>,
        mode: [u8; 4],
        after: Option<[u8; 4]>,
    ) -> (Result<()>, Vec<String>) {
        let (inner, _, log, _) = mock_bus(&mode);
        let bus = TargetBus {
            inner,
            world: Rc::new(RefCell::new(World {
                gaid,
                mode_after_gaid: after,
                ..Default::default()
            })),
        };
        let mut device = Device::new_for_reset(Box::new(bus), "J714".to_string());
        let result = device.reset_controller_nowait();
        drop(device);
        let commands = log.borrow().iter().map(|(cmd, _)| cmd.clone()).collect();
        (result, commands)
    }

    #[test]
    fn resets_the_controller_through_the_kernel_when_it_accepts_gaid() {
        let (result, commands) = reset(None, *b"APP ", None);
        result.unwrap();
        assert_eq!(commands, ["Gaid"]);

        /* The restart took the completion with it */
        let (result, commands) = reset(Some(Error::ControllerTimeout), *b"APP ", None);
        result.unwrap();
        assert!(commands.is_empty());
    }

    #[test]
    fn reports_a_reset_the_kernel_or_controller_did_not_do() {
        let (result, commands) = reset(Some(Error::FeatureMissing), *b"APP ", None);
        assert!(matches!(result, Err(Error::FeatureMissing)));
        assert!(commands.is_empty());

        let (result, _) = reset(Some(Error::ControllerBusy), *b"APP ", None);
        assert!(matches!(result, Err(Error::ControllerBusy)));

        let (result, _) = reset(None, *b"APP ", Some(*b"BOOT"));
        assert!(matches!(result, Err(Error::ControllerTimeout)));

        let (result, _) = reset(None, *b"APP ", Some([0xff; 4]));
        assert!(matches!(result, Err(Error::ControllerTimeout)));
    }

    /// A transport that only moves registers, like i2c.
    struct RawBus(CommandLog);

    impl BusDevice for RawBus {
        fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()> {
            self.0
                .borrow_mut()
                .push((format!("{reg:#04x}"), data.to_vec()));
            Ok(())
        }

        fn read_block(&mut self, _reg: u8, _buf: &mut [u8]) -> Result<()> {
            Err(Error::I2C)
        }
    }

    #[test]
    fn resets_an_i2c_controller_with_one_register_write() {
        let log: CommandLog = Rc::default();
        let mut device = Device::new_for_reset(Box::new(RawBus(log.clone())), "J414".to_string());
        device.reset_controller_nowait().unwrap();
        drop(device);
        assert_eq!(*log.borrow(), vec![("0x08".to_string(), b"Gaid".to_vec())]);
    }
}
