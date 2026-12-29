# Apple Silicon to Apple Silicon VDM tool

This tool lets you get a serial console on an Apple Silicon device and reboot it remotely, using only another Apple Silicon device running Linux and a standard Type C cable.

## Copyright

This is based on [macvdmtool](https://github.com/AsahiLinux/macvdmtool) without replicating portions of [ThunderboltPatcher](https://github.com/osy/ThunderboltPatcher) and licensed under Apache-2.0.

* Copyright (C) 2019 osy86. All rights reserved.
* Copyright (C) 2021 The Asahi Linux Contributors

Thanks to t8012.dev and mrarm for assistance with the VDM and Ace2 host interface commands.

## Building

Install Rust cargo and type `cargo build`.

## Usage

Connect the two devices via their DFU ports. That's:
 - the rear port on MacBook Air (M1–M3) and 13" MacBook Pro
 - the front port (farther from MagSafe) on MacBook Air (M4 and M5, 2025 and later)
 - the front port on the left side (farther from MagSafe) on the 14" MacBook Pro with M4, M5, or M6 (excluding Pro and Max)
 - the port next to the MagSafe connector on all other 14" and 16" MacBook Pro models
 - the port nearest to the power plug on Mac mini (M1 and M2), or the middle back USB-C port on Mac mini (M4 and later)

You need to use a *USB 3.0 compatible* (SuperSpeed) Type C cable. USB 2.0-only cables, including most cables meant for charging, will not work, as they do not have the required pins. Thunderbolt cables work too.

Note that the numbering of the i2c busses is not stable and the default bus `/dev/i2c-0` will be wrong randomly. To find the correct buse use `grep cd321x /sys/class/i2c-dev/i2c-?/device/?-0038/name`.

Alternatively the `--connector` parameter will find a controller by matching its argument against the USB-C connector labels.
Use `grep -a 'USB-C ' /sys/class/i2c-dev/i2c-?/device/*/of_node/connector/label` to list all USB-C connectors.

Run it as root (`sudo ./tuxvdmtool`).

On hosts whose USB-C controllers are not on i2c (SN201202x on SPMI, M3 and later), tuxvdmtool
uses the kernel tipd driver's debugfs interface, `/sys/kernel/debug/usb/tipd/<device>/{command,regs}`,
which needs a kernel with that interface. `--connector` selects it when the connector's controller is
not an i2c device. Without `--connector`, `--bus` or `--address`, it is used automatically if no CD321x
exists on i2c and exactly one controller offers the interface; tuxvdmtool never falls back to
`/dev/i2c-0` there. A controller that is already in DBMa mode (for example because the boot loader
keeps Apple Debug USB armed on it) is used as it is and left in DBMa. `reset-controller` sends `Gaid`
through the `command` node, which takes a kernel that has `Gaid` in its command list; on other kernels
it fails with a message and resets nothing. The kernel refuses it (exit 43, nothing reset) for a controller
in DBMa and while a command or a replug runs; otherwise it waits for the firmware and sets the port up again.

```
USAGE:
    linuxvdmtool [OPTIONS] [SUBCOMMAND]

OPTIONS:
    -a, --address [<ADDRESS>...]    i2c target address of the USB-C controller device. [default:
                                    0x38]
    -b, --bus [<BUS>...]            i2c bus of the USB-C controller device. [default: /dev/i2c-0]
    -c, --connector [<CONNECTOR>...]    (Partial) connector label of the USB-C controller device.
        --deadline <SECONDS>      Send nothing later than this after the start. [default: 12]
        --expect-product <HEX>    Send only to the partner with this product VDO (e.g. 0x74223068).
    -h, --help                    Print help information
    -V, --version                 Print version information
        --wait <SECONDS>          With --expect-product: if the partner is missing, rebind and replug
                                    the port for up to this long.

SUBCOMMANDS:
    debugusb         enter Debug USB mode on the target
    dfu              put the target into DFU mode
    disconnect       Simulate USB unplug/plug
    help             Print this message or the help of the given subcommand(s)
    nop              Do nothing
    reboot           reboot the target
    reboot debugusb  reboot the target and enter Debug USB mode
    reboot serial    reboot the target and enter serial mode
    reset-controller soft-reset only the selected host USB-C PD controller
    serial           enter serial mode on both ends
```

Use `/dev/ttySAC0` on the local machine as your serial device. To use it with aura, `export AURADEVICE=/dev/ttySAC0`.

For typical development, the command you want to use is `tuxvdmtool reboot serial`. This will reboot the target, and immediately put it back into serial mode, with the right timing to make it work.

### Reaching the right machine

i2c bus numbers, device names and the machines behind the ports change between boots and when a
cable moves, and a VDM sent to the wrong port reboots another machine. Address the port by its exact
label, and name the machine you expect there:

```
tuxvdmtool -c "USB-C Right" --expect-product 0x73122087 reboot
```

`--expect-product` takes the partner's product VDO, as
`/sys/class/typec/port*-partner/identity/product` shows it. Before LOCK and right before every single
VDM (the second one of `reboot serial`, resends and retries included), the plug has to be present and
the product in the controller's identity register (0x48) has to be the expected one. Linux's own,
cached identity must not contradict it. Where that register cannot be read, and has not been read
before in the run, only the cached identity is compared, and the output says so. `-c` selects one
controller, and everything below works on that one only.

### A missing partner, and time limits

If nothing is attached to the port, a command that sends a VDM is refused at once (code 40), and the
Type-C state register (0x69) is printed with its meaning. With `--expect-product`, tuxvdmtool can get
the partner back first, for a time you give:

```
tuxvdmtool -c "USB-C Right" --expect-product 0x73122087 --wait 120 --deadline 140 reboot
```

For up to `--wait` seconds it

1. takes the controller out of a DBMa mode an earlier run left it in (the kernel refuses that for a
   mode somebody else holds; nothing is rebound or replugged then),
2. rebinds the driver of the selected controller, which rereads a live contract Linux has missed,
3. replugs that port through `/sys/kernel/debug/usb/tipd/<device>/replug`, where the kernel has it
   (disconnected for 1, 2, 3, 1, ... seconds, at most 40 tries), until a partner with an identity has
   been attached for a second with the controller at rest, so no replug is running any more.

The third step is for a hung machine that holds its CC pins as a 3 A source with VBUS off: the port
stays in AttachWait.SNK, and neither a rebind nor a controller reset changes that. Each replug runs
the role toggling again until this side wins the source role.

Nothing is sent later than `--deadline` seconds after the start (12 by default, longer than `--wait`),
checked right before every VDM. Keep it below the timeout of whatever calls tuxvdmtool: a caller that
has given up must not get a late VDM. Leave at least 20 seconds between the two, because the wait for
an answer and leaving DBMa come after the last VDM; a run killed there can leave the port in DBMa.
`debugusb` waits 8 seconds for the device before it arms it again, so that second arm needs a longer
deadline (30) after a reboot.

### Reboots without an answer

A target that resets at once does not answer the reboot VDM. That is a success only if the plug was
there before LOCK, before the VDM and after the controller had sent it, and then goes away within
three seconds with the controller still in DBMa, in a run that has not rebound or replugged the port.
Everything weaker (the plug stays, the controller did not complete the command, ...) is `Unconfirmed`:
check whether the target has booted anew. A reboot, or `dfu`, is never sent twice. `reboot serial` and
`reboot debugusb` go on with their second part, and still end as `Unconfirmed`.

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | success |
| 1 | any other failure, such as a VDM the target or the controller rejected |
| 2 | usage error |
| 40 | `PartnerMissing`: nothing is attached. Nothing was sent |
| 41 | `WrongPartner`: not the `--expect-product` one, or it cannot be told. Nothing was sent |
| 42 | `DeadlinePassed`: too late. Nothing was sent |
| 43 | `ControllerBusy`: the controller stayed busy. Nothing was sent |
| 44 | `ControllerTimeout`: the controller did not complete a command of its own. Nothing was sent |
| 45 | `Unconfirmed`: a VDM was sent and its result is not known; the message says why |
| 46 | `StuckInDbma`: the controller could not be taken out of DBMa; the message says what the command came to. A VDM may have been sent |

### DebugUSB

For DebugUSB/KIS, use `tuxvdmtool reboot debugusb`. On Linux, success means the
Apple Debug USB device (`05ac:1881`) actually appeared in sysfs; a PD-level VDM
acknowledgement alone is not considered success. If Linux has stale Type-C
state, tuxvdmtool reprobes only the selected HPM and retries the DebugUSB arm
once. It does not reset the host USB controller or reboot the target a second
time.

For a KIS console and the aura proxy over DebugUSB from a Linux host (kisd, a
`/run/kis-<name>` link for proxyclient, a rescue initramfs for a Mac whose Linux
does not boot), see [`contrib/kis-bridge`](contrib/kis-bridge/README.md).
