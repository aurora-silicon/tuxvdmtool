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
 - the rear port on MacBook Air and 13" MacBook Pro
 - the port next to the MagSafe connector on the 14" and 16" MacBook Pro
 - the port nearest to the power plug on Mac Mini (M1 and M2)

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
it fails with a message and resets nothing.

```
USAGE:
    linuxvdmtool [OPTIONS] [SUBCOMMAND]

OPTIONS:
    -a, --address [<ADDRESS>...]    i2c target address of the USB-C controller device. [default:
                                    0x38]
    -b, --bus [<BUS>...]            i2c bus of the USB-C controller device. [default: /dev/i2c-0]
    -c, --connector [<CONNECTOR>...]    (Partial) connector label of the USB-C controller device.
        --expect-product <HEX>    Refuse any Type-C partner but the one with this product VDO (e.g.
                                    0x74223068).
    -h, --help                    Print help information
    -V, --version                 Print version information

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

Use `/dev/ttySAC0` on the local machine as your serial device. To use it with m1n1, `export M1N1DEVICE=/dev/ttySAC0`.

For typical development, the command you want to use is `tuxvdmtool reboot serial`. This will reboot the target, and immediately put it back into serial mode, with the right timing to make it work.

### Reaching the right machine

i2c bus numbers, device names and the machines behind the ports change between boots and when a
cable moves, and a VDM sent to the wrong port reboots another machine. Address the port by its label,
and name the machine you expect there:

```
tuxvdmtool -c "USB-C Right" --expect-product 0x73122087 reboot
```

`--expect-product` takes the partner's product VDO, as
`/sys/class/typec/port*-partner/identity/product` shows it. It is compared right before every session
with the controller, also before a retry. With another partner, or one whose identity cannot be read,
tuxvdmtool sends nothing and exits with code 4. `-c` selects one controller, and everything below
works on that one only.

### A partner that is missing

If Linux has no Type-C partner on the selected port, tuxvdmtool gets it back before it sends anything:

1. It rebinds the driver of the selected controller, which rereads a live contract Linux has missed.
2. If there is still no partner and the kernel has `/sys/kernel/debug/usb/tipd/<device>/replug`, it
   replugs that port (disconnected for 1, 2, 3, 1, ... seconds) until a partner or a plug shows up,
   for up to 40 tries, about three minutes in all.

The second step is for a hung machine that holds its CC pins as a 3 A source with VBUS off: the port
stays in AttachWait.SNK, and neither a rebind nor a controller reset changes that. Each replug runs
the role toggling again until this side wins the source role. After an attach the partner's identity
is read again (and checked with `--expect-product`). If no partner attaches, tuxvdmtool prints the
Type-C state register (0x69) with its meaning, sends nothing and exits with code 3. A controller in
DBMa mode is neither rebound nor replugged.

### Reboots without an answer

A target that resets at once does not answer the reboot VDM. If the VDM times out (or the controller
stays busy) and the partner that was attached goes away within three seconds or comes back as a fresh
attach, `reboot` says so in one line and succeeds. A partner that stays attached as it was means the reboot failed.

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | success |
| 1 | any other failure |
| 2 | usage error |
| 3 | `PartnerMissing`: nothing attached on the selected port, nothing sent |
| 4 | `WrongPartner`: refused by `--expect-product` |
| 5 | `ControllerTimeout`: the controller took a command and did not complete it |
| 6 | `ControllerBusy`: the controller stayed busy, the command was not sent |

### DebugUSB

For DebugUSB/KIS, use `tuxvdmtool reboot debugusb`. On Linux, success means the
Apple Debug USB device (`05ac:1881`) actually appeared in sysfs; a PD-level VDM
acknowledgement alone is not considered success. If Linux has stale Type-C
state, tuxvdmtool reprobes only the selected HPM and retries the DebugUSB arm
once. It does not reset the host USB controller or reboot the target a second
time.
