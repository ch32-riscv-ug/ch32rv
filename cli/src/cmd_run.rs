//! en: `run` (docs/cli.ja.md §4.1) - the HIL runner: flash an image (unless `--no-flash`), reset to
//! run, stream the target's runtime output (dmdata or rtt, stdin going back to the target), and
//! end on either a timeout or a semihosting exit whose code is propagated. Self-contained over the
//! Debug Module. Under `--json` the output goes to stderr as `output` events and stdout carries
//! only the result envelope.
//! ja: `run`。HIL 用ランナー。書込→reset 実行→runtime 出力(dmdata / rtt、stdin は target へ)を
//! 流し、timeout か semihosting の exit(コードを伝搬)で終わる。DM 上で自己完結。`--json` では
//! 出力は stderr の `output` event、stdout は envelope のみ。

use std::process::ExitCode;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use ch32rv_contract::policy::{ImageFormat, MonitorSource};
use ch32rv_contract::{ErrorKind, Warning};
use ch32rv_dmi::RegName;
use ch32rv_flash::params_for_family;

use crate::args::{Cli, ExitOn, RunArgs};
use crate::cmd_flash::LinkHint;
use crate::cmd_probe::{fail, select_entry};
use crate::parse;
use crate::session::Session;
use crate::source::{self, DmiSource, Sink};

/// RISC-V semihosting call sequence: `slli x0,x0,0x1f; ebreak; srai x0,x0,7`.
const SEMI_SLLI: u32 = 0x01f0_1013;
const SEMI_EBREAK: u32 = 0x0010_0073;
const SEMI_SRAI: u32 = 0x4070_5013;
/// Semihosting operations we service.
const SYS_WRITEC: u32 = 0x03;
const SYS_WRITE0: u32 = 0x04;
const SYS_EXIT: u32 = 0x18;
const SYS_EXIT_EXTENDED: u32 = 0x20;
/// `ADP_Stopped_ApplicationExit` - a plain SYS_EXIT reason that means "exited normally".
const ADP_APPLICATION_EXIT: u32 = 0x2_0026;

enum ExitMode {
    /// Stream output until this deadline (None = until Ctrl-C), then exit 0.
    Timeout(Option<Duration>),
    /// Service semihosting; propagate the target's SYS_EXIT code (bounded by `cap`).
    Semihosting { cap: Duration },
}

/// Is `(before, at, after)` the RISC-V semihosting `slli/ebreak/srai` sequence?
fn is_semihosting_seq(before: u32, at: u32, after: u32) -> bool {
    before == SEMI_SLLI && at == SEMI_EBREAK && after == SEMI_SRAI
}

pub fn run(cli: &Cli, args: &RunArgs) -> ExitCode {
    const CMD: &str = "run";
    // The run length / safety cap is --duration (transport --timeout stays per-transfer).
    let exit_mode = match args.exit_on {
        Some(ExitOn::Semihosting) => ExitMode::Semihosting {
            cap: Duration::from_secs(cli.duration.unwrap_or(60)),
        },
        None | Some(ExitOn::Timeout) => ExitMode::Timeout(cli.duration.map(Duration::from_secs)),
    };

    // run streams over DMI only (probe-agnostic, no CDC involved): dmdata (default), dmseq, sdi
    // or rtt.
    let source = args.source.unwrap_or(MonitorSource::Dmdata);
    if matches!(source, MonitorSource::Uart | MonitorSource::FixtureUart) {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            "run streams over DMI: --source dmdata, dmseq, sdi or rtt (uart / fixture-uart are `monitor` sources)",
            None,
        );
    }

    let bytes = if args.no_flash {
        Vec::new()
    } else {
        match std::fs::read(&args.elf) {
            Ok(d) => d,
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    format!("read {}: {e}", args.elf.display()),
                    None,
                );
            }
        }
    };

    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    if entry.mode != ch32rv_contract::ProbeMode::Riscv {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            "run requires a probe in RISC-V mode",
            None,
        );
    }
    let (speed, mut warnings) = match parse::speed(&cli.speed) {
        Ok(v) => v,
        Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
    };
    let timeout = Duration::from_millis(cli.timeout.map(|s| s * 1000).unwrap_or(3000));
    let mut session = match Session::attach(
        &entry,
        speed,
        timeout,
        Duration::from_secs(cli.lock_timeout),
        cli.chip.as_deref(),
        cli.db.as_deref(),
        &mut warnings,
    ) {
        Ok(s) => s,
        Err(e) => return crate::cmd_probe::session_error(cli, CMD, e),
    };

    // Program the image (unless --no-flash).
    if !args.no_flash {
        let family = session.attach.family_byte;
        let fp = params_for_family(family);
        let image = match crate::cmd_flash::parse_image(
            &bytes,
            ImageFormat::Auto,
            &args.elf,
            None,
            ch32rv_flash::CODE_FLASH_START,
        ) {
            Ok(i) => i,
            Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
        };
        if let Some(capacity) = session.flash_capacity().0
            && let Err(e) = image.check_within_flash(ch32rv_flash::CODE_FLASH_START, capacity)
        {
            return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None);
        }
        if let Err((m, hint)) = crate::cmd_target::check_ram(
            session.db(),
            session.attach.chip_id,
            cli.chip.as_deref(),
            &bytes,
        ) {
            return fail(cli, CMD, ErrorKind::Usage, m, Some(hint));
        }
        if let Some(fp) = fp {
            // en: Erase before programming, as `flash` does. The stub path is a full-region programmer
            // that expects erased flash: writing into programmed flash without an erase is refused by
            // the probe (`0x55`) or - on the CH549 Link, fw 2.12 - simply never answers, so `run`
            // failed with `transfer timed out` at the image's first address on every attempt while the
            // same image flashed fine through `flash` (which erases). A WCH-LinkE tolerated it, which
            // is why the runner worked on the rest of the bench. `run` always programs a whole image
            // from the flash base, so the chip erase `flash --erase auto` would pick is the right one.
            // ja: `flash` と同じく書込前に消去する。stub 経路は消去済み flash を前提にした全 region
            // 書込器で、消去せずに書くと probe が拒否する(`0x55`)か、CH549 Link(fw 2.12)では**応答が
            // 返ってこない** — `run` は image 先頭で必ず `transfer timed out` になっていた(同じ image が
            // 消去を伴う `flash` では通る)。WCH-LinkE が黙認するのでベンチの他機では動いていた。`run` は
            // 常に flash 先頭から image 全体を焼くので、`flash --erase auto` が選ぶ chip erase でよい。
            if let Err(e) = session.link().erase_flash() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("erasing the flash before writing it failed: {e}"),
                    e.link_hint(),
                );
            }
            // One contiguous region, as the stub path requires - see `Image::program_span`: only the
            // first `write_flash` of a session takes effect, and an ELF's `.data` initialiser arrives
            // as a segment of its own behind `.text`, so anything else loses the tail of the image.
            for seg in image.program_span(fp.data_packet_size as u32).iter() {
                if let Err(e) = session.link().write_flash(seg.addr, &seg.data, &fp, |_| {}) {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("writing the flash at {:#010x} failed: {e}", seg.addr),
                        e.link_hint(),
                    );
                }
            }
        } else {
            let db_family = crate::cmd_target::db_family_of(&mut session);
            let Some(plan) = ch32rv_flash::loader::plan_for_family(&db_family) else {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    format!("flashing family 0x{family:02x} is not supported"),
                    None,
                );
            };
            // As `flash`: a CH32H417's reset-halt lets the copied code run, so it is halted where
            // it is.
            let halted = if db_family.eq_ignore_ascii_case("CH32H417") {
                session.dm().halt()
            } else {
                session.dm().reset_halt()
            };
            if let Err(e) = halted {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("could not halt the target before writing its flash: {e}"),
                    Some(crate::cmd_flash::HALT_HINT),
                );
            }
            let mut target = ch32rv_dmi::DmTarget::new(session.link());
            if db_family.eq_ignore_ascii_case("CH32H417") {
                crate::cmd_target::stop_dma(&mut target, &db_family);
            }
            if let Err(e) =
                ch32rv_flash::loader::program(&mut target, plan, &image.segments, &mut |_, _| {})
            {
                return fail(
                    cli,
                    CMD,
                    crate::cmd_flash::loader_error_kind(&e),
                    e.to_string(),
                    e.link_hint(),
                );
            }
        }
    }

    // Reset to run the freshly programmed image. For semihosting the ebreak-debug CSR is set
    // *after* the reset (so a core reset cannot clear it) and *before* the source is opened (the
    // rtt scan lets the core run between attempts, and an ebreak must already trap to debug mode).
    // en: Reset over DMI and catch the hart at its reset vector (`DebugModule::reset_halt`), then arm
    // semihosting while it sits there; the source open / stream resumes it. Not the probe's own soft
    // reset: on a CH549 WCH-Link (fw 2.12) + CH32V103 that let the image run ahead, and the halt sent
    // afterwards landed at `dpc = 0x2e`, past the program's first semihosting call, so `--exit-on
    // semihosting` waited out its cap. A WCH-LinkE (fw 2.22) raises haltreq before its PFIC system
    // reset, so the hart comes up halted there (wire capture, 2026-09-25) - which is why only the
    // CH549 bench failed. The DMI reset-halt is correct on both.
    // ja: DMI で reset し hart を reset vector で捕まえ(`DebugModule::reset_halt`)、止まっている間に
    // semihosting を仕込む。resume は source を開いた後に stream が行う。probe 自身の soft reset を使わない
    // のは、CH549 の WCH-Link(fw 2.12)+ CH32V103 では image が先に走り、後から送った halt が
    // `dpc = 0x2e`(最初の semihosting 呼出の後)に落ちて `--exit-on semihosting` が cap まで待ったため。
    // WCH-LinkE(fw 2.22)は system reset の前に haltreq を立てるので hart は止まって出てくる(2026-09-25
    // の線 capture)— 落ちたのが CH549 だけだった理由。DMI の reset-halt はどちらでも正しい。
    let _ = session.dm().reset_halt();
    {
        let mut dm = session.dm();
        let _ = dm.halt();
        if matches!(exit_mode, ExitMode::Semihosting { .. }) {
            let _ = dm.enable_ebreak_debug();
        }
    }
    let mut src = match DmiSource::open(&mut session, source, &mut warnings) {
        Ok(s) => s,
        Err(e) => return crate::cmd_monitor::open_error(cli, CMD, e),
    };
    if !cli.json {
        eprintln!(
            "run: {} via {} (Ctrl-C to stop; stdin goes to the target)",
            src.name(),
            entry.dev.serial().unwrap_or("?")
        );
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
    }
    let input = source::spawn_reader(std::io::stdin());

    match exit_mode {
        ExitMode::Timeout(dur) => {
            run_stream(cli, CMD, &mut session, &mut src, &input, dur, warnings)
        }
        ExitMode::Semihosting { cap } => {
            run_semihosting(cli, CMD, &mut session, &mut src, &input, cap, warnings)
        }
    }
}

/// Stream the source's output until the deadline (or forever), then exit 0.
fn run_stream(
    cli: &Cli,
    cmd: &str,
    session: &mut Session,
    src: &mut DmiSource,
    input: &Receiver<Vec<u8>>,
    dur: Option<Duration>,
    warnings: Vec<Warning>,
) -> ExitCode {
    let deadline = dur.map(|d| Instant::now() + d);
    // Open leaves the core halted; the sources only move while it runs.
    let _ = session.dm().resume();
    let mut sink = Sink::new(cli, src.name());
    let result = source::stream(session, src, &mut sink, input, deadline);
    sink.finish();
    if let Err(e) = result {
        return fail(
            cli,
            cmd,
            source::dmi_error_kind(&e),
            format!("{} stream failed: {e}", src.name()),
            None,
        );
    }
    if cli.json {
        let mut env = ch32rv_contract::ResultEnvelope::success(cmd);
        env.result = Some(serde_json::json!({ "exit": 0, "reason": "timeout" }));
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        ExitCode::SUCCESS
    }
}

/// Run, servicing semihosting calls, until SYS_EXIT (propagate the code) or the safety cap.
/// The caller has already enabled ebreak-to-debug-mode on the (halted) core.
fn run_semihosting(
    cli: &Cli,
    cmd: &str,
    session: &mut Session,
    src: &mut DmiSource,
    input: &Receiver<Vec<u8>>,
    cap: Duration,
    warnings: Vec<Warning>,
) -> ExitCode {
    let deadline = Instant::now() + cap;
    let mut sink = Sink::new(cli, src.name());
    let mut semi = Sink::new(cli, "semihosting");
    let mut pending = Vec::new();
    let _ = session.dm().resume();
    loop {
        if Instant::now() >= deadline {
            sink.finish();
            semi.finish();
            let msg = format!(
                "run: the target neither exited nor stopped within {} s",
                cap.as_secs()
            );
            return fail(
                cli,
                cmd,
                ErrorKind::RunTimeout,
                msg,
                Some(
                    "raise --duration, or use --exit-on timeout when running out the clock is a pass",
                ),
            );
        }
        // Exchange runtime output / stdin while running (an rtt poll leaves a halted core halted).
        source::drain_input(input, &mut pending);
        if let Ok(b) = src.poll(session, &mut pending) {
            source::report_notices(src, &mut sink);
            sink.write(&b);
        }
        let mut dm = session.dm();
        match dm.is_halted() {
            Ok(false) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Ok(true) => {}
            Err(_) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
        }
        // Halted: is it a semihosting call?
        let Ok(dpc) = dm.read_reg(RegName::Pc) else {
            let _ = dm.resume();
            continue;
        };
        let at = dm.read_mem(dpc, 4).ok();
        let before = dm.read_mem(dpc.wrapping_sub(4), 4).ok();
        let after = dm.read_mem(dpc.wrapping_add(4), 4).ok();
        let w = |o: &Option<Vec<u8>>| {
            o.as_ref()
                .filter(|v| v.len() == 4)
                .map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
        };
        match (w(&before), w(&at), w(&after)) {
            (Some(b), Some(a), Some(af)) if is_semihosting_seq(b, a, af) => {
                let op = dm.read_reg(RegName::Gpr(10)).unwrap_or(0); // a0
                let arg = dm.read_reg(RegName::Gpr(11)).unwrap_or(0); // a1
                match op {
                    SYS_EXIT | SYS_EXIT_EXTENDED => {
                        let code = semihosting_exit_code(&mut dm, op, arg);
                        sink.finish();
                        semi.finish();
                        // en: The process exit is the tool's own code only (docs/freeze-decisions
                        // §6): 0 for a target exit of 0, `target-exit` (60) otherwise, with the
                        // target's code in `result.exit` and the message - never the target's code
                        // as the process's (it collided with the tool's 10..70, and 256 was 0).
                        // ja: process の exit は tool のコードだけ。target が 0 なら 0、それ以外は
                        // target-exit(60)で、target のコードは `result.exit` と文面に入れる。
                        let mut env = if code == 0 {
                            ch32rv_contract::ResultEnvelope::success(cmd)
                        } else {
                            ch32rv_contract::ResultEnvelope::failure(
                                cmd,
                                ErrorKind::TargetExit,
                                format!("run: the target exited with code {code}"),
                            )
                        };
                        env.result = Some(serde_json::json!({ "exit": code }));
                        env.warnings = warnings;
                        if cli.json {
                            return crate::print_envelope(&env);
                        }
                        if code == 0 {
                            return ExitCode::SUCCESS;
                        }
                        eprintln!(
                            "ch32rv: error[target-exit]: run: the target exited with code {code}"
                        );
                        return ErrorKind::TargetExit.exit_code().into();
                    }
                    SYS_WRITE0 => {
                        // a1 -> NUL-terminated string.
                        let mut addr = arg;
                        'outer: for _ in 0..1024 {
                            let Ok(chunk) = dm.read_mem(addr, 16) else {
                                break;
                            };
                            for &byte in &chunk {
                                if byte == 0 {
                                    break 'outer;
                                }
                                semi.write(&[byte]);
                            }
                            addr = addr.wrapping_add(16);
                        }
                        // Skip the ebreak: resume from the srai (dpc + 4).
                        let _ = dm.write_reg(RegName::Pc, dpc.wrapping_add(4));
                        let _ = dm.resume();
                    }
                    SYS_WRITEC => {
                        if let Ok(c) = dm.read_mem(arg, 1)
                            && let Some(&byte) = c.first()
                        {
                            semi.write(&[byte]);
                        }
                        let _ = dm.write_reg(RegName::Pc, dpc.wrapping_add(4));
                        let _ = dm.resume();
                    }
                    _ => {
                        // Unsupported call: skip it and continue.
                        let _ = dm.write_reg(RegName::Pc, dpc.wrapping_add(4));
                        let _ = dm.resume();
                    }
                }
            }
            _ => {
                // A halt that is not a semihosting call (a breakpoint, an exception): its own
                // kind, `target-halted` (62), with where it stopped.
                sink.finish();
                semi.finish();
                let msg = format!("run: target halted at {dpc:#010x} (not a semihosting call)");
                let mut env =
                    ch32rv_contract::ResultEnvelope::failure(cmd, ErrorKind::TargetHalted, &msg);
                env.result = Some(serde_json::json!({ "dpc": format!("0x{dpc:08x}") }));
                if cli.json {
                    return crate::print_envelope(&env);
                }
                eprintln!("ch32rv: error[target-halted]: {msg}");
                return ErrorKind::TargetHalted.exit_code().into();
            }
        }
    }
}

/// Derive the process exit code from a semihosting SYS_EXIT / SYS_EXIT_EXTENDED call.
fn semihosting_exit_code(
    dm: &mut ch32rv_dmi::DebugModule<'_, ch32rv_wchlink::WchLink>,
    op: u32,
    arg: u32,
) -> u32 {
    if op == SYS_EXIT_EXTENDED {
        // a1 -> [reason(u32), exit_code(u32)].
        if let Ok(block) = dm.read_mem(arg, 8)
            && block.len() == 8
        {
            return u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
        }
        return 1;
    }
    // Plain SYS_EXIT (RV32): a1 is the reason code directly.
    if arg == ADP_APPLICATION_EXIT { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn detects_semihosting_sequence() {
        assert!(is_semihosting_seq(SEMI_SLLI, SEMI_EBREAK, SEMI_SRAI));
        assert!(!is_semihosting_seq(SEMI_SLLI, 0x0000_0013, SEMI_SRAI)); // plain nop, not ebreak
        assert!(!is_semihosting_seq(0, SEMI_EBREAK, 0)); // bare ebreak, no magic brackets
    }
}
