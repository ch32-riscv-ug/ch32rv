//! en: Command-tree definition. Mirrors the finalized tree of docs/cli.ja.md §2 into clap.
//! The shape (commands, flags, defaults) is fixed here regardless of implementation status.
//!
//! ja: コマンドツリー定義。docs/cli.ja.md §2 の完成形をそのまま clap に写す。
//! 実装状況に関わらず、体系(コマンド・フラグ・既定値)はここで固定する。

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};

use ch32rv_contract::policy::{
    ConfirmRunMode, EraseMode, ImageFormat, MonitorSource, RecoverMethod, ResetPolicy, VerifyMode,
};

#[derive(Parser)]
#[command(
    name = "ch32rv",
    version,
    about = "Flashing and debugging tool for WCH CH32 RISC-V microcontrollers",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    // en: Global options (docs/cli.ja.md §3.1).
    // ja: グローバルオプション(docs/cli.ja.md §3.1)。
    /// Probe selector: VID:PID[:SERIAL] | <serial> | serial:<sn> | name:<alias> | topology:<bus>-<ports> | an IDE port address as it is (/dev/ttyACM0, COM3, wchlink://<sn>, oep://<probe>[/<port>[/<target>]][?via=usb|bulk|hid|cdc|net|tcp:<host>:<port>|tty:<path>]). A debug probe only: isp / boot take the device they write with --device
    #[arg(long, global = true, env = "CH32RV_PROBE")]
    pub probe: Option<String>,
    /// en: Whether `--probe` was on the command line (not from `CH32RV_PROBE`). Set by main.
    /// ja: `--probe` がコマンド行にあったか(環境変数でなく)。main が入れる。
    #[arg(skip)]
    pub probe_on_command_line: bool,
    /// Target SKU or family (auto-detected when omitted; fail-closed on ambiguity)
    #[arg(long, global = true, env = "CH32RV_CHIP")]
    pub chip: Option<String>,
    /// Write an image even if it says it is built for another chip (an ELF's `.ch32rv.info`, or the
    /// mark at 0x18 of a .bin / .hex). What `--chip` itself is checked against is not changed
    #[arg(long, global = true)]
    pub allow_other_chip: bool,
    /// Core index: CH32H417 core 1 supports gdb, dbg (without reset) and read, over a WCH-Link or an OEP probe
    #[arg(long, global = true, default_value_t = 0)]
    pub core: u32,
    /// Debug speed: low|medium|high|<kHz>
    #[arg(long, global = true, default_value = "high")]
    pub speed: String,
    /// Attach with NRST asserted
    #[arg(long, global = true)]
    pub connect_under_reset: bool,
    /// Keep retrying the attach for up to this many seconds and halt the hart the moment it
    /// answers; meanwhile power-cycle the target or press its RESET. For firmware that sleeps or
    /// takes the debug pins right after boot, on a board whose NRST the probe cannot drive
    #[arg(long, global = true, value_name = "SECONDS")]
    pub attach_wait: Option<u64>,
    /// Leave the debug module inactive (DMCONTROL = 0) when done, and clear it before a reset
    /// that runs the target (H417: core 1 back to deep sleep, no debugger state left behind)
    #[arg(long, global = true)]
    pub release_dm: bool,
    /// An OEP probe's pins by role, for a probe whose labels name no port: swdio=<pin>,swclk=<pin>
    /// (or swio=<pin>), and nrst / rx / tx; a pin is the probe's channel name (GPIO0) or number.
    /// Used instead of the port's labels
    #[arg(long, global = true, value_name = "ROLE=PIN,...")]
    pub pins: Option<String>,
    /// Print the result as JSON on stdout
    #[arg(long, global = true)]
    pub json: bool,
    /// Progress output (default: bar on a tty, none otherwise)
    #[arg(long, global = true, value_enum)]
    pub progress: Option<ProgressMode>,
    /// Fail instead of prompting
    #[arg(long, global = true, env = "CH32RV_NON_INTERACTIVE")]
    pub non_interactive: bool,
    /// Skip confirmation for destructive operations
    #[arg(long, global = true)]
    pub yes: bool,
    /// Seconds to wait for the device lock
    #[arg(long, global = true, default_value_t = 10)]
    pub lock_timeout: u64,
    /// Override the transport timeout: how long one USB transfer may take (seconds)
    #[arg(long, global = true)]
    pub timeout: Option<u64>,
    /// How long a streaming command (`monitor`, `run`) runs before it stops (seconds); default: until Ctrl-C
    #[arg(long, global = true)]
    pub duration: Option<u64>,
    /// Target DB overlay (for trying new SKUs without rebuilding)
    #[arg(long, global = true, env = "CH32RV_DB")]
    pub db: Option<PathBuf>,
    /// Record USB/serial transactions to a file (a replay fixture)
    #[arg(long, global = true)]
    pub capture: Option<PathBuf>,
    /// Replay a captured session offline instead of using hardware (see --capture)
    #[arg(long, global = true)]
    pub replay: Option<PathBuf>,
    /// Plan only; do not open any device
    #[arg(long, global = true)]
    pub dry_run: bool,
    #[arg(short = 'v', long, global = true, action = ArgAction::Count)]
    pub verbose: u8,
    #[arg(short = 'q', long, global = true, action = ArgAction::Count)]
    pub quiet: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    Bar,
    Ndjson,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SwitchState {
    On,
    Off,
}

#[derive(Subcommand)]
pub enum Command {
    /// Program the target (with erase/verify/reset/confirm-run policies)
    Flash(FlashArgs),
    /// Flash, run, monitor output, and propagate the exit code (for HIL)
    Run(RunArgs),
    /// Runtime I/O (uart / sdi / dmdata / dmseq / rtt)
    Monitor(MonitorArgs),
    /// GDB server (never modifies flash on attach)
    Gdb(GdbArgs),
    /// Reset the target (default: reset, run, detach)
    Reset(ResetArgs),
    /// Compare target contents against an image (mismatch: exit 30)
    Verify(VerifyArgs),
    /// Read memory/flash: dump and blank check
    Read(ReadArgs),
    /// Erase flash (--all / --region / --range)
    Erase(EraseArgs),
    /// Raw memory/region write (advanced)
    Write(WriteArgs),
    /// One-shot execution control
    #[command(subcommand)]
    Dbg(DbgCmd),
    /// Identify and configure the target
    #[command(subcommand)]
    Target(TargetCmd),
    /// Manage the probe itself
    #[command(subcommand)]
    Probe(ProbeCmd),
    /// Diagnose a target that will not flash, and recover it (power-off / nrst / unprotect / unbrick / auto)
    Recover(RecoverArgs),
    /// Factory ISP route: the chip's own USB bootloader
    Isp(IspArgs),
    /// Custom bootloader route
    #[command(subcommand)]
    Boot(BootCmd),
    /// Network route: upload to a sketch that takes its own replacement (OTA)
    #[command(subcommand)]
    Ota(OtaCmd),
    /// Diagnose the environment and suggest next steps
    Doctor(DoctorArgs),
    /// Capability matrix: probe x firmware x target x operation
    Capabilities,
    /// Inspect the target DB
    #[command(subcommand)]
    Db(DbCmd),
    /// Show tool/contract/DB/stub versions
    Version,
    /// Generate shell completions
    Complete(CompleteArgs),
    /// The per-probe OEP broker (docs/oep-host.ja.md §7.2)
    #[command(subcommand)]
    Broker(BrokerCmd),
    /// Arduino IDE integration protocols (machine-facing: the IDE starts them; not listed in
    /// `--help`, `ch32rv arduino --help` still describes them)
    #[command(subcommand, hide = true)]
    Arduino(ArduinoCmd),
}

// en: §4.1 programming commands. / ja: §4.1 書き込み系。

#[derive(Args)]
pub struct FlashArgs {
    /// Input image (ELF / Intel HEX / bin / UF2)
    pub file: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ImageFormat,
    /// Load address for bin input (default: start of the code region)
    #[arg(long)]
    pub at: Option<String>,
    /// Erase before programming: chip (all of code flash) | sector (only the pages the image
    /// covers) | keep-store (keep the ELF's .ch32rv_store; with no STORE the same as sector) |
    /// none (refused where the writer always erases what it writes)
    #[arg(long, value_enum, default_value = "keep-store")]
    pub erase: EraseMode,
    /// Verify after programming. The RAM-loader paths always read back: readback only
    #[arg(long, value_enum, default_value = "readback")]
    pub verify: VerifyMode,
    /// If the chip is read-protected, turn the protection off first - this erases all of code
    /// flash - then write; nothing when it is not. The flag is the consent (no --yes needed)
    #[arg(long)]
    pub unprotect: bool,
    /// Skip programming when the contents already match
    #[arg(long)]
    pub preverify: bool,
    #[arg(long, value_enum, default_value = "run")]
    pub reset: ResetPolicy,
    /// How the target is stopped before it is written: auto (halt where it runs when the target's
    /// own USB is in use by a host - a USB peripheral a host has enumerated, or software USB
    /// (rv003usb) with a host's keep-alive - else reset-halt) | reset-halt (reset it and halt at
    /// the reset vector: the peripherals and a running watchdog start over) | halt (halt it where
    /// it runs, no reset: the watchdogs are frozen while it is halted and the IWDG is reloaded
    /// before each loader run). halt and auto hold a software USB's D- low while it is halted, so
    /// the host sees an unplug. Debug-probe writes only
    #[arg(long, value_enum, default_value = "auto")]
    pub before: BeforeMode,
    /// Confirm the target is actually running after reset (exit 50 on failure)
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "pc")]
    pub confirm_run: Option<ConfirmRunMode>,
    /// Set the SDI print state after programming
    #[arg(long, value_enum)]
    pub sdi: Option<SwitchState>,
    /// Start a monitor session right after programming
    #[arg(long, value_enum)]
    pub monitor: Option<MonitorSource>,
    /// Preserve unwritten bytes within erased sectors
    #[arg(long)]
    pub restore_unwritten: bool,
    /// Program repeatedly as targets are re-connected (production)
    #[arg(long)]
    pub repeat: bool,
    /// Programming path: the probe's own (WCH stub / FLASH controller), or ch32rv's RAM loader
    /// (the OEP path, run over plain DMI; for checking the loader on a WCH-Link)
    #[arg(long, value_enum, default_value = "auto", hide = true)]
    pub programmer: ProgrammerChoice,
}

/// How `flash` stops the target before writing (`--before`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BeforeMode {
    /// Halt where it runs when the target's USB is in use by a host, else reset-halt.
    Auto,
    /// Reset, then halt at the reset vector.
    ResetHalt,
    /// Halt where it runs (no reset); watchdogs frozen while halted.
    Halt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgrammerChoice {
    Auto,
    Loader,
}

#[derive(Args)]
pub struct VerifyArgs {
    pub file: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ImageFormat,
    /// Load address for bin input (default: start of the code region)
    #[arg(long)]
    pub at: Option<String>,
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("src").required(true).args(["range", "region"])))]
pub struct ReadArgs {
    /// Range to read: <addr>[+len|..end]
    #[arg(long)]
    pub range: Option<String>,
    /// Region name: code|system|option|eeprom|ram[+off][+len]
    #[arg(long)]
    pub region: Option<String>,
    /// Output file (- for stdout)
    #[arg(short, long)]
    pub out: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "bin")]
    pub format: ReadFormat,
    /// Blank check the range instead of dumping it (not blank: exit 30)
    #[arg(long)]
    pub blank_check: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReadFormat {
    /// Raw bytes.
    Bin,
    /// Human hex + ASCII dump (renamed from `hex` to avoid clashing with Intel HEX).
    HexDump,
    /// Intel HEX (the format `flash --format hex` reads).
    Ihex,
}

#[derive(Args)]
pub struct WriteArgs {
    /// Input: <FILE> | hex:<bytes> | word:<u32>
    pub source: String,
    /// Destination: <addr> | <region>[+off]
    #[arg(long)]
    pub at: String,
    #[arg(long, value_enum, default_value = "none")]
    pub erase: WriteErase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WriteErase {
    Auto,
    None,
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("scope").required(true).args(["all", "region", "range"])))]
pub struct EraseArgs {
    /// Erase the whole chip
    #[arg(long)]
    pub all: bool,
    /// Erase a named region
    #[arg(long)]
    pub region: Option<String>,
    /// Erase a range: <a>..<b>
    #[arg(long)]
    pub range: Option<String>,
}

#[derive(Args)]
pub struct ResetArgs {
    /// Halt after reset
    #[arg(long)]
    pub halt: bool,
    /// Reset the debug module only
    #[arg(long)]
    pub dm: bool,
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "pc")]
    pub confirm_run: Option<ConfirmRunMode>,
}

#[derive(Args)]
pub struct RunArgs {
    pub elf: PathBuf,
    /// Attach only; do not flash
    #[arg(long)]
    pub no_flash: bool,
    /// Runtime output source: dmdata (default), dmseq (sequenced + CRC), sdi (WCH SDI_Printf, output only) or rtt (all over DMI; stdin goes to the target)
    #[arg(long, value_enum)]
    pub source: Option<MonitorSource>,
    /// When to stop: `semihosting` (propagate the target's exit code) or `timeout` (stream for --duration). Default: timeout.
    #[arg(long, value_enum)]
    pub exit_on: Option<ExitOn>,
}

/// What ends a `run` (docs/cli.ja.md §4.1). The run length / safety cap comes from `--duration`.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ExitOn {
    /// Host RISC-V semihosting; propagate the target's SYS_EXIT code (bounded by --duration).
    Semihosting,
    /// Stream output for --duration seconds (or until Ctrl-C), then exit 0.
    Timeout,
}

#[derive(Args)]
pub struct RecoverArgs {
    /// How to recover. Omitted: diagnose only (nothing is written) and print the recommended
    /// method. `auto`: diagnose, then apply the recommendation (asks for confirmation).
    #[arg(long, value_enum)]
    pub method: Option<RecoverMethod>,
    /// An OEP probe's `--method nrst`: write this image (ELF / HEX / bin) instead of leaving the
    /// code flash erased (refused anywhere else)
    #[arg(long, value_name = "FILE")]
    pub image: Option<std::path::PathBuf>,
}

// en: §4.2 probe. / ja: §4.2 probe。

#[derive(Subcommand)]
pub enum ProbeCmd {
    /// List probes (--json includes every selector key)
    List {
        /// Keep watching hotplug events
        #[arg(long)]
        watch: bool,
    },
    /// Model / HW / firmware / mode / serial / interfaces + known-bad firmware check
    Info,
    /// Control power outputs
    #[command(subcommand)]
    Power(PowerCmd),
    /// RISC-V / DAP mode
    #[command(subcommand)]
    Mode(ModeCmd),
    /// Probe firmware: version info, known-bad check, IAP update
    #[command(subcommand)]
    Firmware(FirmwareCmd),
}

#[derive(Subcommand)]
pub enum PowerCmd {
    /// 3.3V output
    #[command(name = "3v3")]
    V3v3 {
        #[arg(value_enum)]
        state: SwitchState,
    },
    /// 5V output
    #[command(name = "5v")]
    V5 {
        #[arg(value_enum)]
        state: SwitchState,
    },
    /// Power cycle
    Cycle {
        #[arg(long, default_value_t = 300)]
        off_ms: u64,
    },
}

#[derive(Subcommand)]
pub enum ModeCmd {
    Get,
    Set {
        #[arg(value_enum)]
        mode: ProbeModeSet,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProbeModeSet {
    Riscv,
    Dap,
}

#[derive(Subcommand)]
pub enum FirmwareCmd {
    /// Version (raw / normalized / WCH notation), hash, known-bad check
    Info,
    /// For CI: exit 12 on a known-bad version or one below --min
    Check {
        #[arg(long)]
        min: Option<String>,
    },
    /// Leave IAP mode without writing (jumps to the application already in the probe)
    ExitIap,
    /// Enter IAP mode and write a user-supplied image
    Update {
        /// Probe firmware image: the application-only file from WCH-LinkUtility
        /// (Firmware_Link/FIRMWARE_CH32V305.bin for a WCH-LinkE), not the bootloader-bearing
        /// *_APP_IAP.bin. Not bundled - download WCH-LinkUtility from
        /// https://www.wch.cn/downloads/WCH-LinkUtility_ZIP.html (WCH's Chinese site only; the
        /// English site's page of the same name comes up empty), or take it from a MounRiver
        /// Studio install
        #[arg(long)]
        image: PathBuf,
    },
}

// en: §4.3 target. / ja: §4.3 target。

#[derive(Subcommand)]
pub enum TargetCmd {
    /// Every place a target can be reached (WCH-Links, OEP probe ports, CH32RV applications, ISP
    /// and HID bootloaders), as Arduino discovery lists them, nothing attached
    List {
        /// Read each place's chip: `oep` (the default) attaches to the OEP probe ports without
        /// halting; `all` also attaches through each WCH-Link, which halts its target and sets its
        /// clock
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "oep", value_name = "SCOPE")]
        identify: Option<IdentifyScope>,
    },
    /// Chip ID / SKU candidates / UID / sizes / protection / option summary / verified
    Info,
    /// Structured option bytes
    #[command(subcommand, name = "option")]
    Opt(OptionCmd),
    /// Read protection (turning it off implies a full erase)
    Protect {
        #[arg(value_enum)]
        state: SwitchState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IdentifyScope {
    Oep,
    All,
}

#[derive(Subcommand)]
pub enum OptionCmd {
    /// Show the option bytes: each key with its value and raw value
    Get,
    /// Change option bytes (the vocabulary of `isp config set`): read-protect=on|off
    /// write-protect=<mask> data0=<byte> data1=<byte> iwdg=sw|hw stop-reset=on|off
    /// standby-reset=on|off reset-pin=off|12ms|1ms|128us start-mode=boot|user ... (the options and
    /// values the family's WCH EVT names, from the device DB; `set` with a wrong key lists them);
    /// a USER field with no EVT name: user.<RM field>=<bit value>
    Set {
        #[arg(required = true)]
        kv: Vec<String>,
    },
    /// Restore factory defaults
    Reset,
    /// Raw value (expert)
    WriteRaw { hex: String },
}

// en: §4.4 dbg. / ja: §4.4 dbg。

#[derive(Subcommand)]
pub enum DbgCmd {
    /// Halt the hart and show where it stopped
    Halt {
        /// Reset the system first, then halt
        #[arg(long)]
        reset: bool,
    },
    /// Let the halted hart run
    Resume {
        /// H417 over a WCH-Link: resume the other core too
        #[arg(long)]
        all: bool,
    },
    /// Execute single instructions (N, default 1)
    Step { n: Option<u32> },
    /// Dump GPRs + pc (dpc)
    Regs,
    /// Read or write one register
    #[command(subcommand)]
    Reg(RegCmd),
    /// Direct DM register access (expert)
    #[command(subcommand)]
    Dmi(DmiCmd),
}

#[derive(Subcommand)]
pub enum RegCmd {
    /// x1..x31 | pc | csr:<addr>
    Read { name: String },
    /// x1..x31 | pc | csr:<addr> <value>
    Write { name: String, value: String },
}

#[derive(Subcommand)]
pub enum DmiCmd {
    Read { addr: String },
    Write { addr: String, value: String },
}

// en: §4.5 monitor. / ja: §4.5 monitor。

#[derive(Args)]
pub struct MonitorArgs {
    #[command(subcommand)]
    pub cmd: Option<MonitorCmd>,
    /// Default: `uart` on a WCH-Link; on an OEP probe the target's console by dmseq
    #[arg(long, value_enum)]
    pub source: Option<MonitorSource>,
    /// The serial port's path (default: the CDC of the probe --probe selects); with `--source hid`
    /// the device's VID:PID or HID path (default: the one with usage page 0xFF32 / usage 0x52)
    #[arg(long)]
    pub port: Option<String>,
    /// Baud rate of the UART (uart and fixture-uart only)
    #[arg(long, default_value_t = 115200)]
    pub baud: u32,
}

#[derive(Subcommand)]
pub enum MonitorCmd {
    /// List candidate monitor ports and their roles
    List,
    /// Enable/disable SDI print
    Sdi {
        #[arg(value_enum)]
        state: SwitchState,
    },
}

// en: §4.6 gdb / dap. / ja: §4.6 gdb / dap。

#[derive(Args)]
pub struct GdbArgs {
    #[arg(long, default_value = "127.0.0.1:3333")]
    pub listen: String,
    /// Reset the target and hold it at its reset vector when GDB connects
    #[arg(long)]
    pub reset_halt: bool,
    /// Refuse vFlash (load)
    #[arg(long)]
    pub no_flash: bool,
    /// Speak to GDB on stdin/stdout instead of TCP (`target extended-remote | ch32rv gdb --pipe`);
    /// the log goes to stderr
    #[arg(long, conflicts_with = "listen")]
    pub pipe: bool,
    /// Started with OpenOCD's arguments (docs/cli.ja.md §4.6): print OpenOCD's listening line
    #[arg(long, hide = true)]
    pub openocd: bool,
}

// en: §4.7 isp. / ja: §4.7 isp。

#[derive(Args)]
pub struct IspArgs {
    #[command(subcommand)]
    pub cmd: IspCmd,
    #[arg(long, global = true, value_enum, default_value = "usb")]
    pub transport: IspTransport,
    /// Serial port for the UART transport
    #[arg(long, global = true)]
    pub port: Option<String>,
    #[arg(long, global = true)]
    pub baud: Option<u32>,
    /// The device to write: the ISP bootloader (ch32rv-isp://<bus>-<ports>), or the running
    /// application that `--entry auto|dfu-detach|touch1200` asks to reboot into it (a serial port
    /// / ch32rv-app://<id> as the IDE names it | VID:PID[:SERIAL]); topology:<bus>-<ports> names
    /// either by position (the bootloader comes up where the application was);
    /// ch32rv-bootloader://WAIT_FOR_BOOT (the IDE's waiting port) waits at least 60 s for the one
    /// the user brings up. Without it, the only ISP device present (fail-closed; ISP devices carry
    /// no serial)
    #[arg(long, global = true, value_name = "ADDRESS")]
    pub device: Option<String>,
    /// Seconds to wait for the ISP device to appear, with an entry hint on stderr (0: fail at once)
    #[arg(long, global = true, value_name = "SECS", default_value_t = 0)]
    pub wait: u64,
    /// How to put the chip in its bootloader when no ISP device is present: `auto` = what the
    /// application `--device` names offers (DFU_DETACH to its DFU run-time interface, else the 1200 bps
    /// touch), else `--probe`'s debug wire; `dfu-detach` / `touch1200` / `probe` = that one only;
    /// `none` = it already is (default). Only the request to reboot is DFU: the image goes through
    /// WCH's ISP protocol, not DFU download
    #[arg(long, global = true, value_enum, default_value = "none")]
    pub entry: IspEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IspEntry {
    None,
    Auto,
    Probe,
    DfuDetach,
    Touch1200,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IspTransport {
    Usb,
    Uart,
}

#[derive(Subcommand)]
pub enum IspCmd {
    /// List ISP-mode devices (WCH-Link IAP devices shown separately)
    List,
    /// Chip / BTVER / UID / protection state
    Info,
    /// Put the chip in its bootloader: `--via probe` sets the boot mode over the debug wire
    /// of `--probe` and resets (CH32X03x, CH32H417)
    Enter {
        #[arg(long, value_enum, default_value = "probe")]
        via: IspVia,
    },
    /// Program code flash (bin / hex / elf), verify, and start the application
    Flash {
        file: PathBuf,
        /// chip (all of code flash first) | sector (the image's sectors, at least 8) | keep-store
        /// (as sector, but never into the ELF's .ch32rv_store) | none
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        #[arg(long, value_enum, default_value = "on")]
        verify: IspVerify,
        #[arg(long, value_enum, default_value = "run")]
        reset: IspReset,
        /// If the chip is read-protected, turn the protection off first - this erases all of code
        /// flash - then write; nothing when it is not. The flag is the consent (no --yes needed)
        #[arg(long)]
        unprotect: bool,
    },
    /// Compare code flash against an image (the bootloader compares)
    Verify { file: PathBuf },
    /// Erase all of code flash
    Erase,
    /// Option bytes: read protection, write protection, USER flags, DATA0/1
    #[command(subcommand)]
    Config(IspConfigCmd),
    /// Leave the bootloader and start the application
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IspVia {
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IspVerify {
    On,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IspReset {
    Run,
    None,
}

#[derive(Subcommand)]
pub enum IspConfigCmd {
    /// Show the option bytes: each key with its value and raw value
    Get,
    /// Change option bytes (the vocabulary of `target option set`): read-protect=on|off
    /// write-protect=<mask> data0=<byte> data1=<byte> iwdg=sw|hw stop-reset=on|off
    /// standby-reset=on|off reset-pin=off|12ms|1ms|128us start-mode=boot|user ... (the options and
    /// values the family's WCH EVT names, from the device DB; `set` with a wrong key lists them);
    /// a USER field with no EVT name: user.<RM field>=<bit value>
    Set {
        #[arg(required = true)]
        kv: Vec<String>,
    },
}

// en: §4.8 boot. / ja: §4.8 boot。

#[derive(Subcommand)]
pub enum BootCmd {
    /// USB DFU 1.1 download into an application that reflashes itself (DFU_DETACH first when it
    /// runs its DFU run-time interface). Select it with --device <serial port> |
    /// ch32rv-app://<id> | topology:<bus>-<ports> | VID:PID[:SERIAL]; the only DFU device when
    /// omitted
    #[command(subcommand)]
    Dfu(DfuCmd),
    /// rv003usb-style HID bootloader (UIAPduino, 1209:b803 / 1209:b003)
    #[command(subcommand)]
    Hid(HidBootCmd),
    /// WeAct's IAP bootloader on the CH32H417 Logic Analyzer V2 (1a86:fe17, three 304 KiB slots
    /// at 0x08006000 / 0x08052000 / 0x0809E000). Entered from a sketch's serial port (1200 bps),
    /// WeAct's logic analyzer (1a86:5537) or its USB-UART + DAP (1a86:5540), or found already up
    #[command(subcommand)]
    Iap(IapBootCmd),
    /// UF2 bootloaders, which are a USB drive (TinyUF2; the XIAO CH32X035 has it from the factory):
    /// write an image through the drive, or only make the .uf2 file
    #[command(subcommand)]
    Uf2(Uf2BootCmd),
}

#[derive(Subcommand)]
pub enum OtaCmd {
    /// Send an image to a running sketch, which checks it and restarts into it
    Flash {
        /// The whole code flash image, from 0x08000000
        file: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        format: ImageFormat,
        /// The board: ch32rv-ota://<host>[:port] as the IDE names it (ArduinoCore-CH32RV's UDP
        /// upload; a bare <host>[:port] is this one) | espota://<host>[:port] (arduino-esp32's
        /// espota.py protocol). The port is 3232 when left out
        #[arg(long, value_name = "ADDRESS")]
        device: String,
        /// The sketch's upload password (empty: none). CH32RV_OTA_PASSWORD keeps it out of the
        /// process list
        #[arg(long, env = "CH32RV_OTA_PASSWORD", hide_env_values = true)]
        password: Option<String>,
        /// espota: the TCP port of this host the board connects to (0: any free one), for a
        /// firewall that opens only one
        #[arg(long, value_name = "PORT", default_value_t = 0)]
        host_port: u16,
        /// The sketch that runs writes the new one, so the whole flash cannot be erased: sector |
        /// keep-store (chip and none are refused)
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        /// Accepted on every write route; nothing here can turn read protection off
        #[arg(long)]
        unprotect: bool,
    },
    /// Find the boards that take the UDP upload (a broadcast out of every interface)
    List {
        /// The UDP port the sketches listen on
        #[arg(long, default_value_t = 3232)]
        port: u16,
        /// Milliseconds to wait for the answers
        #[arg(long, value_name = "MS", default_value_t = 1000)]
        wait: u64,
    },
}

#[derive(Subcommand)]
pub enum IapBootCmd {
    /// Erase a slot, write an image into it and verify it; then make it the boot slot and run it
    Flash {
        file: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        format: ImageFormat,
        /// The slot: 0 (0x08006000), 1 (0x08052000), 2 (0x0809E000). An ELF / HEX goes to the slot
        /// at its first address (this must agree); a bin needs it
        #[arg(long)]
        slot: Option<u8>,
        /// The board: ch32rv-iap://<bus>-<ports> as the IDE names it | a sketch's serial port /
        /// ch32rv-app://<id> | topology:<bus>-<ports> | VID:PID[:SERIAL] | the waiting port
        /// (the only IAP bootloader or WeAct application when omitted)
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        /// Seconds to wait for the IAP bootloader when nothing can be asked for it (hold KEY at
        /// power-on)
        #[arg(long, value_name = "SECS", default_value_t = 30)]
        wait: u64,
        /// The IAP erases the slot it writes and keeps the rest: sector | keep-store (chip and none
        /// are refused)
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        /// Accepted on every write route; the IAP cannot turn read protection off
        #[arg(long)]
        unprotect: bool,
        /// Leave the board in its IAP bootloader after the write (the boot slot is not changed)
        #[arg(long)]
        no_activate: bool,
    },
    /// Make a slot the boot slot and run it (an empty slot is refused)
    Select {
        #[arg(long)]
        slot: u8,
        /// The board, as for `boot iap flash --device`
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        #[arg(long, value_name = "SECS", default_value_t = 30)]
        wait: u64,
    },
    /// Leave the IAP bootloader into the boot slot
    Reboot {
        /// The board, as for `boot iap flash --device`
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        #[arg(long, value_name = "SECS", default_value_t = 30)]
        wait: u64,
    },
}

#[derive(Subcommand)]
pub enum Uf2BootCmd {
    /// Copy an image onto the bootloader's drive as UF2; the board then restarts into it. The
    /// sketch that runs is asked for the bootloader first (DFU_DETACH or 1200 bps). An image that
    /// the bootloader would not start (another address or family, by the drive's CURRENT.UF2) is
    /// refused
    Flash {
        file: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        format: ImageFormat,
        /// The address a bin is linked at (0x4000 behind the XIAO CH32X035's bootloader)
        #[arg(long, value_name = "ADDRESS")]
        at: Option<String>,
        /// The UF2 family ID (CH32X035: 0x699b62ec); a .uf2 file's own, or the drive's, when
        /// omitted
        #[arg(long, value_name = "ID")]
        family: Option<String>,
        /// Take only a drive whose INFO_UF2.TXT has this Board-ID
        #[arg(long, value_name = "ID")]
        board_id: Option<String>,
        /// The board: ch32rv-uf2://<bus>-<ports> (its drive) | a sketch's serial
        /// port / ch32rv-app://<id> | topology:<bus>-<ports> | VID:PID[:SERIAL] | the waiting port
        /// (the only UF2 drive when omitted)
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        /// Seconds to wait for the drive
        #[arg(long, value_name = "SECS", default_value_t = 30)]
        wait: u64,
        /// The bootloader erases the pages it writes and keeps the rest: sector | keep-store
        /// (chip and none are refused)
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        /// Accepted on every write route: a UF2 bootloader cannot turn read protection off, nor
        /// tell of it
        #[arg(long)]
        unprotect: bool,
        /// How this board's bootloader is brought up by hand, shown while waiting for it
        #[arg(long, value_name = "TEXT")]
        entry_hint: Option<String>,
    },
    /// Make a .uf2 file from an ELF / HEX / bin (no device): 256-byte blocks, addresses counted
    /// from the start of code flash (0x0800_4000 is 0x4000)
    Convert {
        file: PathBuf,
        /// The file to write
        #[arg(short, long, value_name = "FILE")]
        output: PathBuf,
        /// The UF2 family ID (CH32X035: 0x699b62ec); a .uf2 file's own when omitted
        #[arg(long, value_name = "ID")]
        family: Option<String>,
        #[arg(long, value_enum, default_value = "auto")]
        format: ImageFormat,
        /// The address a bin is linked at
        #[arg(long, value_name = "ADDRESS")]
        at: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum DfuCmd {
    /// Write an image from the start of code flash (block 0 = the first flash byte)
    Flash {
        file: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        format: ImageFormat,
        /// Load address for bin input (default: start of the code region)
        #[arg(long)]
        at: Option<String>,
        /// The DFU device: a serial port / ch32rv-app://<id> as the IDE names it |
        /// topology:<bus>-<ports> | VID:PID[:SERIAL] (the only DFU device when omitted)
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        /// The device erases the blocks it is sent and keeps the rest: sector | keep-store
        /// (chip and none are refused)
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        /// Accepted on every write route; nothing here: the running application rewrites its
        /// own flash, read protection or not
        #[arg(long)]
        unprotect: bool,
    },
    /// Show the DFU device and its state
    Info {
        /// The DFU device, as for `boot dfu flash --device`
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum HidBootCmd {
    /// Program a bin / hex / elf through the HID bootloader and start it
    Flash {
        file: PathBuf,
        /// Override bootloader USB identity (VID:PID, e.g. 1209:b803)
        #[arg(long)]
        usb_id: Option<String>,
        /// Seconds to wait for the bootloader to appear, with an entry hint on stderr (0: fail at once)
        #[arg(long, value_name = "SECS", default_value_t = 30)]
        wait: u64,
        /// The bootloader, by position: ch32rv-hid://<bus>-<ports> as the IDE names it |
        /// topology:<bus>-<ports> (the first one found when omitted)
        #[arg(long, value_name = "ADDRESS")]
        device: Option<String>,
        /// The bootloader erases the pages it writes and keeps the rest: sector | keep-store
        /// (chip and none are refused)
        #[arg(long, value_enum, default_value = "keep-store")]
        erase: EraseMode,
        /// Accepted on every write route: the HID bootloader cannot turn read protection off,
        /// so a protected chip is refused with the way that can (a debug probe)
        #[arg(long)]
        unprotect: bool,
    },
}

// en: §4.9 db and §4.10 misc. / ja: §4.9 db、§4.10 その他。

#[derive(Subcommand)]
pub enum DbCmd {
    /// The SKUs the DB knows
    List {
        /// Only this family
        #[arg(long)]
        family: Option<String>,
        /// Only SKUs verified on hardware
        #[arg(long)]
        verified_only: bool,
    },
    /// One SKU: chip id, sizes, flash geometry, debug interface, whether verified
    Info { sku: String },
}

#[derive(Args)]
pub struct DoctorArgs {
    /// Emit udev rules
    #[arg(long)]
    pub emit_udev: bool,
}

#[derive(Args)]
pub struct CompleteArgs {
    #[arg(value_enum)]
    pub shell: Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

#[derive(Subcommand)]
pub enum BrokerCmd {
    /// Where the probe's broker listens (`--json`: result {endpoint: "127.0.0.1:<port>" | null, pid, transport, version, implementation, file})
    Endpoint,
    /// Run the broker (started by the commands that use the probe; not for users)
    #[command(hide = true)]
    Serve,
}

#[derive(Subcommand)]
pub enum ArduinoCmd {
    /// Pluggable Discovery protocol (stdio JSON)
    Discovery,
    /// Pluggable Monitor protocol (stdio JSON)
    Monitor {
        /// The `protocol` DESCRIBE reports (the platform's `pluggable_monitor.pattern.<protocol>`)
        #[arg(long, default_value = "serial", value_parser = ["serial", "wchlink", "oep", "ch32rv-app", "ch32rv-isp", "ch32rv-hid", "ch32rv-iap", "ch32rv-ota", "ch32rv-bootloader"])]
        protocol: String,
    },
    /// Sketch size for `recipe.advanced_size.pattern`: one JSON line from the ELF's
    /// `_ch32rv_size_*` symbols (no device needed)
    Size {
        /// The linked sketch (ELF)
        elf: std::path::PathBuf,
        /// Warn when global variables take more than this share of the RAM limit
        /// (`build.warn_data_percentage`)
        #[arg(long, value_name = "PERCENT", default_value_t = 75)]
        warn_data_percentage: u32,
    },
}
