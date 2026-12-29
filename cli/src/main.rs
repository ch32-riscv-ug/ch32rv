//! en: ch32rv CLI. A thin layer that only composes the library crates (docs/architecture.ja.md §2).
//! The WCH-LinkE-route surface is implemented (flash/verify/read/write/erase/reset/recover, run,
//! dbg + gdb, monitor, target/probe/db/capabilities, arduino), as are `isp` and `boot hid` /
//! `boot dfu`.
//!
//! ja: ch32rv CLI。library crate 群を組み合わせるだけの薄い層(docs/architecture.ja.md §2)。
//! WCH-LinkE 経路の機能は実装済み(flash/verify/read/write/erase/reset/recover、run、dbg+gdb、
//! monitor、target/probe/db/capabilities、arduino)。isp と boot hid / boot dfu も実装済み。

mod args;
mod auto_console;
mod boot_area;
mod broker;
mod broker_lock;
mod broker_wch;
mod cmd_arduino;
mod cmd_boot;
mod cmd_capabilities;
mod cmd_db;
mod cmd_dbg;
mod cmd_doctor;
mod cmd_flash;
mod cmd_gdb;
mod cmd_iap;
mod cmd_isp;
mod cmd_monitor;
mod cmd_ota;
mod cmd_probe;
mod cmd_recover;
mod cmd_run;
mod cmd_target;
mod cmd_uf2;
mod cmd_write;
mod config;
mod h417;
mod hid_serial;
mod mdns;
mod oep;
mod openocd;
mod optbytes;
mod parse;
mod progress;
mod session;
mod source;
mod uf2_drive;
mod usb_host;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{CommandFactory, FromArgMatches};

use args::*;
use ch32rv_contract::{self as contract, ErrorKind, ResultEnvelope};

fn main() -> std::process::ExitCode {
    // en: Started with OpenOCD's arguments (an IDE that starts OpenOCD for debugging): `gdb`.
    // ja: OpenOCD の引数で起動されたら(デバッグに OpenOCD を起動する IDE)`gdb` として。
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let argv = openocd::translate(&argv).unwrap_or(argv);
    let matches = Cli::command().get_matches_from(argv);
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    cli.probe_on_command_line = probe_on_command_line(&matches);
    JSON.store(cli.json, Ordering::Relaxed);
    // `--chip` > CH32RV_CHIP (clap reads both) > the config's `[defaults] chip`.
    if cli.chip.is_none() {
        cli.chip = config::default_chip();
    }
    // en: `auto` is "no --chip": detect the target and check it against nothing, spelled as a value
    // so an IDE recipe that always passes `--chip {build.ch32rv_chip}` can ask for it
    // (docs/freeze-decisions.ja.md §1). An empty value stays a usage error.
    // ja: `auto` は「--chip 無し」(検出して何とも照合しない)。常に `--chip {…}` を渡す recipe が値で
    // 頼めるように。空の値は usage の誤りのまま。
    if cli
        .chip
        .as_deref()
        .is_some_and(|c| c.trim().eq_ignore_ascii_case("auto"))
    {
        cli.chip = None;
    }
    // --replay: run against a recorded capture instead of hardware (mutually exclusive with --capture).
    if let Some(path) = cli.replay.as_deref() {
        if cli.capture.is_some() {
            eprintln!("error: --replay and --capture cannot be used together");
            return ErrorKind::Usage.exit_code().into();
        }
        if let Err(e) = ch32rv_usb::replay::start(path) {
            eprintln!("error: --replay: cannot load {}: {e}", path.display());
            return ErrorKind::Usage.exit_code().into();
        }
    }
    // Start USB transaction capture if requested (diagnostic; a failure to open the file only warns).
    if let Some(path) = cli.capture.as_deref()
        && let Err(e) = ch32rv_usb::capture::start(path)
    {
        warn(
            "capture-disabled",
            format!("--capture disabled: cannot write {}: {e}", path.display()),
        );
    }
    // GDB on Windows gives its server a pipe of 256 bytes for stderr and may not read it.
    #[cfg(windows)]
    let stderr = matches!(&cli.command, Command::Gdb(a) if a.pipe)
        .then(|| ch32rv_usb_wch_win::unblocked_stderr().ok())
        .flatten();
    let code = run_command(&cli);
    // A command that printed no envelope (gdb, a streaming monitor) still shows its warnings.
    for w in take_warnings() {
        eprintln!("warning[{}]: {}", w.code, w.msg);
    }
    // After a replay, note if the run diverged from the recording (a protocol change) or ran short.
    if let Some((divergences, underruns)) = ch32rv_usb::replay::summary()
        && (divergences > 0 || underruns > 0)
    {
        eprintln!(
            "warning: replay diverged from the recording ({divergences} write mismatch(es), {underruns} short read(s)) - the code may produce a different protocol than the capture"
        );
    }
    #[cfg(windows)]
    if let Some(e) = stderr {
        e.finish(std::time::Duration::from_secs(1));
    }
    code
}

/// The image file of a command that writes one to a target, and its `--format`.
fn image_to_write(c: &Command) -> Option<(&std::path::Path, ch32rv_contract::policy::ImageFormat)> {
    use ch32rv_contract::policy::ImageFormat::Auto;
    Some(match c {
        Command::Flash(a) => (a.file.as_path(), a.format),
        Command::Run(a) if !a.no_flash => (&a.elf, Auto),
        Command::Recover(a) => (a.image.as_deref()?, Auto),
        Command::Isp(a) => match &a.cmd {
            args::IspCmd::Flash { file, .. } => (file.as_path(), Auto),
            _ => return None,
        },
        Command::Boot(BootCmd::Hid(HidBootCmd::Flash { file, .. })) => (file, Auto),
        Command::Boot(BootCmd::Dfu(DfuCmd::Flash { file, format, .. }))
        | Command::Boot(BootCmd::Iap(IapBootCmd::Flash { file, format, .. }))
        | Command::Boot(BootCmd::Uf2(
            Uf2BootCmd::Flash { file, format, .. } | Uf2BootCmd::Convert { file, format, .. },
        ))
        | Command::Ota(OtaCmd::Flash { file, format, .. }) => (file.as_path(), *format),
        _ => return None,
    })
}

/// en: An image that says what it is built for (an ELF's `.ch32rv.info`, else the mark at 0x18,
/// which a .bin / .hex keeps) is held to it: against `--chip` here, by family (exit 23), else
/// against the chip found, on every route that learns it ([`session::IMAGE_CHIP`]).
/// `--allow-other-chip` skips both. An image that says nothing (other tools') is written as before.
/// A V203 image sent to a CH32V407 left it unable to start (2026-12-23).
/// ja: 対象を名乗る像(ELF の `.ch32rv.info`、無ければ 0x18 の印。.bin / .hex にも残る)の照合。
/// `--chip` があればここで family を比べ(exit 23)、見つけた石とはどの経路でも比べる。
/// `--allow-other-chip` ならどちらもしない。名乗らない像(ほかの道具のもの)は今までどおり書く。
/// V203 用の像を CH32V407 に書いて起動しなくしたことがある。
fn take_image_chip(cli: &Cli) -> Result<(), std::process::ExitCode> {
    if cli.allow_other_chip {
        return Ok(());
    }
    // An unreadable file, or a broken overlay, is the command's own error.
    let Some((file, format)) = image_to_write(&cli.command) else {
        return Ok(());
    };
    let (Ok(bytes), Ok(db)) = (std::fs::read(file), cmd_db::db_for(cli)) else {
        return Ok(());
    };
    let known = |n: &str| !db.families_for_chip_name(n).is_empty();
    let Some((series, part)) = ch32rv_flash::built_for(&bytes).or_else(|| {
        let base = ch32rv_flash::CODE_FLASH_START;
        let image = cmd_flash::parse_image(&bytes, format, file, None, base).ok()?;
        // Eight bytes that only look like a mark name no series of the DB.
        ch32rv_flash::marked_for(&image).filter(|(series, _)| known(series))
    }) else {
        return Ok(());
    };
    // A part the DB does not have is checked as its series.
    let Some(name) = [&part, &series].into_iter().find(|n| known(n)) else {
        warn(
            "image-chip-unknown",
            format!(
                "the image is built for {series}/{part}, which is not in the target DB: not checked against the chip"
            ),
        );
        return Ok(());
    };
    let Some(chip) = cli.chip.as_deref() else {
        let _ = session::IMAGE_CHIP.set(name.clone());
        return Ok(());
    };
    let asked = db.families_for_chip_name(chip);
    if db
        .families_for_chip_name(name)
        .iter()
        .any(|f| asked.contains(f))
    {
        // The chip is checked against --chip and against the image; once when they are the same.
        if !name.eq_ignore_ascii_case(chip) {
            let _ = session::IMAGE_CHIP.set(name.clone());
        }
        return Ok(());
    }
    Err(cmd_probe::fail(
        cli,
        canonical_name(&cli.command),
        ch32rv_contract::ErrorKind::TargetAmbiguous,
        format!(
            "the image is built for {series}/{part} (it says so itself), not for --chip {chip}"
        ),
        Some(session::IMAGE_CHIP_HINT),
    ))
}

/// en: A command that opens a WCH-Link itself borrows it from the Link's broker when one runs
/// (a monitor holds the Link through it), and hands it back when it returns. The commands that go
/// through the broker on their own (flash, verify, read, reset, target info, the dmdata / dmseq /
/// sdi / fixture-uart monitors) are not among them.
/// A broker of another ch32rv that keeps the Link through `--lock-timeout` is `Err` (exit 13).
/// ja: WCH-Link を自分で開くコマンドは、その Link のブローカーが動いていれば Link を借り、終わったら
/// 返す。自分でブローカーを通るコマンドは対象外。別の版のブローカーが `--lock-timeout` の後も
/// Link を持っていれば Err(exit 13)。
/// While a `gdb` session holds the Link's target, the command is refused, naming it
/// ([`oep::take_hold`]); otherwise it holds the target as long as it runs.
/// ja: gdb の session が target を持っていれば断る。そうでなければ走る間 hold を持つ。
fn borrow_link(
    cli: &Cli,
) -> Result<Option<(oep::TargetHold, broker::Lend)>, std::process::ExitCode> {
    if cli.core != 0 {
        return Ok(None);
    }
    use ch32rv_contract::policy::MonitorSource;
    let direct = match &cli.command {
        Command::Probe(p) => !matches!(p, ProbeCmd::List { .. }),
        Command::Target(t) => !matches!(t, TargetCmd::Info | TargetCmd::List { .. }),
        Command::Dbg(_)
        | Command::Erase(_)
        | Command::Recover(_)
        | Command::Capabilities
        | Command::Write(_)
        | Command::Run(_) => true,
        Command::Monitor(m) => {
            m.cmd.is_some() || matches!(m.source, Some(MonitorSource::Rtt | MonitorSource::Auto))
        }
        _ => false,
    };
    if !direct {
        return Ok(None);
    }
    let cmd = canonical_name(&cli.command);
    match oep::running_wch_broker(cli, "broker") {
        Some(a @ oep::OepAddr::Wch(_)) => {
            // The auto monitor opens beside a gdb session, and takes the Link when that ends.
            if matches!(&cli.command, Command::Monitor(m)
                if m.cmd.is_none() && m.source == Some(MonitorSource::Auto))
                && oep::gdb_holder(&a).is_some()
            {
                return Ok(None);
            }
            let hold = oep::take_hold(cli, cmd, &a)?;
            let oep::OepAddr::Wch(t) = &a else {
                return Ok(None);
            };
            match broker::lend(t) {
                Ok(l) => {
                    oep::link_borrowed();
                    Ok(Some((hold, l)))
                }
                Err(e) if e.other_version => Err(oep::broker_fail(cli, cmd, e)),
                Err(_) => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

fn run_command(cli: &Cli) -> std::process::ExitCode {
    // en: `--dry-run` is global, but only these commands honour it. Any other one refuses it before
    // touching a device, rather than doing the real thing (`erase --all --dry-run --yes` erased).
    // ja: `--dry-run` は global だが、効くのは下のものだけ。ほかは device に触れる前に断る(以前は
    // 無視して実行し、`erase --all --dry-run --yes` が本当に消した)。
    if cli.dry_run
        && !matches!(
            cli.command,
            Command::Probe(ProbeCmd::Firmware(FirmwareCmd::Update { .. }))
                | Command::Boot(BootCmd::Hid(HidBootCmd::Flash { .. }))
                | Command::Boot(BootCmd::Dfu(DfuCmd::Flash { .. }))
                | Command::Boot(BootCmd::Iap(IapBootCmd::Flash { .. }))
                | Command::Boot(BootCmd::Uf2(Uf2BootCmd::Flash { .. }))
                | Command::Ota(OtaCmd::Flash { .. })
        )
    {
        let name = canonical_name(&cli.command);
        return cmd_probe::fail(
            cli,
            name,
            ch32rv_contract::ErrorKind::Usage,
            format!("`{name}` does not support --dry-run yet; nothing was done"),
            Some(
                "--dry-run works with `probe firmware update`, `boot hid flash`, `boot dfu flash`, `boot iap flash`, `boot uf2 flash` and `ota flash`",
            ),
        );
    }
    // en: `--probe` names a debug probe; `boot` / `ota` write through none, and take the
    // device they write with `--device` (`CH32RV_PROBE` is not a mistake here: it names the
    // probe of the other commands). `isp --app-device` is now `isp --device`.
    // ja: `--probe` は debug probe だけ。boot は書く device を `--device` で受ける。
    if matches!(cli.command, Command::Boot(_) | Command::Ota(_)) && cli.probe_on_command_line {
        let name = canonical_name(&cli.command);
        let addr = cli.probe.as_deref().unwrap_or("<address>");
        return cmd_probe::fail(
            cli,
            name,
            ch32rv_contract::ErrorKind::Usage,
            format!("`{name}` writes through no debug probe; --probe names one"),
            Some(&format!("name the device to write with --device {addr}")),
        );
    }
    // en: Global flags that are accepted but not implemented are refused, not ignored
    // (docs/freeze-decisions.ja.md §9): a run that ignored them would do something else.
    // ja: 受け付けるが未実装の global は、無視せずに断る。
    let core_supported = cli.core == 0
        || (cli.core == 1
            && matches!(
                &cli.command,
                Command::Dbg(
                    args::DbgCmd::Halt { reset: false }
                        | args::DbgCmd::Resume { .. }
                        | args::DbgCmd::Step { .. }
                        | args::DbgCmd::Regs
                        | args::DbgCmd::Reg(_)
                        | args::DbgCmd::Dmi(_)
                ) | Command::Read(_)
                    | Command::Gdb(_)
            ));
    if !core_supported {
        let what = format!(
            "--core {} is not supported here: only --core 1 (a CH32H417's second core) with `gdb`, `read` or `dbg` (halt without --reset, resume, step, regs, reg, dmi)",
            cli.core
        );
        return cmd_probe::fail(
            cli,
            canonical_name(&cli.command),
            ch32rv_contract::ErrorKind::CapabilityUnsupported,
            what,
            None,
        );
    }
    // en: `--pins` names an OEP probe's pins, and `--release-dm` is the WCH-Link session's last
    // step: each is refused on a path where it would do nothing. The Arduino monitor learns its
    // address later, from the IDE. ja: `--pins` は OEP の probe のピン、`--release-dm` は WCH-Link の
    // session の後始末。効かない経路では断る。Arduino の monitor はアドレスを後で IDE から受ける。
    if (cli.pins.is_some() || cli.release_dm) && !matches!(cli.command, Command::Arduino(_)) {
        let name = canonical_name(&cli.command);
        let oep = match oep::oep_route(cli, name) {
            Ok(v) => v,
            Err(c) => return c,
        };
        let refused = if cli.pins.is_some() && !oep {
            Some("--pins names an OEP probe's pins; this command does not go to an OEP probe")
        } else if cli.release_dm && oep {
            Some("--release-dm is a WCH-Link session's last step; an OEP probe has no such step")
        } else {
            None
        };
        if let Some(m) = refused {
            return cmd_probe::fail(
                cli,
                name,
                ch32rv_contract::ErrorKind::CapabilityUnsupported,
                m,
                None,
            );
        }
    }
    oep::LOCK_WAIT_S.store(cli.lock_timeout, std::sync::atomic::Ordering::Relaxed);
    oep::LINK_TIMEOUT_S.store(
        cli.timeout.unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
    session::CONNECT_UNDER_RESET.store(
        cli.connect_under_reset,
        std::sync::atomic::Ordering::Relaxed,
    );
    session::RELEASE_DM.store(cli.release_dm, std::sync::atomic::Ordering::Relaxed);
    session::ATTACH_WAIT_S.store(
        cli.attach_wait.unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
    if let Some(pins) = &cli.pins {
        match oep::parse_pins(pins) {
            Ok(v) => {
                let _ = oep::PINS.set(v);
            }
            Err(m) => {
                return cmd_probe::fail(
                    cli,
                    canonical_name(&cli.command),
                    ch32rv_contract::ErrorKind::Usage,
                    m,
                    None,
                );
            }
        }
    }
    session::RESUME_OTHER_HARTS.store(
        !matches!(cli.command, Command::Dbg(_))
            || matches!(cli.command, Command::Dbg(DbgCmd::Resume { all: true })),
        std::sync::atomic::Ordering::Relaxed,
    );
    // An empty `--chip` (or CH32RV_CHIP) names nothing: a usage error, not "every family".
    if cli.chip.as_deref().is_some_and(|c| c.trim().is_empty()) {
        return cmd_probe::fail(
            cli,
            canonical_name(&cli.command),
            ch32rv_contract::ErrorKind::Usage,
            "--chip is empty",
            Some(
                "leave --chip out to detect the target, or name a family / SKU (`ch32rv db list`)",
            ),
        );
    }
    // A name the DB does not know stops here, before any probe is opened (it would stop after the
    // attach anyway, docs/freeze-decisions.ja.md §1): an IDE's board for a series ch32rv has no
    // name for fails without touching the bench. A broken `--db` overlay is left to the command.
    if let (Some(c), Ok(db)) = (cli.chip.as_deref(), cmd_db::db_for(cli))
        && db.families_for_chip_name(c).is_empty()
    {
        return cmd_probe::fail(
            cli,
            canonical_name(&cli.command),
            ch32rv_contract::ErrorKind::TargetNotInDb,
            format!("--chip {c} is not in the target DB"),
            Some(
                "name a family, series or SKU from `ch32rv db list`, or leave --chip out to detect the target",
            ),
        );
    }
    if let Err(c) = take_image_chip(cli) {
        return c;
    }
    let _lend = match borrow_link(cli) {
        Ok(l) => l,
        Err(c) => return c,
    };
    match &cli.command {
        Command::Version => cmd_version(cli),
        Command::Probe(ProbeCmd::List { watch }) => cmd_probe::list(cli, *watch),
        Command::Probe(ProbeCmd::Info) => cmd_probe::info(cli),
        Command::Probe(ProbeCmd::Mode(ModeCmd::Get)) => cmd_probe::mode_get(cli),
        Command::Probe(ProbeCmd::Mode(ModeCmd::Set { mode })) => cmd_probe::mode_set(cli, *mode),
        Command::Probe(ProbeCmd::Power(p)) => cmd_probe::power(cli, p),
        Command::Probe(ProbeCmd::Firmware(FirmwareCmd::Info)) => cmd_probe::firmware_info(cli),
        Command::Probe(ProbeCmd::Firmware(FirmwareCmd::Check { min })) => {
            cmd_probe::firmware_check(cli, min.as_deref())
        }
        Command::Probe(ProbeCmd::Firmware(FirmwareCmd::ExitIap)) => {
            cmd_probe::firmware_exit_iap(cli)
        }
        Command::Probe(ProbeCmd::Firmware(FirmwareCmd::Update { image })) => {
            cmd_probe::firmware_update(cli, image)
        }
        Command::Target(TargetCmd::List { identify }) => cmd_target::list(cli, *identify),
        Command::Target(TargetCmd::Info) => cmd_target::info(cli),
        Command::Target(TargetCmd::Opt(OptionCmd::Get)) => cmd_target::option_get(cli),
        Command::Target(TargetCmd::Opt(OptionCmd::WriteRaw { hex })) => {
            cmd_target::option_write_raw(cli, hex)
        }
        Command::Target(TargetCmd::Opt(OptionCmd::Set { kv })) => cmd_target::option_set(cli, kv),
        Command::Target(TargetCmd::Opt(OptionCmd::Reset)) => cmd_target::option_reset(cli),
        Command::Target(TargetCmd::Protect { state }) => cmd_target::protect(cli, *state),
        Command::Dbg(DbgCmd::Regs) => cmd_dbg::regs(cli),
        Command::Dbg(DbgCmd::Halt { reset }) => cmd_dbg::halt(cli, *reset),
        Command::Dbg(DbgCmd::Resume { .. }) => cmd_dbg::resume(cli),
        Command::Dbg(DbgCmd::Step { n }) => cmd_dbg::step(cli, *n),
        Command::Dbg(DbgCmd::Reg(sub)) => cmd_dbg::reg(cli, sub),
        Command::Dbg(DbgCmd::Dmi(sub)) => cmd_dbg::dmi(cli, sub),
        Command::Read(args) => cmd_dbg::read(cli, args),
        Command::Flash(args) => cmd_flash::flash(cli, args),
        Command::Verify(args) => cmd_flash::verify(cli, args),
        Command::Erase(args) => cmd_flash::erase(cli, args),
        Command::Reset(args) => cmd_flash::reset(cli, args),
        Command::Recover(args) => cmd_flash::recover(cli, args),
        Command::Doctor(args) => cmd_doctor::doctor(cli, args),
        Command::Monitor(args) => cmd_monitor::monitor(cli, args),
        Command::Gdb(args) => cmd_gdb::gdb(cli, args),
        Command::Db(DbCmd::List {
            family,
            verified_only,
        }) => cmd_db::list(cli, family.as_deref(), *verified_only),
        Command::Db(DbCmd::Info { sku }) => cmd_db::info(cli, sku),
        Command::Capabilities => cmd_capabilities::capabilities(cli),
        Command::Write(args) => cmd_write::write(cli, args),
        Command::Arduino(ArduinoCmd::Discovery) => cmd_arduino::discovery(cli),
        Command::Arduino(ArduinoCmd::Monitor { protocol }) => cmd_arduino::monitor(cli, protocol),
        Command::Arduino(ArduinoCmd::Size {
            elf,
            warn_data_percentage,
        }) => cmd_arduino::size(cli, elf, *warn_data_percentage),
        Command::Run(args) => cmd_run::run(cli, args),
        Command::Broker(BrokerCmd::Serve) => broker::serve(cli),
        Command::Broker(BrokerCmd::Endpoint) => broker::endpoint(cli),
        Command::Boot(BootCmd::Hid(HidBootCmd::Flash {
            file,
            usb_id,
            wait,
            device,
            erase,
            // Taken, but the HID bootloader cannot turn protection off (cmd_boot::hid_flash).
            unprotect: _,
        })) => cmd_boot::hid_flash(
            cli,
            "boot.hid.flash",
            file,
            usb_id.as_deref(),
            *wait,
            device.as_deref(),
            *erase,
        ),
        Command::Boot(BootCmd::Dfu(DfuCmd::Flash {
            file,
            format,
            at,
            device,
            erase,
            unprotect: _,
        })) => cmd_boot::dfu_flash(cli, file, *format, at.as_deref(), device.as_deref(), *erase),
        Command::Boot(BootCmd::Dfu(DfuCmd::Info { device })) => {
            cmd_boot::dfu_info(cli, device.as_deref())
        }
        Command::Boot(BootCmd::Iap(IapBootCmd::Flash {
            file,
            format,
            slot,
            device,
            wait,
            erase,
            // Taken, but the IAP cannot turn protection off.
            unprotect: _,
            no_activate,
        })) => cmd_iap::iap_flash(
            cli,
            "boot.iap.flash",
            file,
            *format,
            *slot,
            device.as_deref(),
            *wait,
            *erase,
            !no_activate,
        ),
        Command::Boot(BootCmd::Uf2(Uf2BootCmd::Flash {
            file,
            format,
            at,
            family,
            board_id,
            device,
            wait,
            erase,
            // Taken, but nothing in UF2 turns protection off.
            unprotect: _,
            entry_hint,
        })) => cmd_uf2::uf2_flash(
            cli,
            "boot.uf2.flash",
            &cmd_uf2::Uf2Flash {
                file,
                format: *format,
                at: at.as_deref(),
                family: family.as_deref(),
                board_id: board_id.as_deref(),
                device: device.as_deref(),
                wait: *wait,
                erase: *erase,
                entry_hint: entry_hint.as_deref(),
            },
        ),
        Command::Boot(BootCmd::Uf2(Uf2BootCmd::Convert {
            file,
            output,
            family,
            format,
            at,
        })) => cmd_uf2::uf2_convert(cli, file, *format, at.as_deref(), family.as_deref(), output),
        Command::Boot(BootCmd::Iap(IapBootCmd::Select { slot, device, wait })) => {
            cmd_iap::iap_select(cli, *slot, device.as_deref(), *wait)
        }
        Command::Boot(BootCmd::Iap(IapBootCmd::Reboot { device, wait })) => {
            cmd_iap::iap_reboot(cli, device.as_deref(), *wait)
        }
        Command::Ota(OtaCmd::Flash {
            file,
            format,
            device,
            password,
            host_port,
            erase,
            // Taken, but nothing on this route turns protection off.
            unprotect: _,
        }) => cmd_ota::flash(
            cli,
            "ota.flash",
            file,
            *format,
            device,
            password.as_deref(),
            *host_port,
            *erase,
        ),
        Command::Ota(OtaCmd::List { port, wait }) => cmd_ota::list(cli, *port, *wait),
        Command::Isp(a) => cmd_isp::isp(cli, a),
        Command::Complete(a) => cmd_complete(a.shell),
    }
}

/// en: Whether `--probe` was given on the command line at any level (a global arg is recorded
/// where it was written), as opposed to `CH32RV_PROBE`, which names the debug probe for every
/// command and is not a mistake on a command that has none.
/// ja: `--probe` がコマンド行で渡されたか(環境変数 `CH32RV_PROBE` と区別する)。
fn probe_on_command_line(m: &clap::ArgMatches) -> bool {
    if m.value_source("probe") == Some(clap::parser::ValueSource::CommandLine) {
        return true;
    }
    m.subcommand()
        .is_some_and(|(_, sub)| probe_on_command_line(sub))
}

/// `complete <shell>`: print a shell completion script to stdout (redirect it into your shell's
/// completion dir). Generated from the clap command tree, so it always matches the CLI.
fn cmd_complete(shell: Shell) -> std::process::ExitCode {
    let target = match shell {
        Shell::Bash => clap_complete::Shell::Bash,
        Shell::Zsh => clap_complete::Shell::Zsh,
        Shell::Fish => clap_complete::Shell::Fish,
        Shell::Powershell => clap_complete::Shell::PowerShell,
    };
    let mut cmd = Cli::command();
    clap_complete::generate(target, &mut cmd, "ch32rv", &mut std::io::stdout());
    std::process::ExitCode::SUCCESS
}

fn cmd_version(cli: &Cli) -> std::process::ExitCode {
    let git_rev = env!("CH32RV_GIT_REV");
    let stub_digest = ch32rv_flash::stub::stub_digest();
    // en: Embedded device-DB provenance (source rev + fingerprint) - docs/architecture.ja.md §3.
    // ja: 埋め込み device DB の来歴(source rev + 指紋)。architecture.ja.md §3 の再現性契約。
    let db = ch32rv_target::provenance();
    let mut env = ResultEnvelope::success("version");
    env.result = Some(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "git_rev": git_rev,
        "target_db": {
            "source": "ch32-device-data",
            "source_rev": db.source_rev,
            "digest": db.digest,
        },
        "flash_stub_digest": stub_digest,
        "build": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
    }));
    if cli.json {
        print_envelope(&env)
    } else {
        println!("ch32rv {} ({git_rev})", env!("CARGO_PKG_VERSION"));
        println!("contract:   {}", contract::CONTRACT_VERSION);
        println!(
            "target db:  ch32-device-data@{} ({})",
            db.source_rev.as_deref().unwrap_or("unknown"),
            db.digest
        );
        println!("flash stub: {stub_digest}");
        println!(
            "build:      {}-{}",
            std::env::consts::ARCH,
            std::env::consts::OS
        );
        std::process::ExitCode::SUCCESS
    }
}

/// en: `--json` given: warnings go into the envelope's `warnings[]`, not to stderr.
/// ja: `--json` のとき warning は stderr ではなく封筒の `warnings[]` へ。
static JSON: AtomicBool = AtomicBool::new(false);
static WARNINGS: Mutex<Vec<contract::envelope::Warning>> = Mutex::new(Vec::new());

/// en: A warning raised where no command's warning list is at hand (config, the address resolver,
/// a step deep in a command): `warning[code]: msg` on stderr, or with `--json` an entry of the
/// `warnings[]` of the envelope printed next (docs/cli.ja.md §3.5). It never fails the command.
/// ja: 手元に warning の一覧が無い所の warning。`--json` なら次に出す封筒の `warnings[]` へ入れる。
pub(crate) fn warn(code: &str, msg: impl Into<String>) {
    let msg = msg.into();
    if JSON.load(Ordering::Relaxed) {
        if let Ok(mut w) = WARNINGS.lock()
            && !w.iter().any(|x| x.code == code && x.msg == msg)
        {
            w.push(contract::envelope::Warning {
                code: code.to_owned(),
                msg,
            });
        }
    } else {
        eprintln!("warning[{code}]: {msg}");
    }
}

fn take_warnings() -> Vec<contract::envelope::Warning> {
    WARNINGS
        .lock()
        .map(|mut w| std::mem::take(&mut *w))
        .unwrap_or_default()
}

pub(crate) fn print_envelope(env: &ResultEnvelope) -> std::process::ExitCode {
    let pending = take_warnings();
    let merged;
    let env = if pending.is_empty() {
        env
    } else {
        let mut e = env.clone();
        e.warnings.extend(pending);
        merged = e;
        &merged
    };
    match serde_json::to_string(env) {
        Ok(s) => {
            println!("{s}");
            if env.ok {
                std::process::ExitCode::SUCCESS
            } else {
                env.error
                    .as_ref()
                    .map(|e| std::process::ExitCode::from(e.code))
                    .unwrap_or(contract::ExitCode::Internal.into())
            }
        }
        Err(e) => {
            eprintln!("ch32rv: internal error: failed to serialize result: {e}");
            contract::ExitCode::Internal.into()
        }
    }
}

/// en: Canonical command name (`cmd` in the JSON envelope; docs/contract/result.schema.json).
/// ja: command の正規名(JSON の `cmd`。docs/contract/result.schema.json)。
pub(crate) fn canonical_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Flash(_) => "flash",
        Command::Verify(_) => "verify",
        Command::Read(_) => "read",
        Command::Write(_) => "write",
        Command::Erase(_) => "erase",
        Command::Reset(_) => "reset",
        Command::Run(_) => "run",
        Command::Recover(_) => "recover",
        Command::Probe(p) => match p {
            ProbeCmd::List { .. } => "probe.list",
            ProbeCmd::Info => "probe.info",
            ProbeCmd::Power(_) => "probe.power",
            ProbeCmd::Mode(ModeCmd::Get) => "probe.mode.get",
            ProbeCmd::Mode(ModeCmd::Set { .. }) => "probe.mode.set",
            ProbeCmd::Firmware(FirmwareCmd::Info) => "probe.firmware.info",
            ProbeCmd::Firmware(FirmwareCmd::Check { .. }) => "probe.firmware.check",
            ProbeCmd::Firmware(FirmwareCmd::ExitIap) => "probe.firmware.exit-iap",
            ProbeCmd::Firmware(FirmwareCmd::Update { .. }) => "probe.firmware.update",
        },
        Command::Target(t) => match t {
            TargetCmd::List { .. } => "target.list",
            TargetCmd::Info => "target.info",
            TargetCmd::Opt(OptionCmd::Get) => "target.option.get",
            TargetCmd::Opt(OptionCmd::Set { .. }) => "target.option.set",
            TargetCmd::Opt(OptionCmd::Reset) => "target.option.reset",
            TargetCmd::Opt(OptionCmd::WriteRaw { .. }) => "target.option.write-raw",
            TargetCmd::Protect { .. } => "target.protect",
        },
        Command::Dbg(d) => match d {
            DbgCmd::Halt { .. } => "dbg.halt",
            DbgCmd::Resume { .. } => "dbg.resume",
            DbgCmd::Step { .. } => "dbg.step",
            DbgCmd::Regs => "dbg.regs",
            DbgCmd::Reg(_) => "dbg.reg",
            DbgCmd::Dmi(_) => "dbg.dmi",
        },
        Command::Monitor(m) => match &m.cmd {
            Some(MonitorCmd::List) => "monitor.list",
            Some(MonitorCmd::Sdi { .. }) => "monitor.sdi",
            None => "monitor",
        },
        Command::Gdb(_) => "gdb",
        Command::Isp(i) => match &i.cmd {
            IspCmd::List => "isp.list",
            IspCmd::Info => "isp.info",
            IspCmd::Enter { .. } => "isp.enter",
            IspCmd::Flash { .. } => "isp.flash",
            IspCmd::Verify { .. } => "isp.verify",
            IspCmd::Erase => "isp.erase",
            IspCmd::Config(IspConfigCmd::Get) => "isp.config.get",
            IspCmd::Config(IspConfigCmd::Set { .. }) => "isp.config.set",
            IspCmd::Reset => "isp.reset",
        },
        Command::Boot(b) => match b {
            BootCmd::Dfu(DfuCmd::Flash { .. }) => "boot.dfu.flash",
            BootCmd::Dfu(DfuCmd::Info { .. }) => "boot.dfu.info",
            BootCmd::Hid(HidBootCmd::Flash { .. }) => "boot.hid.flash",
            BootCmd::Uf2(Uf2BootCmd::Flash { .. }) => "boot.uf2.flash",
            BootCmd::Uf2(Uf2BootCmd::Convert { .. }) => "boot.uf2.convert",
            BootCmd::Iap(IapBootCmd::Flash { .. }) => "boot.iap.flash",
            BootCmd::Iap(IapBootCmd::Select { .. }) => "boot.iap.select",
            BootCmd::Iap(IapBootCmd::Reboot { .. }) => "boot.iap.reboot",
        },
        Command::Ota(o) => match o {
            OtaCmd::Flash { .. } => "ota.flash",
            OtaCmd::List { .. } => "ota.list",
        },
        Command::Db(d) => match d {
            DbCmd::List { .. } => "db.list",
            DbCmd::Info { .. } => "db.info",
        },
        Command::Capabilities => "capabilities",
        Command::Doctor(_) => "doctor",
        Command::Version => "version",
        Command::Complete(_) => "complete",
        Command::Broker(b) => match b {
            BrokerCmd::Serve => "broker.serve",
            BrokerCmd::Endpoint => "broker.endpoint",
        },
        Command::Arduino(a) => match a {
            ArduinoCmd::Discovery => "arduino.discovery",
            ArduinoCmd::Monitor { .. } => "arduino.monitor",
            ArduinoCmd::Size { .. } => "arduino.size",
        },
    }
}
