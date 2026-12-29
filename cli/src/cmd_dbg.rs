//! en: `dbg regs` / `dbg reg read` and `read` (docs/cli.ja.md §4.4-§4.1). These halt the
//! target and read registers/memory; they never write to flash. `dbg halt` leaves the core
//! halted, `dbg resume` restarts it.
//! ja: `dbg regs` / `dbg reg read` と `read`。target を halt してレジスタ/メモリを読む。
//! flash への書き込みはしない。

use std::process::ExitCode;
use std::time::Duration;

use ch32rv_contract::{ErrorKind, ResultEnvelope, Warning};
use ch32rv_dmi::{DtmAccess, RegName};

use crate::args::{Cli, DmiCmd, ReadArgs, ReadFormat, RegCmd};
use crate::cmd_probe::{Entry, fail, select_entry};
use crate::parse;
use crate::session::Session;

const GPR_ABI: [&str; 32] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4",
    "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4",
    "t5", "t6",
];

fn prepare(
    cli: &Cli,
    cmd: &str,
    warnings: &mut Vec<Warning>,
) -> Result<(Entry, ch32rv_wchlink::Speed), ExitCode> {
    let entry = select_entry(cli, cmd)?;
    if entry.mode != ch32rv_contract::ProbeMode::Riscv {
        return Err(fail(
            cli,
            cmd,
            ErrorKind::CapabilityUnsupported,
            format!(
                "the probe is in {} mode; attaching to a target requires RISC-V mode",
                crate::cmd_probe::mode_str(entry.mode)
            ),
            crate::cmd_probe::riscv_mode_hint(entry.mode),
        ));
    }
    let (speed, w) =
        parse::speed(&cli.speed).map_err(|m| fail(cli, cmd, ErrorKind::Usage, m, None))?;
    warnings.extend(w);
    Ok((entry, speed))
}

fn open_session(
    cli: &Cli,
    cmd: &str,
    entry: &Entry,
    speed: ch32rv_wchlink::Speed,
    warnings: &mut Vec<Warning>,
) -> Result<Session, ExitCode> {
    let timeout = Duration::from_millis(cli.timeout.map(|s| s * 1000).unwrap_or(3000));
    let mut session = Session::attach(
        entry,
        speed,
        timeout,
        Duration::from_secs(cli.lock_timeout),
        cli.chip.as_deref(),
        cli.db.as_deref(),
        warnings,
    )
    .map_err(|e| crate::cmd_probe::session_error(cli, cmd, e))?;
    session
        .select_core(cli.core)
        .map_err(|e| fail(cli, cmd, ErrorKind::CapabilityUnsupported, e, None))?;
    Ok(session)
}

pub fn regs(cli: &Cli) -> ExitCode {
    const CMD: &str = "dbg.regs";
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, true, |t, _family, _db| {
        if let Err(e) = t.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            );
        }
        let mut d = t.dtm();
        let mut dm = ch32rv_dmi::DebugModule::new(&mut d);
        // RV32E cores (misa.E, e.g. CH32V003) expose only x0..x15; reading x16.. raises cmderr.
        let gpr_count: u8 = match dm.read_reg(RegName::Csr(0x301)) {
            Ok(misa) if misa & (1 << 4) != 0 => 16,
            _ => 32,
        };
        let mut gprs = [0u32; 32];
        for i in 0..gpr_count {
            match dm.read_reg(RegName::Gpr(i)) {
                Ok(v) => gprs[i as usize] = v,
                Err(e) => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("read x{i} failed: {e}"),
                        None,
                    );
                }
            }
        }
        let pc = dm.read_reg(RegName::Pc).ok();
        if gpr_count == 16 {
            warnings.push(Warning {
                code: "rv32e".to_owned(),
                msg: "RV32E core (misa.E): only x0-x15 exist; x16-x31 omitted".to_owned(),
            });
        }
        let n = gpr_count as usize;

        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            let regs: serde_json::Map<String, serde_json::Value> = (0..n)
                .map(|i| {
                    (
                        format!("x{i}"),
                        serde_json::json!(format!("0x{:08x}", gprs[i])),
                    )
                })
                .collect();
            env.result = Some(serde_json::json!({
                "gpr": regs,
                "pc": pc.map(|v| format!("0x{v:08x}")),
            }));
            env.warnings = warnings;
            crate::print_envelope(&env)
        } else {
            for i in 0..n {
                println!("x{i:<2} {:<4} 0x{:08x}", GPR_ABI[i], gprs[i]);
            }
            match pc {
                Some(v) => println!("pc       0x{v:08x}"),
                None => println!("pc       (unavailable)"),
            }
            for w in &warnings {
                eprintln!("warning[{}]: {}", w.code, w.msg);
            }
            ExitCode::SUCCESS
        }
    })
}

pub fn halt(cli: &Cli, reset: bool) -> ExitCode {
    const CMD: &str = "dbg.halt";
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, true, |t, _family, _db| {
        t.leave_halted();
        if reset {
            t.system_reset();
        }
        match t.halt() {
            Ok(()) => {
                let mut d = t.dtm();
                let pc = ch32rv_dmi::DebugModule::new(&mut d)
                    .read_reg(RegName::Pc)
                    .ok();
                simple_ok(
                    cli,
                    CMD,
                    serde_json::json!({ "halted": true, "pc": pc.map(|v| format!("0x{v:08x}")) }),
                    &format!(
                        "halted{}",
                        pc.map(|v| format!(" at 0x{v:08x}")).unwrap_or_default()
                    ),
                    warnings,
                )
            }
            Err(e) => fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            ),
        }
    })
}

pub fn resume(cli: &Cli) -> ExitCode {
    const CMD: &str = "dbg.resume";
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, false, |t, _family, _db| match t.resume() {
        Ok(()) => simple_ok(
            cli,
            CMD,
            serde_json::json!({ "resumed": true }),
            "resumed",
            warnings,
        ),
        Err(e) => fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            format!("resume failed: {e}"),
            None,
        ),
    })
}

pub fn step(cli: &Cli, n: Option<u32>) -> ExitCode {
    const CMD: &str = "dbg.step";
    let count = n.unwrap_or(1).max(1);
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, true, |t, _family, _db| {
        t.leave_halted();
        if let Err(e) = t.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            );
        }
        let mut d = t.dtm();
        let mut dm = ch32rv_dmi::DebugModule::new(&mut d);
        for i in 0..count {
            if let Err(e) = dm.step() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("step {} failed: {e}", i + 1),
                    None,
                );
            }
        }
        let pc = dm.read_reg(RegName::Pc).ok();
        simple_ok(
            cli,
            CMD,
            serde_json::json!({ "stepped": count, "pc": pc.map(|v| format!("0x{v:08x}")) }),
            &format!(
                "stepped {count}{}",
                pc.map(|v| format!(", pc 0x{v:08x}")).unwrap_or_default()
            ),
            warnings,
        )
    })
}

fn simple_ok(
    cli: &Cli,
    cmd: &str,
    result: serde_json::Value,
    human: &str,
    warnings: Vec<Warning>,
) -> ExitCode {
    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(result);
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        println!("{human}");
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

pub fn read(cli: &Cli, args: &ReadArgs) -> ExitCode {
    // An OEP probe (`oep://`, or a serial port no WCH-Link owns) takes the OEP path.
    match crate::oep::addr(cli, "read") {
        Ok(Some(a)) => return crate::oep::read(cli, args, &a),
        Ok(None) => {}
        Err(c) => return c,
    }
    const CMD: &str = "read";
    let mut warnings = Vec::new();
    let (entry, speed) = match prepare(cli, CMD, &mut warnings) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let mut session = match open_session(cli, CMD, &entry, speed, &mut warnings) {
        Ok(s) => s,
        Err(c) => return c,
    };
    // The clap ArgGroup guarantees exactly one of --range / --region. A named region needs the
    // target's sizes, so resolve it after attach: flash size from the probe (ChipInfo), SRAM from DB.
    let (start, len) = {
        let flash_bytes = session.flash_capacity().0.unwrap_or(0);
        let sram_bytes =
            match ch32rv_target::Db::builtin().resolve_by_chip_id(session.attach.chip_id) {
                ch32rv_target::Resolution::Sku(s) => s.sram_bytes,
                _ => 0,
            };
        let family = crate::cmd_target::db_family_of(&mut session);
        // `--region option` is family-specific (CH32M030 keeps the block at 0x1FFF_F300), so take
        // the base from the DB rather than the common default.
        let option_base = ch32rv_target::option_bytes_layout(&family).map(|l| l.base);
        let ram_base = parse::ram_base(Some(&family));
        let (start, len) = match resolve_range(args, flash_bytes, sram_bytes, option_base, ram_base)
        {
            Ok(v) => v,
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        };
        // en: Nothing on the link reports a read of unmapped memory: the silicon returns 0 without
        // a fault (CH32L103 at 0x60000000 - cmderr stayed 0 on the WCH-Link's bulk read and on a
        // progbuf `lw` alike, 2026-09-25), so warn instead of letting zeros pass for data.
        // ja: 未マップ番地の read はリンクのどこにも失敗として現れない(silicon が fault 無しで 0 を返す。
        // L103 の 0x60000000 で WCH-Link の一括読み・progbuf の lw とも cmderr = 0)ので、0 が
        // データとして通らないよう警告する。
        // The code flash past the zero-wait part is mapped too (CH32V20x / V30x / V407 / X315).
        let code_flash = crate::cmd_target::writable_flash(
            &ch32rv_target::Db::builtin(),
            session.attach.chip_id,
            cli.chip.as_deref(),
            session.flash_capacity().0,
        )
        .unwrap_or(0);
        if let Some((at, n)) = unmapped_span(start, len, &family, code_flash, sram_bytes) {
            let w = Warning {
                code: "read-outside-memory-map".to_owned(),
                msg: format!(
                    "{at:#010x}+{n} is outside every memory region ch32rv knows for {family}; CH32 \
                     parts read unmapped addresses as 0 without reporting an error, so those bytes \
                     are not data"
                ),
            };
            if cli.json {
                warnings.push(w);
            } else {
                eprintln!("warning[{}]: {}", w.code, w.msg);
            }
        }
        (start, len)
    };
    // en: A hart that was running is let go again after the read (H417 core 1: the LinkE's
    // DetachChip does not resume it, ArduinoCore-CH32RV 2026-10-22).
    // ja: 走っていた hart は読んだ後に走らせ直す(H417 の core 1 は DetachChip で再開しない)。
    let was_running = !session.dm().is_halted().unwrap_or(true);
    if let Err(e) = session.dm().halt() {
        return fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("halt failed: {e}"),
            None,
        );
    }
    if crate::cmd_flash::touches_code_flash(start, len)
        && crate::cmd_flash::read_protected(&mut session)
    {
        if was_running {
            let _ = session.dm().resume();
        }
        let part = crate::cmd_flash::part_name(cli, &mut session);
        return crate::cmd_flash::protected_read_refusal(cli, CMD, &part);
    }
    let data = read_chunks(cli, &mut session, start, len);
    if was_running {
        let _ = session.dm().resume();
    }
    let data = match data {
        Ok(d) => d,
        Err((at, e)) => {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("read failed at {at:#010x}: {e}"),
                None,
            );
        }
    };

    if args.blank_check {
        let db_family = crate::cmd_target::db_family_of(&mut session);
        let blank = is_blank(&data, start, Some(&db_family));
        if cli.json {
            let mut env = if blank {
                ResultEnvelope::success(CMD)
            } else {
                ResultEnvelope::failure(CMD, ErrorKind::BlankCheckFailed, "region is not blank")
            };
            env.result = Some(serde_json::json!({
                "addr": format!("0x{start:08x}"), "len": len, "blank": blank,
            }));
            env.warnings = warnings;
            return crate::print_envelope(&env);
        } else {
            println!(
                "blank check 0x{start:08x}+{len}: {}",
                if blank { "BLANK" } else { "NOT BLANK" }
            );
            return if blank {
                ExitCode::SUCCESS
            } else {
                ErrorKind::BlankCheckFailed.exit_code().into()
            };
        }
    }

    output_data(cli, CMD, args, start, &data, warnings)
}

/// `len` bytes from `start` on the halted hart, in chunks; on failure, where and why.
fn read_chunks(
    cli: &Cli,
    session: &mut Session,
    start: u32,
    len: u32,
) -> Result<Vec<u8>, (u32, String)> {
    // en: Fast bulk read via the WCH-Link (SetReadMemoryRegion + ReadMemory + data endpoint),
    // chunked so a large read (e.g. a full-flash backup) stays under the probe's per-transfer limit
    // and timeout; each chunk falls back to word-by-word DMI reads if the probe rejects it.
    // ja: WCH-Link の高速バルク read を chunk 単位で行い(全 flash backup 等の大読みが probe の
    // 1 転送上限・timeout を超えないように)、chunk ごとに弾かれたら DMI word 読みへ fallback。
    // A range with a hole in it costs a running program its a0 on some parts (not on a replay: the
    // recordings are older than this). ja: 無い番地を読むと a0 が壊れる石がある。
    fn guarded<T: DtmAccess>(dm: ch32rv_dmi::DebugModule<'_, T>) -> ch32rv_dmi::DebugModule<'_, T> {
        if ch32rv_usb::replay::active() {
            dm
        } else {
            dm.keep_trap_regs()
        }
    }
    const READ_CHUNK: u32 = 32 * 1024;
    let mut data = Vec::with_capacity(len as usize);
    let mut off = 0u32;
    while off < len {
        let want = READ_CHUNK.min(len - off);
        // The WCH-Link (CH549) overwrites s1 / a0 when its fast read reaches the top of SRAM
        // (`session::link_fast_read_ok`): SRAM goes through the Debug Module there.
        let fast = cli.core == 0
            && !crate::session::link_fast_read_clobbers(
                session.probe_info.variant,
                start + off,
                want,
            );
        let chunk = if fast {
            session
                .link()
                .read_mem(start + off, want)
                .map_err(|e| e.to_string())
                .or_else(|_| {
                    guarded(session.dm())
                        .read_mem(start + off, want)
                        .map_err(|e| e.to_string())
                })
        } else {
            guarded(session.dm())
                .read_mem(start + off, want)
                .map_err(|e| e.to_string())
        };
        data.extend_from_slice(&chunk.map_err(|e| (start + off, e))?);
        off += want;
    }
    Ok(data)
}

/// en: The first stretch of `[start, start + len)` that lies outside every memory region the tool
/// knows for `family`, as `(address, length)`, or None when the whole range is covered. The regions
/// are the CH32 RISC-V memory map: code flash and its boot alias (`flash_bytes`, the whole of it
/// where the DB knows the part, the non-zero-wait part included),
/// the system / ESIG / option-byte area, SRAM (`sram_bytes` from the DB; the parts whose flash/SRAM
/// split is an option byte are allowed their largest SRAM), the peripheral space, the core-private
/// space, and on CH32V30x the FSMC window. An unknown size (0) is not judged. It only ever feeds a
/// warning: a read outside these regions is allowed, it just cannot be told apart from zeros.
/// ja: `[start, start + len)` のうち、`family` について分かっているどのメモリ領域にも入らない最初の
/// 区間(`(番地, 長さ)`)。全部入れば None。領域は CH32 RISC-V のメモリ配置(code flash と boot alias、
/// system / ESIG / option byte 領域、SRAM、周辺、core 私有、V30x の FSMC 窓)。大きさが不明(0)の
/// ものは判定しない。警告にしか使わない(範囲外の read は許すが、0 と区別できないことを伝える)。
fn unmapped_span(
    start: u32,
    len: u32,
    family: &str,
    flash_bytes: u32,
    sram_bytes: u32,
) -> Option<(u32, u32)> {
    let end = u64::from(start) + u64::from(len);
    // Unknown sizes cover their whole window, so they are never reported.
    let flash = if flash_bytes > 0 {
        u64::from(flash_bytes)
    } else {
        0x0800_0000
    };
    let sram = match family {
        // The flash/SRAM split is an option byte on these parts (up to 128 KiB of SRAM).
        "CH32V20x" | "CH32V307" => u64::from(sram_bytes).max(0x2_0000),
        _ if sram_bytes > 0 => u64::from(sram_bytes),
        _ => 0x2000_0000,
    };
    let mut regions: Vec<(u64, u64)> = vec![
        (0x0000_0000, flash),               // boot alias of code flash
        (0x0800_0000, 0x0800_0000 + flash), // code flash
        (0x1FFF_0000, 0x2000_0000),         // system / boot, ESIG, option bytes
        (
            u64::from(crate::parse::ram_base(Some(family))),
            u64::from(crate::parse::ram_base(Some(family))) + sram,
        ), // SRAM (CH32H417: ITCM, DTCM and the shared SRAM from 0x200A_0000)
        (0x4000_0000, 0x6000_0000),         // peripherals (APB / AHB, USB, ETH)
        (0xE000_0000, 0xE010_0000),         // core-private (PFIC, SysTick, DM data alias)
    ];
    if family == "CH32V307" {
        regions.push((0x6000_0000, 0xA000_1000)); // FSMC banks and its registers
    }
    let mut pos = u64::from(start);
    while pos < end {
        match regions.iter().find(|&&(a, b)| pos >= a && pos < b) {
            Some(&(_, covered_to)) => pos = covered_to,
            None => {
                let next = regions
                    .iter()
                    .map(|&(a, _)| a)
                    .filter(|&a| a > pos)
                    .min()
                    .unwrap_or(end)
                    .min(end);
                // `pos` and `next - pos` both stay below 2^32: they come from a u32 range.
                return Some((pos as u32, (next - pos) as u32));
            }
        }
    }
    None
}

pub(crate) fn resolve_range(
    args: &ReadArgs,
    flash_bytes: u32,
    sram_bytes: u32,
    option_base: Option<u32>,
    ram_base: u32,
) -> Result<(u32, u32), String> {
    if let Some(r) = &args.range {
        parse::range(r)
    } else if let Some(region) = &args.region {
        let (start, len) = parse::resolve_region(region, flash_bytes, sram_bytes, option_base)?;
        // `ram` is resolved at the common base; move it to the family's (CH32H417).
        Ok(if region.split('+').next() == Some("ram") {
            (start - parse::ram_base(None) + ram_base, len)
        } else {
            (start, len)
        })
    } else {
        Err("read needs --range or --region".to_owned())
    }
}

pub(crate) fn output_data(
    cli: &Cli,
    cmd: &str,
    args: &ReadArgs,
    start: u32,
    data: &[u8],
    warnings: Vec<Warning>,
) -> ExitCode {
    // en: `-o -` or no `-o` in JSON mode: bytes go into the envelope as hex; otherwise to file
    // or stdout in the requested format.
    // ja: `-o -` または JSON 時は envelope に hex で載せる。それ以外は file/stdout へ。
    if let Some(path) = &args.out
        && path.as_os_str() != "-"
    {
        let bytes = match args.format {
            ReadFormat::Bin => data.to_vec(),
            ReadFormat::HexDump => hex_dump(start, data).into_bytes(),
            ReadFormat::Ihex => match ihex_dump(start, data) {
                Ok(s) => s.into_bytes(),
                Err(m) => return fail(cli, cmd, ErrorKind::Usage, m, None),
            },
        };
        if let Err(e) = std::fs::write(path, &bytes) {
            // A filesystem error on the user's output path is a usage error, not a bug (exit 70).
            return fail(
                cli,
                cmd,
                ErrorKind::Usage,
                format!("write {}: {e}", path.display()),
                None,
            );
        }
        if cli.json {
            let mut env = ResultEnvelope::success(cmd);
            env.result = Some(serde_json::json!({
                "addr": format!("0x{start:08x}"), "len": data.len(),
                "out": path.display().to_string(),
            }));
            env.warnings = warnings;
            return crate::print_envelope(&env);
        }
        println!("wrote {} bytes to {}", data.len(), path.display());
        return ExitCode::SUCCESS;
    }

    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(serde_json::json!({
            "addr": format!("0x{start:08x}"), "len": data.len(),
            "hex": data.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        }));
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        print!("{}", hex_dump(start, data));
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

fn hex_dump(start: u32, data: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in data.chunks(16).enumerate() {
        let addr = start.wrapping_add((i * 16) as u32);
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if (0x20..0x7f).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        out.push_str(&format!("{addr:08x}  {:<48}  {ascii}\n", hex.join(" ")));
    }
    out
}

/// en: Minimal Intel HEX writer (record types 00 data / 04 extended linear / 01 EOF).
/// ja: 最小の Intel HEX 出力(record 00 data / 04 upper address / 01 EOF)。
fn ihex_dump(start: u32, data: &[u8]) -> Result<String, String> {
    let mut out = String::new();
    let mut upper = u16::MAX; // force an initial 04 record
    for (i, chunk) in data.chunks(16).enumerate() {
        let addr = start
            .checked_add((i * 16) as u32)
            .ok_or("address overflow")?;
        let hi = (addr >> 16) as u16;
        if hi != upper {
            out.push_str(&ihex_record(0, 0x04, &hi.to_be_bytes()));
            upper = hi;
        }
        out.push_str(&ihex_record((addr & 0xffff) as u16, 0x00, chunk));
    }
    out.push_str(&ihex_record(0, 0x01, &[]));
    Ok(out)
}

fn ihex_record(addr: u16, rtype: u8, data: &[u8]) -> String {
    let len = data.len() as u8;
    let mut bytes = vec![len, (addr >> 8) as u8, addr as u8, rtype];
    bytes.extend_from_slice(data);
    let sum = bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    let checksum = sum.wrapping_neg();
    let body: String = bytes
        .iter()
        .chain(std::iter::once(&checksum))
        .map(|b| format!("{b:02X}"))
        .collect();
    format!(":{body}\n")
}

/// en: Parse a register name for `dbg reg`: `x0`..`x31`, `pc`/`dpc`, `csr:<addr>`, or a few common
/// CSR aliases (misa/mstatus/mcause/mepc/mtval/dcsr/mvendorid/marchid).
/// ja: `dbg reg` のレジスタ名を解析。
fn parse_reg_name(name: &str) -> Option<RegName> {
    let n = name.trim().to_ascii_lowercase();
    if n == "pc" || n == "dpc" {
        return Some(RegName::Pc);
    }
    if let Some(x) = n.strip_prefix('x') {
        return x.parse::<u8>().ok().filter(|v| *v < 32).map(RegName::Gpr);
    }
    if let Some(c) = n.strip_prefix("csr:") {
        return parse_u32(c)
            .and_then(|v| u16::try_from(v).ok())
            .map(RegName::Csr);
    }
    let csr: u16 = match n.as_str() {
        "mstatus" => 0x300,
        "misa" => 0x301,
        "mepc" => 0x341,
        "mcause" => 0x342,
        "mtval" => 0x343,
        "dcsr" => 0x7b0,
        "mvendorid" => 0xf11,
        "marchid" => 0xf12,
        _ => return None,
    };
    Some(RegName::Csr(csr))
}

/// Parse a `0x`-hex or decimal u32.
fn parse_u32(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// `dbg reg read|write <name> [value]`: read or write one core register (GPR / pc / CSR). The core
/// is halted for the access. Writing a register (expert) can disturb the running program.
pub fn reg(cli: &Cli, sub: &RegCmd) -> ExitCode {
    const CMD: &str = "dbg.reg";
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, true, |t, _family, _db| {
        if let Err(e) = t.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            );
        }
        let mut d = t.dtm();
        let mut dm = ch32rv_dmi::DebugModule::new(&mut d);
        match sub {
            RegCmd::Read { name } => {
                let Some(reg) = parse_reg_name(name) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        format!("unknown register {name:?}"),
                        Some("use x0..x31, pc, csr:<addr>, or misa/mstatus/mcause/mepc/mtval/dcsr"),
                    );
                };
                match dm.read_reg(reg) {
                    Ok(v) => {
                        if cli.json {
                            let mut env = ResultEnvelope::success(CMD);
                            env.result = Some(serde_json::json!({
                                "reg": name, "value": format!("0x{v:08x}"),
                            }));
                            crate::print_envelope(&env)
                        } else {
                            println!("{name} = 0x{v:08x}");
                            ExitCode::SUCCESS
                        }
                    }
                    Err(e) => fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("read {name} failed: {e}"),
                        None,
                    ),
                }
            }
            RegCmd::Write { name, value } => {
                let Some(reg) = parse_reg_name(name) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        format!("unknown register {name:?}"),
                        None,
                    );
                };
                let Some(val) = parse_u32(value) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        format!("bad value {value:?} (use 0x.. or decimal)"),
                        None,
                    );
                };
                match dm.write_reg(reg, val) {
                    Ok(()) => {
                        if cli.json {
                            let mut env = ResultEnvelope::success(CMD);
                            env.result = Some(serde_json::json!({
                                "reg": name, "value": format!("0x{val:08x}"),
                            }));
                            crate::print_envelope(&env)
                        } else {
                            println!("{name} <- 0x{val:08x}");
                            ExitCode::SUCCESS
                        }
                    }
                    Err(e) => fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("write {name} failed: {e}"),
                        None,
                    ),
                }
            }
        }
    })
}

/// `dbg dmi read|write <addr> [value]`: raw Debug Module register access over DMI (expert). `addr`
/// is a DM register address (e.g. 0x11 = DMSTATUS, 0x10 = DMCONTROL).
pub fn dmi(cli: &Cli, sub: &DmiCmd) -> ExitCode {
    const CMD: &str = "dbg.dmi";
    let mut warnings = Vec::new();
    if let Err(m) = parse::speed(&cli.speed).map(|(_, w)| warnings.extend(w)) {
        return fail(cli, CMD, ErrorKind::Usage, m, None);
    }
    crate::cmd_target::on_target_halted(cli, CMD, false, |t, _family, _db| {
        // What the user writes to the DM stands.
        if matches!(sub, DmiCmd::Write { .. }) {
            t.leave_halted();
        }
        let mut d = t.dtm();
        let parse_addr = |a: &str| parse_u32(a).and_then(|v| u8::try_from(v).ok());
        match sub {
            DmiCmd::Read { addr } => {
                let Some(a) = parse_addr(addr) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        format!("bad DM address {addr:?} (0x00..0x7f)"),
                        None,
                    );
                };
                match d.dmi_read(a) {
                    Ok(v) => {
                        if cli.json {
                            let mut env = ResultEnvelope::success(CMD);
                            env.result = Some(serde_json::json!({
                                "addr": format!("0x{a:02x}"), "value": format!("0x{v:08x}"),
                            }));
                            crate::print_envelope(&env)
                        } else {
                            println!("dmi[0x{a:02x}] = 0x{v:08x}");
                            ExitCode::SUCCESS
                        }
                    }
                    Err(e) => fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("dmi read 0x{a:02x} failed: {e}"),
                        None,
                    ),
                }
            }
            DmiCmd::Write { addr, value } => {
                let (Some(a), Some(v)) = (parse_addr(addr), parse_u32(value)) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        format!(
                            "bad DM address {addr:?} (0x00..0x7f) or value {value:?} (0x.. or decimal)"
                        ),
                        None,
                    );
                };
                match d.dmi_write(a, v) {
                    Ok(()) => {
                        if cli.json {
                            let mut env = ResultEnvelope::success(CMD);
                            env.result = Some(serde_json::json!({
                                "addr": format!("0x{a:02x}"), "value": format!("0x{v:08x}"),
                            }));
                            crate::print_envelope(&env)
                        } else {
                            println!("dmi[0x{a:02x}] <- 0x{v:08x}");
                            ExitCode::SUCCESS
                        }
                    }
                    Err(e) => fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("dmi write 0x{a:02x} failed: {e}"),
                        None,
                    ),
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_reg_name, parse_u32, unmapped_span};
    use ch32rv_dmi::RegName;

    #[test]
    fn parses_register_names() {
        assert_eq!(parse_reg_name("pc"), Some(RegName::Pc));
        assert_eq!(parse_reg_name("x2"), Some(RegName::Gpr(2)));
        assert_eq!(parse_reg_name("X31"), Some(RegName::Gpr(31)));
        assert_eq!(parse_reg_name("x32"), None); // out of range
        assert_eq!(parse_reg_name("misa"), Some(RegName::Csr(0x301)));
        assert_eq!(parse_reg_name("csr:0x7b0"), Some(RegName::Csr(0x7b0)));
        assert_eq!(parse_reg_name("csr:769"), Some(RegName::Csr(769)));
        assert_eq!(parse_reg_name("nope"), None);
    }

    /// The case that prompted the warning: 0x60000000 is nothing on a CH32L103 (it reads as 0 with
    /// no error), while the same address is the FSMC window on a CH32V30x.
    #[test]
    fn unmapped_reads_are_found_per_family() {
        let l103 = |a, n| unmapped_span(a, n, "CH32L103", 64 * 1024, 20 * 1024);
        assert_eq!(l103(0x6000_0000, 16), Some((0x6000_0000, 16)));
        assert_eq!(
            unmapped_span(0x6000_0000, 16, "CH32V307", 256 * 1024, 64 * 1024),
            None,
            "FSMC on V30x"
        );
        // Everything a normal session reads is covered.
        assert_eq!(l103(0x0800_0000, 64 * 1024), None, "code flash");
        assert_eq!(l103(0x0000_0000, 4096), None, "boot alias");
        assert_eq!(l103(0x1FFF_F7E0, 16), None, "ESIG");
        assert_eq!(l103(0x1FFF_F800, 16), None, "option bytes");
        assert_eq!(l103(0x2000_0000, 20 * 1024), None, "SRAM");
        assert_eq!(l103(0x4002_1000, 0x40), None, "RCC");
        assert_eq!(l103(0xE000_E000, 0x100), None, "PFIC");
        // Past the end of flash and of SRAM, reported from where the region stops.
        assert_eq!(l103(0x0800_FF00, 0x200), Some((0x0801_0000, 0x100)));
        assert_eq!(l103(0x2000_4F00, 0x200), Some((0x2000_5000, 0x100)));
        // The non-zero-wait flash of a CH32V307VCT6 (480 KiB in all) is flash.
        let v307 = |a, n| unmapped_span(a, n, "CH32V307", 480 * 1024, 64 * 1024);
        assert_eq!(v307(0x0807_7D00, 768), None);
        assert_eq!(v307(0x0807_7F00, 0x200), Some((0x0807_8000, 0x100)));
        // Unknown sizes are not judged.
        assert_eq!(unmapped_span(0x0810_0000, 16, "CH32L103", 0, 0), None);
        // CH32H417: RAM from 0x200A_0000 (896 KiB), nothing at 0x2000_0000.
        assert_eq!(
            unmapped_span(0x2010_0000, 16, "CH32H417", 0, 896 * 1024),
            None
        );
        assert!(unmapped_span(0x2000_0000, 16, "CH32H417", 0, 896 * 1024).is_some());
        // The configurable split on V20x / V30x allows up to 128 KiB of SRAM.
        assert_eq!(
            unmapped_span(0x2001_0000, 16, "CH32V20x", 64 * 1024, 20 * 1024),
            None
        );
    }

    #[test]
    fn parses_u32_hex_and_decimal() {
        assert_eq!(parse_u32("0x40901105"), Some(0x4090_1105));
        assert_eq!(parse_u32("42"), Some(42));
        assert_eq!(parse_u32("zz"), None);
    }
}

/// en: Whether `data` read from `start` is blank: all 0xff, or, in the code flash, the family's
/// erased word from the device DB (`0xe339e339` on CH32V20x / V30x / X315 / V407 / H417, whose
/// erased cells do not read 0xff), matched in the address's byte phase.
/// ja: 空か。全部 0xff、または code flash なら DB の消去後の値(V20x / V30x / X315 / V407 / H417 は
/// `0xe339e339`)に、番地の位相を合わせて一致すれば空。
pub(crate) fn is_blank(data: &[u8], start: u32, db_family: Option<&str>) -> bool {
    if data.iter().all(|&b| b == 0xff) {
        return true;
    }
    let in_code = (ch32rv_flash::CODE_FLASH_START..0x1000_0000).contains(&start);
    let Some(word) = db_family
        .filter(|_| in_code)
        .and_then(ch32rv_target::flash_geometry)
        .and_then(|g| g.erased_word)
    else {
        return false;
    };
    let pat = word.to_le_bytes();
    data.iter()
        .enumerate()
        .all(|(i, &b)| b == pat[(start as usize + i) % 4])
}

#[cfg(test)]
mod blank_tests {
    use super::is_blank;

    #[test]
    fn blank_is_ff_or_the_families_erased_word_in_the_code_flash() {
        let e339 = [0x39, 0xe3, 0x39, 0xe3, 0x39, 0xe3, 0x39, 0xe3];
        assert!(is_blank(&[0xff; 8], 0x0800_0000, None));
        assert!(is_blank(&e339, 0x0800_0000, Some("CH32H417")));
        assert!(is_blank(&e339[1..], 0x0800_0001, Some("CH32V20x")));
        assert!(!is_blank(&e339[1..], 0x0800_0000, Some("CH32H417")));
        assert!(!is_blank(&e339, 0x0800_0000, Some("CH32V003")));
        assert!(!is_blank(&e339, 0x2000_0000, Some("CH32H417")));
        assert!(!is_blank(&e339, 0x0800_0000, None));
    }
}
