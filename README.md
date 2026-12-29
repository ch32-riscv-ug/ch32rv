# ch32rv

English | [日本語](README.ja.md)

[![crates.io](https://img.shields.io/crates/v/ch32rv.svg)](https://crates.io/crates/ch32rv)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A single CLI (and a set of reusable Rust crates) to **flash and debug WCH CH32 RISC-V
microcontrollers** over WCH-Link / WCH-LinkE, OEP (Open Embedded Probe) probes, and the chips' own
bootloaders. It consolidates functionality otherwise spread across
probe-rs, wlink, minichlink, WCH OpenOCD, WCH-LinkUtility, and wchisp into one tool: programming,
verify/read/write, erase, recovery, option bytes, run-control + a GDB server, runtime monitors, probe
management, a built-in device database, and the Arduino IDE integration protocols.

> **Compatibility.** Not promised at any version: a release may change the CLI, the port addresses,
> the exit codes, the `--json` output or the library crates' APIs. The [CHANGELOG](CHANGELOG.md) says
> what changed, and a breaking change of the JSON raises its `contract` version. Pin the version you
> depend on.
>
> **Verified scope.** Exercised end-to-end on the bench with CH32V003, V006, V103, V203, V205,
> V307, X035, X315, L103 and H417. A family without WCH's flash loader stub is programmed with
> ch32rv's own RAM loader (the same loader writes through OEP probes).
> Prebuilt binaries are provided for Linux / macOS / Windows; **Linux x86_64, Windows
> x86_64 and macOS (Apple Silicon) are verified** (on macOS: flashing, monitor and gdb through a
> WCH-Link, a WCH-LinkE and an OEP probe, and writing through the USB ISP and HID bootloaders; DFU
> and network OTA have not been run there). The Linux and Windows arm targets are **experimental**
> (not validated on real hardware). On Windows it works with WCH's stock driver as installed by WCH-LinkUtility — **no Zadig
> / WinUSB swap needed** (see [Windows](#windows-usb-driver)).

## Install

### From crates.io

```sh
cargo install ch32rv
```

### Prebuilt binaries

Download the archive for your platform from the [Releases] page and put `ch32rv` on your `PATH`.
Each archive ships with a `.sha256` checksum.

### Linux: USB permissions (udev)

Non-root access to the probes and bootloaders (WCH-Link, OEP probes, ISP and HID bootloaders) needs a udev rule. The prebuilt tarball bundles `60-ch32rv.rules`:

```sh
sudo cp 60-ch32rv.rules /etc/udev/rules.d/            # from the extracted tarball
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Installed via `cargo install` (no tarball)? Emit the same rule from the binary:

```sh
ch32rv doctor --emit-udev | sudo tee /etc/udev/rules.d/60-ch32rv.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

`ch32rv doctor` diagnoses enumeration, permissions, firmware, and probe mode, and suggests the next step.

### Windows: USB driver

No driver swap is needed. `ch32rv` works with either:

- **WCH's stock driver** (the one WCH-LinkUtility installs) — `ch32rv` reaches the probe through it
  directly, so `ch32rv` and WCH-LinkUtility coexist and **you do not need Zadig**. This path is
  Windows x86_64 only and somewhat slower than WinUSB.
- **WinUSB** — if the probe already presents as a WinUSB device (a clean machine often auto-installs
  it), `ch32rv` uses that. Only reach for Zadig if the probe shows up with no usable driver at all.

`ch32rv` tries WinUSB first and falls back to the stock WCH driver automatically. Run `ch32rv doctor`
if a probe is not found.

## Quick start

```sh
ch32rv probe list                       # find connected debug probes (WCH-Link, OEP)
ch32rv target info                      # identify the target (SKU / family / wiring / sizes)

ch32rv flash firmware.elf               # program (auto format, erase + verify + reset + run)
ch32rv flash app.bin --offset 0x08000000
ch32rv verify firmware.elf              # compare without writing (mismatch: exit 30)

ch32rv read --range 0x08000000+256 --format hex-dump
ch32rv erase --all
ch32rv reset

ch32rv gdb                              # GDB server on 127.0.0.1:3333 (HW + flash breakpoints)
ch32rv monitor --source dmdata          # runtime I/O (uart / sdi / dmdata / dmseq / rtt)
ch32rv capabilities                     # what this probe + target combination supports
```

Common global options (see `ch32rv --help`): `--probe <selector>` to pick a probe, `--chip <SKU|family>`
to pin the target (auto-detected otherwise, fail-closed on ambiguity), `--json` for machine-readable
output, `--yes` to skip confirmation on destructive operations, and `--dry-run` to plan without opening
a device. Exit codes and the JSON envelope are defined by the `ch32rv-contract` crate.

## Commands

| Command | Purpose |
|---|---|
| `flash` | Program the target with erase / verify / reset / confirm-run policies (`--preverify`, `--restore-unwritten`, `--repeat`, `--sdi`, `--monitor`) |
| `verify` / `read` / `write` | Compare against an image · dump / blank-check · raw memory or flash write |
| `erase` / `reset` | Erase (`--all` / `--region` / `--range`) · reset and run |
| `run` | HIL runner: flash, reset, stream runtime output (dmdata / rtt, stdin to the target), propagate a semihosting exit code |
| `recover` | Recovery: power-off, NRST, unprotect (mass-erase unbrick of read-protected parts) |
| `probe` | Manage the probe: `list`, `info`, firmware `info` / `check` / `update` (rewrite the probe's own firmware over IAP) / `exit-iap`, `mode get` |
| `target` | `info`, structured `option` bytes (`get` / `set` / `write-raw` / `reset`), `protect` |
| `dbg` / `gdb` | One-shot control (halt / resume / step / regs / reg / dmi) · GDB server |
| `monitor` | Runtime I/O: uart / sdi / dmdata / dmseq / rtt (stdin goes to the target on uart / dmdata / dmseq / rtt) |
| `db` / `capabilities` | Inspect the built-in device DB · probe×firmware×target capability matrix |
| `doctor` / `version` / `complete` | Environment diagnosis · versions · shell completions |
| `arduino` | Arduino IDE integration (`discovery` / `monitor` Pluggable protocols, `size` for `recipe.advanced_size`) |

`isp` writes through the chip's factory bootloader (USB or UART); `isp enter --via probe` puts
CH32X03x / CH32H417 in it over the debug wire. `boot` writes through custom bootloaders (DFU, HID).
`ota` writes over the network to a sketch that takes its own replacement (ArduinoCore-CH32RV's UDP upload, or espota).
`broker` keeps one probe (OEP or WCH-Link) open for several ch32rv commands at once, and other OEP
tools find and share it (OEP host guide §7.2: `oep/brokers/<unit_id>.json`, `oep.probe.share`).

## Library crates

`ch32rv` is built from crates published on crates.io. They are parts of the CLI, with no API or
semver promise of their own:

| Crate | What it provides |
|---|---|
| [`ch32rv-contract`](https://crates.io/crates/ch32rv-contract) | Exit codes, JSON result envelope, NDJSON progress events, operation policies |
| [`ch32rv-usb`](https://crates.io/crates/ch32rv-usb) | USB enumeration, probe selectors, per-device locking, transaction capture (nusb) |
| [`ch32rv-usb-wch-win`](https://crates.io/crates/ch32rv-usb-wch-win) | Windows: devices bound to WCH's stock driver (no WinUSB swap) |
| [`ch32rv-wchlink`](https://crates.io/crates/ch32rv-wchlink) | WCH-Link USB protocol (bulk protocol + IAP) |
| [`ch32rv-oep`](https://crates.io/crates/ch32rv-oep) | OEP v1 host: wire codec, transports, session |
| [`ch32rv-dmi`](https://crates.io/crates/ch32rv-dmi) | RISC-V Debug Module Interface + direct FLASH-controller access |
| [`ch32rv-target`](https://crates.io/crates/ch32rv-target) | Generated CH32 device DB: chip detection, flash geometry, option-byte layouts |
| [`ch32rv-flash`](https://crates.io/crates/ch32rv-flash) | Erase / program / verify / confirm-run orchestration |
| [`ch32rv-debug`](https://crates.io/crates/ch32rv-debug) | Run control, breakpoints, GDB server |
| [`ch32rv-isp`](https://crates.io/crates/ch32rv-isp) | WCH factory ISP bootloader client (USB and UART) |
| [`ch32rv-boot`](https://crates.io/crates/ch32rv-boot) | Custom bootloader clients (DFU, UF2, UART / RS-485, HID, network OTA) |

## Arduino IDE

The Arduino integration is protocol-level: `ch32rv arduino discovery` and `ch32rv arduino monitor`
implement the Pluggable Discovery / Monitor protocols; upload itself is a plain `ch32rv flash`.

## Documentation

The specification index is [docs/README.ja.md](docs/README.ja.md) (Japanese). The release plan is
[docs/release-plan.ja.md](docs/release-plan.ja.md); the changelog is [CHANGELOG.md](CHANGELOG.md)
(English / Japanese paired).

## Build from source

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
```

On Linux the build needs `libudev-dev` and `pkg-config` (used by the serial monitor):

```sh
sudo apt-get install -y libudev-dev pkg-config
```

## License

[MIT](LICENSE).

[Releases]: https://github.com/ch32-riscv-ug/ch32rv/releases
