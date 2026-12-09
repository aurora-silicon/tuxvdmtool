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
pub mod run;
#[cfg(target_os = "linux")]
pub mod sysfs;
#[cfg(test)]
mod testing;

use crate::run::{Command, Hpm, Options};
#[cfg(target_os = "linux")]
use crate::sysfs::{
    connector_label, get_dev_from_typec_port, get_i2c_dev_from_typec_port, get_i2c_sysfs_device,
    get_typec_port_from_connector, has_i2c_cd321x, has_typec_partner, partner_product, reprobe_hpm,
    wait_for_debugusb,
};
use env_logger::Env;
use log::{error, info};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, process::ExitCode};

/// Callers wrap this tool in timeouts of 15 s and more; nothing is sent after those.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(12);

/// A time in milliseconds, and the one the tests make do with.
const fn ms(real: u64, test: u64) -> Duration {
    Duration::from_millis(if cfg!(test) { test } else { real })
}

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
    Usage(String),
    /// Nothing is attached to the selected port.
    PartnerMissing,
    /// The partner is not the expected one (`found: None`: cannot be told).
    WrongPartner {
        expected: u32,
        found: Option<u32>,
    },
    DeadlinePassed,
    /// A VDM was sent, and what it did is not known.
    Unconfirmed(String),
    /// The controller could not be taken out of DBMa.
    StuckInDbma(String),
    I2C,
    Io(std::io::Error),
    Utf8(std::str::Utf8Error),
    Parse(std::num::ParseIntError),
}

impl Error {
    /// 40 to 46 are not used by the scripts around this tool.  See the README.
    fn exit_code(&self) -> u8 {
        match self {
            Error::Usage(_) => 2,
            Error::PartnerMissing => 40,
            Error::WrongPartner { .. } => 41,
            Error::DeadlinePassed => 42,
            Error::ControllerBusy => 43,
            Error::ControllerTimeout => 44,
            Error::Unconfirmed(_) => 45,
            Error::StuckInDbma(_) => 46,
            _ => 1,
        }
    }

    /// Says what became of the VDM, even if one was sent before.
    fn is_definite(&self) -> bool {
        matches!(
            self,
            Error::TypecController
                | Error::ReconnectTimeout
                | Error::VdmRejected
                | Error::DebugUsbEnumerationTimeout
                | Error::Unconfirmed(_)
                | Error::StuckInDbma(_)
        )
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ControllerBusy => write!(f, "ControllerBusy: CMD1 stayed busy"),
            Error::ControllerTimeout => write!(
                f,
                "ControllerTimeout: the controller took a command but did not complete it"
            ),
            Error::PartnerMissing => {
                write!(f, "PartnerMissing: nothing is attached to the port")
            }
            Error::WrongPartner { expected, found } => match found {
                Some(found) => write!(
                    f,
                    "WrongPartner: expected product {expected:#010x}, found {found:#010x}"
                ),
                None => write!(
                    f,
                    "WrongPartner: expected product {expected:#010x}, but the partner cannot be told"
                ),
            },
            Error::DeadlinePassed => write!(f, "DeadlinePassed: too late to send (--deadline)"),
            Error::Unconfirmed(why) => write!(f, "Unconfirmed: sent, result unknown: {why}"),
            Error::StuckInDbma(what) => {
                write!(f, "StuckInDbma: the controller is still in DBMa; {what}")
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
}

#[cfg(target_os = "linux")]
impl Target {
    /// Replug the port of this controller: the node is named after its device.
    fn replug_in(&self, root: &Path, seconds: u8) -> std::io::Result<()> {
        let name = match self {
            Target::I2c { bus, addr } => {
                format!("{}-{addr:04x}", bus.trim_start_matches("/dev/i2c-"))
            }
            Target::Kernel { name } => name.clone(),
        };
        kernel::replug_in(root, &name, seconds)
    }
}

#[cfg(target_os = "linux")]
impl Hpm for Target {
    fn name(&self) -> String {
        match self {
            Target::I2c { bus, addr } => format!("{bus} {addr:#x}"),
            Target::Kernel { name } => name.clone(),
        }
    }

    fn open(&self) -> Result<Box<dyn cd321x::BusDevice>> {
        Target::open(self)
    }

    fn has_partner(&self) -> bool {
        self.sysfs_device()
            .is_some_and(|hpm| has_typec_partner(&hpm))
    }

    fn cached_product(&self) -> Option<u32> {
        partner_product(&self.sysfs_device()?)
    }

    fn rebind(&self) -> Result<()> {
        self.sysfs_device().map_or(Ok(()), |hpm| reprobe_hpm(&hpm))
    }

    fn rebind_drops_dbma(&self) -> bool {
        matches!(self, Target::Kernel { .. })
    }

    fn replug(&self, seconds: u8) -> std::io::Result<()> {
        self.replug_in(Path::new(kernel::TIPD_DEBUGFS_ROOT), seconds)
    }

    fn wait_for_debugusb(&self) -> Result<bool> {
        let device = wait_for_debugusb(&self.sysfs_device().unwrap_or_default())?;
        if let Some(device) = &device {
            info!("DebugUSB enumerated at {}", device.display());
        }
        Ok(device.is_some())
    }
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

fn command(matches: &clap::ArgMatches) -> Command {
    match matches.subcommand() {
        Some(("reboot", args)) => match args.subcommand_name() {
            Some("serial") => Command::RebootSerial,
            Some("debugusb") => Command::RebootDebugUsb,
            _ => Command::Reboot,
        },
        Some(("reboot serial", _)) => Command::RebootSerial,
        Some(("reboot debugusb", _)) => Command::RebootDebugUsb,
        Some(("serial", _)) => Command::Serial,
        Some(("debugusb", _)) => Command::DebugUsb,
        Some(("dfu", _)) => Command::Dfu,
        Some(("disconnect", _)) => Command::Disconnect,
        Some(("reset-controller", _)) => Command::ResetController,
        _ => Command::Nop,
    }
}

fn options(matches: &clap::ArgMatches, start: Instant) -> Result<Options> {
    let seconds = |arg: &str| -> Result<Option<Duration>> {
        let Some(value) = matches.get_one::<String>(arg) else {
            return Ok(None);
        };
        let seconds = value.parse().ok().filter(|&seconds: &u32| seconds > 0);
        let seconds = seconds.ok_or_else(|| Error::Usage(format!("--{arg} takes seconds")))?;
        Ok(Some(Duration::from_secs(seconds.into())))
    };
    let expected = match matches.get_one::<String>("expect-product") {
        None => None,
        Some(product) => Some(partner::parse_product(product).ok_or_else(|| {
            Error::Usage(format!("--expect-product takes hex, not \"{product}\""))
        })?),
    };
    let wait = seconds("wait")?;
    let deadline = seconds("deadline")?.unwrap_or(DEFAULT_DEADLINE);
    if wait.is_some() && expected.is_none() {
        return Err(Error::Usage("--wait needs --expect-product".to_string()));
    }
    if wait.is_some_and(|wait| wait >= deadline) {
        return Err(Error::Usage(
            "--wait has to be shorter than --deadline".to_string(),
        ));
    }
    Ok(Options {
        expected,
        wait,
        deadline: start + deadline,
        no_retry: matches.get_flag("no-retry"),
    })
}

fn cli() -> clap::Command<'static> {
    clap::command!()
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
            clap::arg!(--"expect-product" <HEX> "Send only to the partner with this product VDO (e.g. 0x74223068). Checked before every VDM in the controller's own identity register; where it has none, only Linux's cached identity is compared, and the output says so.")
                .required(false),
        )
        .arg(
            clap::arg!(--wait <SECONDS> "With --expect-product: if the partner is missing, rebind and replug the port for up to this long. Without it, a missing partner is refused at once.")
                .required(false),
        )
        .arg(
            clap::arg!(--deadline <SECONDS> "Send nothing later than this after the start, and in particular not after a caller's own timeout. [default: 12]")
                .required(false),
        )
        .arg(
            clap::arg!(--"no-retry" "Send every VDM at most once: no HPM rebind and resend after a VDM gets no reply or DebugUSB does not enumerate, and no resubmit of the serial or DebugUSB arm after a controller timeout. A reboot VDM is never sent twice, with or without this.")
                .action(clap::ArgAction::SetTrue),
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
}

fn vdmtool() -> Result<()> {
    let start = Instant::now();
    let matches = cli().get_matches();
    let options = options(&matches, start)?;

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

    run::run(&target, &device.to_uppercase(), command(&matches), &options)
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
mod tests {
    use super::*;

    #[test]
    fn exit_codes_tell_refusals_unknown_results_and_success_apart() {
        let wrong = Error::WrongPartner {
            expected: 0x74223068,
            found: Some(0x73122087),
        };
        assert_eq!(
            wrong.to_string(),
            "WrongPartner: expected product 0x74223068, found 0x73122087"
        );
        let codes = [
            Error::VdmRejected,
            Error::Usage(String::new()),
            Error::PartnerMissing,
            wrong,
            Error::DeadlinePassed,
            Error::ControllerBusy,
            Error::ControllerTimeout,
            Error::Unconfirmed(String::new()),
            Error::StuckInDbma(String::new()),
        ]
        .map(|err| err.exit_code());
        assert_eq!(codes, [1, 2, 40, 41, 42, 43, 44, 45, 46]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replugs_only_the_selected_hpm() {
        let root = testing::scratch("replug");
        let names = ["2-0c", "0-0a", "3-0038", "3-003f"];
        for name in names {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let kernel = |name: &str| Target::Kernel {
            name: name.to_string(),
        };
        let i2c = |addr| Target::I2c {
            bus: "/dev/i2c-3".to_string(),
            addr,
        };
        let (third, fourth) = (i2c(0x38), i2c(0x3f));
        for (target, own) in [
            (kernel("2-0c"), "2-0c"),
            (kernel("0-0a"), "0-0a"),
            (third, "3-0038"),
            (fourth, "3-003f"),
        ] {
            for name in names {
                fs::write(root.join(name).join("replug"), b"").unwrap();
            }
            target.replug_in(&root, 2).unwrap();
            for name in names {
                let written = fs::read_to_string(root.join(name).join("replug")).unwrap();
                assert_eq!(written, if name == own { "2" } else { "" }, "{own}: {name}");
            }
        }

        // A kernel that cannot replug this port has no node, and gets none.
        let missing = kernel("2-0f").replug_in(&root, 1).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        assert!(!root.join("2-0f").exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn parse(args: &[&str]) -> Result<(Command, Options, Duration)> {
        let args = ["tuxvdmtool"].iter().chain(args);
        let matches = cli().try_get_matches_from(args).unwrap();
        let start = Instant::now();
        let options = options(&matches, start)?;
        let deadline = options.deadline - start;
        Ok((command(&matches), options, deadline))
    }

    #[test]
    fn waiting_is_explicit_and_bounded() {
        let (command, options, deadline) = parse(&["reboot"]).unwrap();
        assert_eq!(command, Command::Reboot);
        assert_eq!((options.expected, options.wait), (None, None));
        assert!(!options.no_retry);
        let once = [
            "-c",
            "USB-C Left Front",
            "--expect-product",
            "0x73213102",
            "--no-retry",
            "reboot",
        ];
        let (command, options, _) = parse(&once).unwrap();
        assert_eq!(command, Command::Reboot);
        assert_eq!(options.expected, Some(0x73213102));
        assert!(options.no_retry);
        assert!(deadline < Duration::from_secs(15));

        let product = ["--expect-product", "0x74223068"];
        let (command, options, _) = parse(&[&product[..], &["reboot", "serial"]].concat()).unwrap();
        assert_eq!(command, Command::RebootSerial);
        assert_eq!((options.expected, options.wait), (Some(0x74223068), None));

        let wait = ["--wait", "60", "--deadline", "90"];
        let (_, options, deadline) = parse(&[&product[..], &wait, &["reboot"]].concat()).unwrap();
        assert_eq!(options.wait, Some(Duration::from_secs(60)));
        assert_eq!(deadline, Duration::from_secs(90));

        for bad in [
            &["--wait", "5", "reboot"][..],
            &["--expect-product", "mini", "reboot"],
            &["--expect-product", "0x74223068", "--wait", "12", "reboot"],
            &["--expect-product", "0x74223068", "--wait", "0", "reboot"],
            &["--deadline", "soon", "reboot"],
        ] {
            assert!(matches!(parse(bad), Err(Error::Usage(_))), "{bad:?}");
        }
    }
}
