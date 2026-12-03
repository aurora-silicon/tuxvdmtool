/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright The Asahi Linux Contributors
 */

pub mod cd321x;
pub mod i2c;
#[cfg(target_os = "linux")]
pub mod kernel;
pub mod partner;
#[cfg(target_os = "linux")]
pub mod sysfs;

#[cfg(target_os = "linux")]
use crate::partner::{
    describe_port, has_typec_partner, partner_generation, replug_until_attached, require_product,
    wait_for_product,
};
#[cfg(target_os = "linux")]
use crate::sysfs::{
    connector_label, get_dev_from_typec_port, get_i2c_dev_from_typec_port, get_i2c_sysfs_device,
    get_typec_port_from_connector, has_i2c_cd321x, recover_debugusb_enumeration,
    recover_missing_partner, recover_vdm_timeout, wait_for_debugusb,
};
use env_logger::Env;
use log::{error, info, warn};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{fs, process::ExitCode};

#[derive(Debug)]
#[allow(dead_code)]
enum Error {
    Device,
    DeviceNotFound,
    Compatible,
    FeatureMissing,
    TypecController,
    InvalidArgument,
    ReconnectTimeout,
    /// CMD1 never became idle: the command was not submitted.
    ControllerBusy,
    /// The command was submitted and did not complete.
    ControllerTimeout,
    VdmReplyTimeout,
    VdmRejected,
    DebugUsbEnumerationTimeout,
    /// Nothing attached on the selected port; no command was sent.
    PartnerMissing,
    /// The partner is not the --expect-product one (`found: None`: cannot be told).
    WrongPartner {
        expected: u32,
        found: Option<u32>,
    },
    I2C,
    Io(std::io::Error),
    Utf8(std::str::Utf8Error),
    Parse(std::num::ParseIntError),
}

impl Error {
    /// 1 is any other failure and 2 a usage error (clap).
    fn exit_code(&self) -> u8 {
        match self {
            Error::PartnerMissing => 3,
            Error::WrongPartner { .. } => 4,
            Error::ControllerTimeout => 5,
            Error::ControllerBusy => 6,
            _ => 1,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ControllerBusy => {
                write!(
                    f,
                    "ControllerBusy: CMD1 stayed busy, the command was not sent"
                )
            }
            Error::ControllerTimeout => write!(
                f,
                "ControllerTimeout: the controller took the command but did not complete it"
            ),
            Error::PartnerMissing => {
                write!(f, "PartnerMissing: nothing attached on the selected port")
            }
            Error::WrongPartner { expected, found } => {
                write!(f, "WrongPartner: refusing to send, expected product ")?;
                match found {
                    Some(found) => write!(f, "{expected:#010x}, found {found:#010x}"),
                    None => write!(f, "{expected:#010x}, but no partner identity is readable"),
                }
            }
            err => write!(f, "{err:?}"),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

/// How the host's USB-C controller is reached.
enum Target {
    /// Raw register access on /dev/i2c-N (CD321x on M1/M2).
    I2c { bus: String, addr: u16 },
    /// The kernel tipd driver's debugfs interface, by device name (e.g. "0-0c"); for
    /// controllers userspace cannot open directly, such as SN201202x on SPMI.
    #[cfg(target_os = "linux")]
    Kernel { name: String },
}

impl Target {
    fn open(&self) -> Result<Box<dyn cd321x::BusDevice>> {
        match self {
            Target::I2c { bus, addr } => Ok(Box::new(i2c::I2CBusDevice::open(bus, *addr)?)),
            #[cfg(target_os = "linux")]
            Target::Kernel { name } => Ok(Box::new(kernel::KernelBusDevice::open(name)?)),
        }
    }

    /// The controller's sysfs device, for Type-C/USB recovery and DebugUSB checks.
    #[cfg(target_os = "linux")]
    fn sysfs_device(&self) -> Option<PathBuf> {
        match self {
            Target::I2c { bus, addr } => get_i2c_sysfs_device(bus, *addr),
            Target::Kernel { name } => kernel::sysfs_device(name),
        }
    }

    /// Rebinding the HPM driver puts an SPMI HPM to sleep and wakes it again.  Never do that
    /// to a controller in DBMa through the kernel interface: on hosts whose boot loader keeps
    /// Apple Debug USB armed (DBMa from boot), it could take that mode down.
    #[cfg(target_os = "linux")]
    fn may_reprobe(&self) -> bool {
        let Target::Kernel { name } = self else {
            return true;
        };
        let mut mode = [0u8; 4];
        let in_dbma = kernel::KernelBusDevice::open(name)
            .and_then(|mut dev| cd321x::BusDevice::read_block(&mut dev, 0x03, &mut mode))
            .map_or(true, |_| &mode == b"DBMa");
        if in_dbma {
            warn!("Not rebinding {name}: it is in DBMa (or unreadable), which a rebind could drop");
        }
        !in_dbma
    }
}

#[cfg(target_os = "linux")]
fn recover(target: &Target, recovery: fn(&std::path::Path) -> Result<()>) -> Result<()> {
    match target.sysfs_device() {
        Some(device) if target.may_reprobe() => recovery(&device),
        _ => Ok(()),
    }
}

/// Get a missing partner back on the selected HPM: rebind its driver, then replug its port
/// for as long as the kernel can do that.
#[cfg(target_os = "linux")]
fn recover_partner(target: &Target) -> Result<()> {
    let Some(device) = target.sysfs_device() else {
        return Ok(());
    };
    if !device.exists() || has_typec_partner(&device) {
        return Ok(());
    }
    let name = device
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    let mut attached = false;
    if target.may_reprobe() {
        recover_missing_partner(&device)?;
        attached = has_typec_partner(&device);
        // The replug node is looked up only now: the rebind made the debugfs nodes anew.
        if !attached
            && let Some(mut port) = kernel::KernelReplugPort::open(&device, target.open().ok())
        {
            if replug_until_attached(&name, &mut port).is_none() {
                explain_missing_partner(target, &name);
                return Err(Error::PartnerMissing);
            }
            attached = true;
        }
    }
    if !attached {
        explain_missing_partner(target, &name);
        return Ok(());
    }
    // Another machine may have attached than the one that went missing.
    match wait_for_product(&device) {
        Some(product) => info!("{name}: attached to Type-C partner product {product:#010x}"),
        None => warn!("{name}: attached, but the partner's identity is not readable"),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn explain_missing_partner(target: &Target, name: &str) {
    match target.open() {
        Ok(mut bus) => warn!("{name}: no Type-C partner; {}", describe_port(&mut *bus)),
        Err(err) => warn!("{name}: no Type-C partner, and its registers cannot be read: {err}"),
    }
}

/// With --expect-product, refuse any partner but that one.  Called right before a session
/// with the controller starts, so nothing is sent to a wrong machine.
fn check_partner(target: &Target, expected: Option<u32>, reset_controller: bool) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    {
        let Some(device) = target.sysfs_device() else {
            return Err(Error::WrongPartner {
                expected,
                found: None,
            });
        };
        // A reset of the local controller sends nothing to a partner that is not there.
        if reset_controller && !has_typec_partner(&device) {
            warn!("No Type-C partner to compare with --expect-product; resetting the controller");
            return Ok(());
        }
        require_product(&device, expected)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, reset_controller);
        Err(Error::WrongPartner {
            expected,
            found: None,
        })
    }
}

/// Start a session with the controller on the selected port, if its partner may be used.
fn open_session(
    target: &Target,
    code: &str,
    expected: Option<u32>,
    reset_controller: bool,
) -> Result<cd321x::Device> {
    check_partner(target, expected, reset_controller)?;
    let bus_dev = target.open()?;
    if reset_controller {
        return Ok(cd321x::Device::new_for_reset(bus_dev, code.to_string()));
    }
    #[allow(unused_mut)]
    let mut device = cd321x::Device::new(bus_dev, code.to_string())?;
    #[cfg(target_os = "linux")]
    if let Some(hpm) = target.sysfs_device() {
        device.watch_partner(Box::new(move || partner_generation(&hpm)));
    }
    Ok(device)
}

/// Pick the kernel tipd interface when the controller is not reachable as an i2c CD321x.
#[cfg(target_os = "linux")]
fn kernel_target(name: String) -> Result<Target> {
    if !kernel::has_interface(&name) {
        error!(
            "{}/{name}/command not found: the kernel's tipd driver must be bound to {name} \
             (debugfs mounted, kernel with the tipd debugfs interface)",
            kernel::TIPD_DEBUGFS_ROOT
        );
        return Err(Error::DeviceNotFound);
    }
    Ok(Target::Kernel { name })
}

#[cfg(target_os = "linux")]
fn target_from_connector(connector: &str) -> Result<Target> {
    let port = get_typec_port_from_connector(connector)?;
    if let Some((bus, addr)) = get_i2c_dev_from_typec_port(&port) {
        return Ok(Target::I2c { bus, addr });
    }
    let device = get_dev_from_typec_port(&port).ok_or(Error::DeviceNotFound)?;
    let name = device
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(Error::DeviceNotFound)?;
    kernel_target(name.to_string())
}

/// No connector and no explicit --bus/--address: keep the historical i2c default where an
/// i2c CD321x exists, otherwise use the kernel interface if exactly one controller has it.
#[cfg(target_os = "linux")]
fn default_kernel_target() -> Result<Option<Target>> {
    if has_i2c_cd321x() {
        return Ok(None);
    }
    let names = kernel::list_devices();
    match names.as_slice() {
        [name] => kernel_target(name.clone()).map(Some),
        [] => {
            error!(
                "No CD321x on i2c and no controller under {}; not guessing an i2c bus",
                kernel::TIPD_DEBUGFS_ROOT
            );
            Err(Error::DeviceNotFound)
        }
        _ => {
            error!("Several USB-C controllers found; choose one with --connector:");
            for name in &names {
                let label = kernel::sysfs_device(name)
                    .and_then(|device| connector_label(&device))
                    .unwrap_or_else(|| "no label".to_string());
                error!("  {name}: {label}");
            }
            Err(Error::DeviceNotFound)
        }
    }
}

fn execute_command(
    matches: &clap::ArgMatches,
    target: &Target,
    code: &str,
    expected: Option<u32>,
    reset_controller: bool,
) -> Result<()> {
    let mut device = open_session(target, code, expected, reset_controller)?;

    match matches.subcommand() {
        Some(("dfu", _)) => {
            device.dfu()?;
        }
        Some(("reboot", args)) => match args.subcommand() {
            Some(("serial", _)) => {
                device.reboot_wait()?;
                device.serial()?;
            }
            Some(("debugusb", _)) => {
                device.reboot_wait()?;
                device.debugusb()?;
            }
            None => {
                device.reboot()?;
            }
            _ => {}
        },
        Some(("nop", _)) => {}
        Some(("serial", _)) => {
            device.serial()?;
        }
        Some(("debugusb", _)) => {
            device.debugusb()?;
        }
        Some(("disconnect", _)) => {
            device.disconnect()?;
        }
        Some(("reset-controller", _)) => {
            device.reset_controller_nowait()?;
        }
        _ => {}
    }
    Ok(())
}

fn execute_debugusb(target: &Target, code: &str, expected: Option<u32>) -> Result<()> {
    open_session(target, code, expected, false)?.debugusb()
}

fn is_debugusb_command(matches: &clap::ArgMatches) -> bool {
    match matches.subcommand() {
        Some(("debugusb", _)) | Some(("reboot debugusb", _)) => true,
        Some(("reboot", args)) => args.subcommand_name() == Some("debugusb"),
        _ => false,
    }
}

fn is_reboot_debugusb_command(matches: &clap::ArgMatches) -> bool {
    match matches.subcommand() {
        Some(("reboot debugusb", _)) => true,
        Some(("reboot", args)) => args.subcommand_name() == Some("debugusb"),
        _ => false,
    }
}

fn vdmtool() -> Result<()> {
    let matches = clap::command!()
        .arg(
            clap::arg!(-b --bus [BUS] "i2c bus of the USB-C controller device.")
                .default_value("/dev/i2c-0"),
        )
        .arg(
            clap::arg!(-a --address [ADDRESS] "i2c target address of the USB-C controller device.")
                .default_value("0x38"),
        )
        .arg(clap::arg!(-c --connector [CONNECTOR] "(Partial) connector label of the USB-C controller device."))
        .arg(
            clap::arg!(--"expect-product" <HEX> "Refuse any Type-C partner but the one with this product VDO (e.g. 0x74223068).")
                .required(false),
        )
        .subcommand(
            clap::Command::new("reboot")
                .about("reboot the target")
                .subcommand(
                    clap::Command::new("serial").about("reboot the target and enter serial mode"),
                )
                .subcommand(
                    clap::Command::new("debugusb")
                        .about("reboot the target and enter Debug USB mode"),
                ),
        )
        // dummy commands to display help for "reboot serial/debugusb"
        .subcommand(
            clap::Command::new("reboot serial").about("reboot the target and enter serial mode"),
        )
        .subcommand(
            clap::Command::new("reboot debugusb")
                .about("reboot the target and enter Debug USB mode"),
        )
        .subcommand(clap::Command::new("serial").about("enter serial mode on both ends"))
        .subcommand(clap::Command::new("debugusb").about("enter Debug USB mode on target"))
        .subcommand(clap::Command::new("dfu").about("put the target into DFU mode"))
        .subcommand(clap::Command::new("disconnect").about("Simulate USB unplug/plug"))
        .subcommand(
            clap::Command::new("reset-controller")
                .about("Soft-reset only the selected host USB-C PD controller"),
        )
        .subcommand(clap::Command::new("nop").about("Do nothing"))
        .arg_required_else_help(true)
        .get_matches();

    let expected = matches
        .get_one::<String>("expect-product")
        .map(|product| {
            partner::parse_product(product).inspect_err(|_| {
                error!("--expect-product takes a product VDO in hex, not \"{product}\"")
            })
        })
        .transpose()?;

    let compat: Vec<u8> = fs::read("/proc/device-tree/compatible").map_err(Error::Io)?;
    let compat = std::str::from_utf8(&compat[0..10]).map_err(Error::Utf8)?;
    let (manufacturer, device) = compat.split_once(",").ok_or(Error::Compatible)?;
    if manufacturer != "apple" {
        error!("Host is not an Apple silicon system: \"{compat}\"");
        return Err(Error::Compatible);
    }

    let i2c_target = || -> Result<Target> {
        let addr_str = matches.get_one::<String>("address").unwrap();
        let addr = if let Some(stripped) = addr_str.strip_prefix("0x") {
            u16::from_str_radix(stripped, 16).map_err(Error::Parse)?
        } else {
            addr_str.parse::<u16>().map_err(Error::Parse)?
        };
        let bus = matches.get_one::<String>("bus").unwrap().to_string();
        Ok(Target::I2c { bus, addr })
    };
    let explicit_i2c = ["bus", "address"]
        .iter()
        .any(|arg| matches.value_source(arg) == Some(clap::ValueSource::CommandLine));

    #[cfg(target_os = "linux")]
    let target = if let Some(connector) = matches.get_one::<String>("connector") {
        target_from_connector(&connector.to_ascii_lowercase())?
    } else if explicit_i2c {
        i2c_target()?
    } else {
        match default_kernel_target()? {
            Some(target) => target,
            None => i2c_target()?,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let target = {
        let _ = explicit_i2c;
        if matches.contains_id("connector") {
            return Err(Error::DeviceNotFound);
        }
        i2c_target()?
    };

    match &target {
        Target::I2c { bus, addr } => info!("Using I2C bus:{bus} address:{addr:#x}"),
        #[cfg(target_os = "linux")]
        Target::Kernel { name } => info!(
            "Using the kernel tipd interface {}/{name}",
            kernel::TIPD_DEBUGFS_ROOT
        ),
    }

    let code = device.to_uppercase();
    let reset_controller = matches.subcommand_name() == Some("reset-controller");
    let nop = matches.subcommand_name() == Some("nop");
    let debugusb = is_debugusb_command(&matches);
    let reboot_debugusb = is_reboot_debugusb_command(&matches);
    #[cfg(target_os = "linux")]
    if !reset_controller && !nop {
        recover_partner(&target)?;
    }

    let mut result = execute_command(&matches, &target, &code, expected, reset_controller);
    if matches!(&result, Err(Error::VdmReplyTimeout)) && !reset_controller && !nop {
        #[cfg(target_os = "linux")]
        {
            recover(&target, recover_vdm_timeout)?;
            result = if reboot_debugusb {
                warn!("The target reboot was already attempted; retrying only the DebugUSB arm");
                execute_debugusb(&target, &code, expected)
            } else {
                warn!("Retrying command once after HPM recovery");
                execute_command(&matches, &target, &code, expected, false)
            };
        }
    }
    result?;

    #[cfg(target_os = "linux")]
    if debugusb {
        let hpm = target.sysfs_device().unwrap_or_default();
        if let Some(device) = wait_for_debugusb(&hpm)? {
            info!("DebugUSB enumerated at {}", device.display());
            return Ok(());
        }

        warn!("DebugUSB VDM was acknowledged, but no USB device enumerated");
        recover(&target, recover_debugusb_enumeration)?;
        warn!("Retrying only the DebugUSB arm after exact-port recovery");
        execute_debugusb(&target, &code, expected)?;

        if let Some(device) = wait_for_debugusb(&hpm)? {
            info!("DebugUSB enumerated at {} after recovery", device.display());
            return Ok(());
        }

        error!("DebugUSB never enumerated after an acknowledged VDM and one scoped recovery");
        return Err(Error::DebugUsbEnumerationTimeout);
    }

    Ok(())
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    match vdmtool() {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            error!("vdmtool: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

#[cfg(test)]
fn scratch(tag: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("tuxvdmtool-{tag}-{nonce}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_failures_have_their_own_exit_codes() {
        let wrong = Error::WrongPartner {
            expected: 0x74223068,
            found: Some(0x73122087),
        };
        assert_eq!(Error::VdmReplyTimeout.exit_code(), 1);
        assert_eq!(Error::PartnerMissing.exit_code(), 3);
        assert_eq!(wrong.exit_code(), 4);
        assert_eq!(Error::ControllerTimeout.exit_code(), 5);
        assert_eq!(Error::ControllerBusy.exit_code(), 6);
        assert_eq!(
            wrong.to_string(),
            "WrongPartner: refusing to send, expected product 0x74223068, found 0x73122087"
        );
        assert!(Error::ControllerBusy.to_string().contains("not sent"));
        assert_eq!(Error::VdmRejected.to_string(), "VdmRejected");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn checks_the_partner_before_opening_the_controller() {
        let target = Target::Kernel {
            name: "no-such-hpm".to_string(),
        };
        let open = |expected| open_session(&target, "J714", expected, false).err();
        assert!(matches!(
            open(Some(0x74223068)),
            Some(Error::WrongPartner {
                expected: 0x74223068,
                found: None
            })
        ));
        assert!(matches!(open(None), Some(Error::Io(_))));
    }
}
