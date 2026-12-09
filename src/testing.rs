/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 *
 * A fake HPM with a partner behind it, for the tests.
 */

use crate::cd321x::BusDevice;
use crate::run::Hpm;
use crate::{Error, Result};
use std::cell::{RefCell, RefMut};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const MINI: u32 = 0x74223068;
pub(crate) const OTHER: u32 = 0x73122087;

pub(crate) fn scratch(tag: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("tuxvdmtool-{tag}-{nonce}"))
}

/// What becomes of a VDM.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Reply {
    Ack,
    Nak,
    /// Sent, never answered
    Silent,
    /// Submitted, not completed
    Timeout,
    /// CMD1 not idle, not submitted
    Busy,
    Rejected,
    IoError,
    /// A fresh reply whose header answers some other command
    WrongHeader,
}

type Hook = Box<dyn FnOnce(&mut World)>;

pub(crate) struct World {
    pub(crate) mode: [u8; 4],
    pub(crate) plug: bool,
    /// Plug reads to come, before `plug` holds
    pub(crate) plug_reads: VecDeque<bool>,
    /// The controller's identity register; `None` if it has no such register
    pub(crate) live: Option<Option<u32>>,
    pub(crate) cached: Option<u32>,
    pub(crate) partner: bool,
    pub(crate) typec_state: [u8; 4],
    /// Drives CMD1 through registers, like i2c
    pub(crate) raw: bool,
    pub(crate) cmd1: [u8; 4],
    pub(crate) rebind_drops_dbma: bool,
    /// How many times leaving DBMa fails
    pub(crate) dbma_stuck: u32,
    pub(crate) gaid: Option<Error>,
    /// Results of waiting for DebugUSB; then true
    pub(crate) enumerates: VecDeque<bool>,
    /// What becomes of the VDMs to come; then they are acknowledged
    pub(crate) replies: VecDeque<Reply>,
    /// Run once, right after that log entry
    pub(crate) after: Vec<(&'static str, Hook)>,
    pub(crate) log: Vec<String>,
    pub(crate) rx_reads: Vec<usize>,
    pub(crate) vdm_rx: [u8; 29],
}

impl World {
    fn log(&mut self, entry: &str) {
        self.log.push(entry.to_string());
        if let Some(i) = self.after.iter().position(|(when, _)| *when == entry) {
            self.after.remove(i).1(self);
        }
    }

    pub(crate) fn vdms(&self) -> Vec<&str> {
        let vdms = self.log.iter().filter_map(|e| e.strip_prefix("VDM "));
        vdms.collect()
    }

    fn exec(&mut self, cmd: &[u8; 4], data: &[u8]) -> Result<()> {
        match cmd {
            b"DBMa" => {
                self.log(&format!("DBMa {}", data[0]));
                if data[0] == 0 && self.dbma_stuck > 0 {
                    // Refused, or taken without doing anything
                    self.dbma_stuck -= 1;
                    let busy = self.dbma_stuck.is_multiple_of(2);
                    return if busy {
                        Err(Error::ControllerBusy)
                    } else {
                        Ok(())
                    };
                }
                self.mode = if data[0] != 0 { *b"DBMa" } else { *b"APP " };
            }
            b"VDMs" => return self.vdm(data),
            b"Gaid" => {
                self.log("Gaid");
                return self.gaid.take().map_or(Ok(()), Err);
            }
            b"LOCK" => self.log(&format!("LOCK {}", String::from_utf8_lossy(data))),
            _ => self.log(&String::from_utf8_lossy(cmd)),
        }
        Ok(())
    }

    fn vdm(&mut self, data: &[u8]) -> Result<()> {
        let reply = self.replies.pop_front().unwrap_or(Reply::Ack);
        match reply {
            Reply::Busy => {
                self.log("busy");
                return Err(Error::ControllerBusy);
            }
            Reply::Rejected => return Err(Error::TypecController),
            _ => {}
        }
        let name = match u32::from_le_bytes(data[5..9].try_into().unwrap()) {
            0x105 => "VDM reboot",
            0x106 => "VDM dfu",
            0x1840306 => "VDM serial",
            0x1824606 => "VDM debugusb",
            _ => "VDM ?",
        };
        self.log(name);
        let header = u32::from_le_bytes(data[1..5].try_into().unwrap());
        match reply {
            Reply::Ack => self.vdm_rx[1..5].copy_from_slice(&(header | 0x40).to_le_bytes()),
            Reply::Nak => self.vdm_rx[1..5].copy_from_slice(&(header | 0x80).to_le_bytes()),
            Reply::WrongHeader => {
                self.vdm_rx[1..5].copy_from_slice(&((header | 0x40) ^ 1).to_le_bytes())
            }
            Reply::Timeout => return Err(Error::ControllerTimeout),
            Reply::IoError => return Err(Error::Io(std::io::Error::from_raw_os_error(5))),
            _ => return Ok(()),
        }
        self.vdm_rx[0] = self.vdm_rx[0].wrapping_add(1);
        Ok(())
    }
}

/// An attached Mac on a kernel-tipd HPM in APP mode.
pub(crate) struct Fake(Rc<RefCell<World>>);

impl Fake {
    pub(crate) fn new(product: u32) -> Self {
        Self(Rc::new(RefCell::new(World {
            mode: *b"APP ",
            plug: true,
            plug_reads: VecDeque::new(),
            live: Some(Some(product)),
            cached: Some(product),
            partner: true,
            typec_state: [0; 4],
            raw: false,
            cmd1: [0; 4],
            rebind_drops_dbma: true,
            dbma_stuck: 0,
            gaid: None,
            enumerates: VecDeque::new(),
            replies: VecDeque::new(),
            after: Vec::new(),
            log: Vec::new(),
            rx_reads: Vec::new(),
            vdm_rx: [0; 29],
        })))
    }

    pub(crate) fn world(&self) -> RefMut<'_, World> {
        self.0.borrow_mut()
    }

    pub(crate) fn after(&self, entry: &'static str, hook: impl FnOnce(&mut World) + 'static) {
        self.world().after.push((entry, Box::new(hook)));
    }
}

impl Hpm for Fake {
    fn name(&self) -> String {
        "2-0c".to_string()
    }
    fn open(&self) -> Result<Box<dyn BusDevice>> {
        Ok(Box::new(Fake(self.0.clone())))
    }
    fn has_partner(&self) -> bool {
        self.world().partner
    }
    fn cached_product(&self) -> Option<u32> {
        self.world().cached
    }
    fn rebind(&self) -> Result<()> {
        self.world().log("rebind");
        Ok(())
    }
    fn rebind_drops_dbma(&self) -> bool {
        self.world().rebind_drops_dbma
    }
    fn replug(&self, _seconds: u8) -> std::io::Result<()> {
        self.world().log("replug");
        Ok(())
    }
    fn wait_for_debugusb(&self) -> Result<bool> {
        Ok(self.world().enumerates.pop_front().unwrap_or(true))
    }
}

impl BusDevice for Fake {
    fn write_block(&mut self, reg: u8, data: &[u8]) -> Result<()> {
        if !self.world().raw {
            return Err(Error::FeatureMissing);
        }
        let entry = format!("{reg:#04x} {}", String::from_utf8_lossy(data));
        self.world().log(&entry);
        Ok(())
    }

    fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
        let mut world = self.world();
        buf.fill(0);
        match reg {
            0x03 => buf.copy_from_slice(&world.mode),
            0x08 => buf.copy_from_slice(&world.cmd1),
            0x1a => {
                buf[0] = world.plug_reads.pop_front().unwrap_or(world.plug).into();
            }
            0x3f => buf[0] = 1,
            0x48 => {
                let product = world.live.ok_or(Error::I2C)?.unwrap_or(0);
                buf[9..13].copy_from_slice(&product.to_le_bytes());
            }
            0x4d => {
                world.rx_reads.push(buf.len());
                buf.copy_from_slice(&world.vdm_rx);
            }
            0x69 => buf.copy_from_slice(&world.typec_state),
            _ => {}
        }
        Ok(())
    }

    fn exec_cmd(&mut self, cmd: &[u8; 4], data: &[u8]) -> Option<Result<()>> {
        let mut world = self.world();
        (!world.raw).then(|| world.exec(cmd, data))
    }
}
