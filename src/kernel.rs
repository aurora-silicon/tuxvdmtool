/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 *
 * Controller access through the kernel tipd driver's debugfs interface,
 * /sys/kernel/debug/usb/tipd/<device>/{command,regs}.  This reaches
 * controllers that are not on an i2c bus userspace can open (SN201202x on
 * SPMI, M3 and later) and runs every command under the driver's lock instead
 * of racing it on the bus.
 *
 *   command  write: 4CC + DATA1 bytes, executed whole by the driver
 *            (LOCK, DBMa, VDMs, DVEn, DISC, and Gaid on kernels that list
 *            it); read: resulting DATA1
 *   regs     pread() with the register as offset, at most 64 bytes
 *   replug   write: seconds (1..10) to disconnect the port for; only on
 *            ports the driver can replug
 */

use crate::cd321x::BusDevice;
use crate::partner::{Attach, ReplugPort, has_typec_partner, plug_present};
use crate::{Error, Result};
use log::{debug, error};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const TIPD_DEBUGFS_ROOT: &str = "/sys/kernel/debug/usb/tipd";
const MAX_BLOCK: usize = 64;
/* Same budget the register-level path gives a busy CMD1 */
const CMD_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct KernelBusDevice {
    name: String,
    command: File,
    regs: File,
}

impl KernelBusDevice {
    pub(crate) fn open(name: &str) -> Result<KernelBusDevice> {
        Self::open_in(Path::new(TIPD_DEBUGFS_ROOT), name)
    }

    fn open_in(root: &Path, name: &str) -> Result<KernelBusDevice> {
        let dir = root.join(name);
        let command = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("command"))
            .map_err(Error::Io)?;
        let regs = File::open(dir.join("regs")).map_err(Error::Io)?;
        Ok(KernelBusDevice {
            name: name.to_string(),
            command,
            regs,
        })
    }
}

/// Whether the kernel offers the tipd debugfs interface for `name` (a device name such as `0-0c`).
pub(crate) fn has_interface(name: &str) -> bool {
    has_interface_in(Path::new(TIPD_DEBUGFS_ROOT), name)
}

fn has_interface_in(root: &Path, name: &str) -> bool {
    root.join(name).join("command").exists()
}

/// All controllers with a tipd debugfs interface, sorted by device name.
pub(crate) fn list_devices() -> Vec<String> {
    list_devices_in(Path::new(TIPD_DEBUGFS_ROOT))
}

fn list_devices_in(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().join("command").exists())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect();
    names.sort();
    names
}

/// The sysfs device behind a tipd debugfs directory.  The directory is named after the
/// device (dev_name()), which is unique within its bus; SPMI is checked first because
/// that is the bus this interface exists for.
pub(crate) fn sysfs_device(name: &str) -> Option<PathBuf> {
    sysfs_device_in(Path::new("/sys/bus"), name)
}

fn sysfs_device_in(sys_bus: &Path, name: &str) -> Option<PathBuf> {
    ["spmi", "i2c"]
        .iter()
        .map(|bus| sys_bus.join(bus).join("devices").join(name))
        .find(|path| path.exists())
}

/// A port the kernel can replug.  Only the selected HPM's own nodes are used.
pub(crate) struct KernelReplugPort {
    node: PathBuf,
    device: PathBuf,
    bus: Option<Box<dyn BusDevice>>,
}

impl KernelReplugPort {
    /// `device` is the HPM's sysfs device, `bus` its registers.  `None` if the kernel has no
    /// replug node for it.
    pub(crate) fn open(device: &Path, bus: Option<Box<dyn BusDevice>>) -> Option<Self> {
        Self::open_in(Path::new(TIPD_DEBUGFS_ROOT), device, bus)
    }

    fn open_in(root: &Path, device: &Path, bus: Option<Box<dyn BusDevice>>) -> Option<Self> {
        let node = root.join(device.file_name()?).join("replug");
        node.exists().then(|| Self {
            node,
            device: device.to_path_buf(),
            bus,
        })
    }
}

impl ReplugPort for KernelReplugPort {
    fn replug(&mut self, seconds: u8) -> std::io::Result<()> {
        OpenOptions::new()
            .write(true)
            .open(&self.node)?
            .write_all(seconds.to_string().as_bytes())
    }

    fn attach(&mut self) -> Attach {
        if has_typec_partner(&self.device) {
            return Attach::Partner;
        }
        let plug = self.bus.as_mut().and_then(|bus| plug_present(&mut **bus));
        if plug == Some(true) {
            Attach::Plug
        } else {
            Attach::None
        }
    }
}

fn map_errno(err: std::io::Error) -> Error {
    match err.raw_os_error() {
        Some(libc_errno::ETIMEDOUT) => Error::ControllerTimeout,
        Some(libc_errno::EINVAL) | Some(libc_errno::EPERM) => Error::TypecController,
        Some(libc_errno::EOPNOTSUPP) => Error::FeatureMissing,
        _ => Error::Io(err),
    }
}

/* errno values of Linux on all architectures this tool runs on */
mod libc_errno {
    pub(super) const EPERM: i32 = 1;
    pub(super) const EBUSY: i32 = 16;
    pub(super) const EINVAL: i32 = 22;
    pub(super) const ETIMEDOUT: i32 = 110;
    pub(super) const EOPNOTSUPP: i32 = 95;
}

impl BusDevice for KernelBusDevice {
    fn write_block(&mut self, reg: u8, _data: &[u8]) -> Result<()> {
        error!(
            "Raw register writes (register {reg:#04x}) are not available through the kernel tipd interface"
        );
        Err(Error::FeatureMissing)
    }

    fn read_block(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() || buf.len() > MAX_BLOCK {
            return Err(Error::InvalidArgument);
        }
        self.regs.read_exact_at(buf, reg.into()).map_err(Error::Io)
    }

    fn exec_cmd(&mut self, cmd: &[u8; 4], data: &[u8]) -> Option<Result<()>> {
        Some(self.exec(cmd, data))
    }
}

impl KernelBusDevice {
    fn exec(&mut self, cmd: &[u8; 4], data: &[u8]) -> Result<()> {
        if data.len() > MAX_BLOCK {
            return Err(Error::InvalidArgument);
        }
        let request = [cmd.as_slice(), data].concat();
        let start = Instant::now();
        loop {
            /* One write() is one command: the driver rejects partial requests. */
            match self.command.write(&request) {
                Ok(n) if n == request.len() => break,
                Ok(n) => {
                    error!("Short write of {n}/{} bytes to tipd command", request.len());
                    return Err(Error::Io(ErrorKind::WriteZero.into()));
                }
                Err(err) if err.raw_os_error() == Some(libc_errno::EBUSY) => {
                    /* CMD1 still busy, e.g. the controller finishing its own VDM traffic */
                    if start.elapsed() > CMD_IDLE_TIMEOUT {
                        debug!(
                            "{}: CMD1 stayed busy, {} was not sent",
                            self.name,
                            String::from_utf8_lossy(cmd)
                        );
                        return Err(Error::ControllerBusy);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    debug!(
                        "{}: {} failed: {err}",
                        self.name,
                        String::from_utf8_lossy(cmd)
                    );
                    return Err(map_errno(err));
                }
            }
        }

        let mut result = [0u8; 1];
        if self.command.read_exact_at(&mut result, 0).is_ok() {
            debug!(
                "{}: {} result {:#04x}",
                self.name,
                String::from_utf8_lossy(cmd),
                result[0]
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partner::{partner_product, replug_until_attached};
    use crate::scratch;

    #[test]
    fn lists_only_directories_with_a_command_file() {
        let root = scratch("tipd");
        for name in ["1-0a", "0-0c"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("command"), b"").unwrap();
        }
        fs::create_dir_all(root.join("stale")).unwrap();

        assert_eq!(list_devices_in(&root), vec!["0-0c", "1-0a"]);
        assert!(has_interface_in(&root, "0-0c"));
        assert!(!has_interface_in(&root, "stale"));
        assert!(list_devices_in(&root.join("missing")).is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_the_spmi_device_before_i2c() {
        let root = scratch("bus");
        fs::create_dir_all(root.join("spmi/devices/0-0c")).unwrap();
        fs::create_dir_all(root.join("i2c/devices/1-0038")).unwrap();

        assert_eq!(
            sysfs_device_in(&root, "0-0c"),
            Some(root.join("spmi/devices/0-0c"))
        );
        assert_eq!(
            sysfs_device_in(&root, "1-0038"),
            Some(root.join("i2c/devices/1-0038"))
        );
        assert_eq!(sysfs_device_in(&root, "2-0a"), None);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_registers_at_their_offset_and_refuses_writes() {
        let root = scratch("regs");
        let dir = root.join("0-0c");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("command"), b"").unwrap();
        /* A plain file stands in for regs: offset 3 is MODE */
        fs::write(dir.join("regs"), b"\0\0\0DBMa").unwrap();

        let mut dev = KernelBusDevice::open_in(&root, "0-0c").unwrap();
        let mut mode = [0u8; 4];
        dev.read_block(0x03, &mut mode).unwrap();
        assert_eq!(&mode, b"DBMa");
        assert!(matches!(
            dev.read_block(0x03, &mut [0u8; 65]),
            Err(Error::InvalidArgument)
        ));
        assert!(matches!(
            dev.write_block(0x08, b"Gaid"),
            Err(Error::FeatureMissing)
        ));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sends_a_command_as_one_write() {
        let root = scratch("cmd");
        let dir = root.join("0-0c");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("command"), b"").unwrap();
        fs::write(dir.join("regs"), b"").unwrap();

        let mut dev = KernelBusDevice::open_in(&root, "0-0c").unwrap();
        assert!(matches!(dev.exec_cmd(b"DBMa", &[1]), Some(Ok(()))));
        assert_eq!(fs::read(dir.join("command")).unwrap(), b"DBMa\x01");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn maps_the_errors_of_the_command_node() {
        let errno = |errno| map_errno(std::io::Error::from_raw_os_error(errno));
        assert!(matches!(
            errno(libc_errno::ETIMEDOUT),
            Error::ControllerTimeout
        ));
        assert!(matches!(errno(libc_errno::EPERM), Error::TypecController));
        assert!(matches!(
            errno(libc_errno::EOPNOTSUPP),
            Error::FeatureMissing
        ));
    }

    /// A port like the stuck one: the Nth write to its replug node attaches the partner.
    struct StuckPort {
        port: KernelReplugPort,
        writes: Vec<String>,
        attach_on: usize,
    }

    impl ReplugPort for StuckPort {
        fn replug(&mut self, seconds: u8) -> std::io::Result<()> {
            self.port.replug(seconds)
        }

        fn attach(&mut self) -> Attach {
            self.port.attach()
        }

        fn sleep(&mut self, _time: Duration) {
            /* Take what was written, as the driver does */
            let written = fs::read_to_string(&self.port.node).unwrap();
            if written.is_empty() {
                return;
            }
            fs::write(&self.port.node, b"").unwrap();
            self.writes.push(written);
            if self.writes.len() == self.attach_on {
                let identity = self.port.device.join("typec/port3/port3-partner/identity");
                fs::create_dir_all(&identity).unwrap();
                fs::write(identity.join("product"), "0x73122087\n").unwrap();
            }
        }
    }

    #[test]
    fn replugs_only_the_selected_hpm_until_its_partner_is_back() {
        let root = scratch("replug");
        let debugfs = root.join("tipd");
        for name in ["2-0c", "0-0a"] {
            let dir = debugfs.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(root.join(name).join("typec/port3")).unwrap();
            for node in ["command", "regs", "replug"] {
                fs::write(dir.join(node), b"").unwrap();
            }
        }
        /* The other port has a partner and a plug; neither counts for this one */
        fs::create_dir_all(root.join("0-0a/typec/port3/port3-partner")).unwrap();
        fs::write(debugfs.join("0-0a/regs"), [0xff; 0x70]).unwrap();
        fs::write(debugfs.join("2-0c/regs"), [0; 0x70]).unwrap();

        let device = root.join("2-0c");
        let bus = KernelBusDevice::open_in(&debugfs, "2-0c").unwrap();
        let port = KernelReplugPort::open_in(&debugfs, &device, Some(Box::new(bus))).unwrap();
        let mut port = StuckPort {
            port,
            writes: Vec::new(),
            attach_on: 7,
        };
        assert_eq!(replug_until_attached("2-0c", &mut port), Some(7));
        assert_eq!(port.writes, ["1", "2", "3", "1", "2", "3", "1"]);
        assert_eq!(partner_product(&device), Some(0x73122087));
        assert_eq!(fs::read(debugfs.join("0-0a/replug")).unwrap(), b"");
        assert_eq!(fs::read(debugfs.join("2-0c/command")).unwrap(), b"");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sees_the_plug_bit_and_needs_the_replug_node() {
        let root = scratch("plug");
        let dir = root.join("2-0c");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("command"), b"").unwrap();
        let mut regs = [0u8; 0x70];
        regs[0x1a] = 1;
        fs::write(dir.join("regs"), regs).unwrap();
        let device = root.join("sys/2-0c");

        assert!(KernelReplugPort::open_in(&root, &device, None).is_none());
        fs::write(dir.join("replug"), b"").unwrap();
        let bus = KernelBusDevice::open_in(&root, "2-0c").unwrap();
        let mut port = KernelReplugPort::open_in(&root, &device, Some(Box::new(bus))).unwrap();
        assert_eq!(port.attach(), Attach::Plug);

        fs::write(dir.join("regs"), [0u8; 0x70]).unwrap();
        assert_eq!(port.attach(), Attach::None);
        port.bus = None;
        assert_eq!(port.attach(), Attach::None);

        fs::remove_dir_all(root).unwrap();
    }
}
