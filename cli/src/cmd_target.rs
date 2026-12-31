//! en: `target info` (docs/cli.ja.md §4.3): attach, read the chip signature and factory
//! UUID/flash size, and detach. Read-only: nothing is written to the target, and the core is
//! always released (detach) on drop of the session, on every path. The LinkE corrupted-readback
//! bug is detected and recovered inside the shared session (board-identify, measured).
//! ja: `target info`。attach → chip 署名と工場 UUID・flash 容量の読み取り → detach。
//! 読み取り専用で、session の drop 時に必ず detach する。LinkE の壊れ読み値バグは共通 session で復旧。

use std::process::ExitCode;
use std::time::Duration;

use ch32rv_contract::{ErrorKind, ProbeMode, ResultEnvelope, TargetReport, Warning};

use crate::args::{Cli, SwitchState};
use crate::cmd_probe::{
    apply_probe_info, base_report, fail, mode_str, print_probe_human, select_entry,
};
use crate::parse;
use crate::session::Session;

const CMD: &str = "target.info";

pub fn info(cli: &Cli) -> ExitCode {
    // An OEP probe (`oep://`, or a serial port no WCH-Link owns) takes the OEP path.
    match crate::oep::addr(cli, "target.info") {
        Ok(Some(a)) => return crate::oep::target_info(cli, &a),
        Ok(None) => {}
        Err(c) => return c,
    }
    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(code) => return code,
    };
    if entry.mode != ProbeMode::Riscv {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "the probe is in {} mode; attaching to a target requires RISC-V mode",
                mode_str(entry.mode)
            ),
            crate::cmd_probe::riscv_mode_hint(entry.mode),
        );
    }
    let (speed, mut warnings) = match parse::speed(&cli.speed) {
        Ok(v) => v,
        Err(msg) => return fail(cli, CMD, ErrorKind::Usage, msg, None),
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

    let mut probe_report = base_report(&entry);
    apply_probe_info(&mut probe_report, &session.probe_info, &mut warnings);

    let family = session.family();
    let link_family = ch32rv_wchlink::family_name(session.attach.family_byte);
    if link_family.is_none() {
        warnings.push(Warning {
            code: "family-unknown".to_owned(),
            msg: format!(
                "target answered, but family byte 0x{:02x} is not registered; this is not a connection failure",
                session.attach.family_byte
            ),
        });
    }
    // Resolve the SKU from the live chip_id against the generated DB (device_ids join, rev [7:4]
    // masked). Fail-closed: an unknown or cross-family-ambiguous id shows no SKU rather than a guess.
    let uid = session.uid();
    let db = session.db();
    // A `--chip` part among several that share the ID is the part (data request 0011).
    let resolution = db.resolve_with_chip(session.attach.chip_id, cli.chip.as_deref());
    let mut sku_provisional = None;
    let (sku, sku_verified, sku_line): (Option<String>, Option<bool>, String) = match &resolution {
        ch32rv_target::Resolution::Sku(s) => {
            sku_provisional = Some(s.provisional);
            if s.provisional {
                // The row is a stopgap from `provisional/skus.csv`, not from the generated DB, so
                // the SKU name is only as good as the pending data request. Say so every time.
                warnings.push(Warning {
                    code: "sku-provisional".to_owned(),
                    msg: match cli.db.as_deref() {
                        Some(path) => format!(
                            "{} comes from the --db overlay {}, not the generated DB",
                            s.sku,
                            path.display()
                        ),
                        None => format!(
                            "{} comes from the in-tree provisional overlay, not the generated DB - the part number is pending in ch32-device-data",
                            s.sku
                        ),
                    },
                });
            }
            (
                Some(s.sku.clone()),
                Some(s.verified),
                format!(
                    "{} ({})",
                    s.sku,
                    match (s.provisional, s.verified) {
                        (true, true) => "provisional overlay, chip_id measured on silicon",
                        (true, false) => "provisional overlay, not verified on silicon",
                        (false, true) => "verified on silicon",
                        (false, false) => "generated DB, datasheet reference",
                    }
                ),
            )
        }
        ch32rv_target::Resolution::Family(fam, cands) if cands.is_empty() => {
            warnings.push(Warning {
                code: "sku-unknown".to_owned(),
                msg: unlisted_id(db, fam, session.attach.chip_id),
            });
            (None, None, "- (chip_id not in DB)".to_owned())
        }
        ch32rv_target::Resolution::Family(fam, cands) => {
            let names: Vec<&str> = cands.iter().map(|c| c.sku.as_str()).collect();
            warnings.push(Warning {
                code: "sku-ambiguous".to_owned(),
                msg: format!(
                    "chip_id matches {} SKUs in family {fam}: {} - pass --chip to disambiguate",
                    cands.len(),
                    names.join(", ")
                ),
            });
            (
                None,
                None,
                format!("- ({} candidates in {fam})", cands.len()),
            )
        }
        ch32rv_target::Resolution::Unknown => {
            warnings.push(Warning {
                code: "sku-unknown".to_owned(),
                msg: format!(
                    "target answered with chip_id 0x{:08x}, but it is not registered in the DB; retain target info --json and --capture output for registration",
                    session.attach.chip_id
                ),
            });
            (None, None, "- (chip_id not in DB)".to_owned())
        }
    };

    let identification = identification_status(&resolution);
    // Candidates that share an id (a temperature grade, CH32V006K8U6/U7) share the size too.
    let sram_bytes = resolution.geometry().map(|g| g.1);
    let sku_candidates: Vec<&str> = match &resolution {
        ch32rv_target::Resolution::Family(_, c) => c.iter().map(|s| s.sku.as_str()).collect(),
        _ => Vec::new(),
    };

    // Debug wiring (1-wire SWIO vs 2-wire RVSWD) for the resolved series (data request 0002).
    let wiring = match &resolution {
        ch32rv_target::Resolution::Sku(s) => ch32rv_target::debug_wiring(&s.series),
        _ => None,
    };

    let (flash_bytes, flash_capacity_source) = session.flash_capacity();
    let chip = session.chip;
    let target = TargetReport {
        sku,
        family: Some(family),
        chip_id: Some(format!("0x{:08x}", session.attach.chip_id)),
        uid,
        verified: sku_verified,
        provisional: sku_provisional,
        protected: None,
        flash_bytes,
    };

    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.probe = Some(probe_report);
        env.result = Some(serde_json::json!({
            "connection": "connected",
            "identification": identification,
            "family_byte": format!("0x{:02x}", session.attach.family_byte),
            "link_family": link_family,
            "silicon_revision": (session.attach.chip_id >> 4) & 0x0f,
            "sram_bytes": sram_bytes,
            "sku_candidates": sku_candidates,
            "flash_capacity_source": flash_capacity_source,
            "flash_capacity_raw": chip.as_ref().map(|c| format!("0x{:04x}", c.flash_bytes / 1024)),
            "protection_raw": chip.as_ref().map(|c| hex(&c.protection_raw)),
            "chip_id_echo": chip.as_ref().map(|c| format!("0x{:08x}", c.chip_id_echo)),
            "debug_wiring": wiring.as_ref().map(|w| serde_json::json!({
                "wire": w.wire, "swdio": w.swdio, "swclk": w.swclk,
            })),
        }));
        env.target = Some(target);
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        print_probe_human(&probe_report);
        println!("---");
        println!("target:   connected ({identification})");
        println!("family:   {}", target.family.as_deref().unwrap_or("-"));
        println!(
            "family byte: 0x{:02x} ({})",
            session.attach.family_byte,
            link_family.unwrap_or("unknown to the probe table")
        );
        println!(
            "chip id:  {}  (bits [7:4] = silicon revision)",
            target.chip_id.as_deref().unwrap_or("-")
        );
        println!("uid:      {}", target.uid.as_deref().unwrap_or("-"));
        match target.flash_bytes {
            Some(b) if flash_capacity_source == "db" => println!(
                "flash:    {} KiB (DB; probe capacity unavailable)",
                b / 1024
            ),
            Some(b) => println!("flash:    {} KiB", b / 1024),
            None => println!("flash:    -"),
        }
        println!("sku:      {sku_line}");
        if let Some(b) = sram_bytes {
            println!("sram:     {} KiB (DB)", b / 1024);
        }
        if let Some(w) = &wiring {
            println!(
                "debug:    {} (SWDIO/DAT={}{})",
                w.wire,
                w.swdio,
                if w.swclk == "-" {
                    String::new()
                } else {
                    format!(", SWCLK={}", w.swclk)
                }
            );
        }
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

/// en: What is said of a chip whose id is not in the DB though its family is known.
/// ja: ID は DB に無いが family は分かる石についての知らせ。
pub(crate) fn unlisted_id(db: &ch32rv_target::Db, family: &str, chip_id: u32) -> String {
    let no_id: Vec<&str> = db
        .series_parts(chip_id)
        .iter()
        .filter(|s| s.device_id.is_none())
        .map(|s| s.sku.as_str())
        .collect();
    let maybe = if no_id.is_empty() {
        String::new()
    } else {
        format!(
            " It may be a {}, whose chip_id is not known: --chip names it.",
            no_id.join(" / ")
        )
    };
    format!(
        "chip_id 0x{chip_id:08x} is not in the DB: a chip of the {family} family by its series bits, but its part number and sizes are not known.{maybe} Retain target info --json and --capture output for registration"
    )
}

/// A successful attach is distinct from whether its signature is registered in the DB.
fn identification_status(resolution: &ch32rv_target::Resolution<'_>) -> &'static str {
    match resolution {
        ch32rv_target::Resolution::Sku(_) => "identified",
        ch32rv_target::Resolution::Family(_, c) if c.is_empty() => "unregistered",
        ch32rv_target::Resolution::Family(_, _) => "ambiguous",
        ch32rv_target::Resolution::Unknown => "unregistered",
    }
}

/// en: `target option get` (docs/cli.ja.md §4.3): read the option bytes (the DB's base, 16
/// bytes) over DMI and print them in the vocabulary `option set` takes (crate::optbytes): each key
/// with its value word and raw value. Read-only.
/// ja: `target option get`。option bytes を DMI で読み、`option set` と同じ語彙(optbytes)で、
/// key ごとに値の語と生の値を出す。読み取り専用。
pub fn option_get(cli: &Cli) -> ExitCode {
    const CMD: &str = "target.option.get";
    let mut warnings = match parse::speed(&cli.speed) {
        Ok((_, w)) => w,
        Err(msg) => return fail(cli, CMD, ErrorKind::Usage, msg, None),
    };
    let (family, db_family, raw) = match read_option_bytes_full(cli, CMD) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let layout = crate::optbytes::Layout::of(&db_family);
    if let Some(msg) = layout.interim_warning() {
        warnings.push(Warning {
            code: "option-decode-interim".to_owned(),
            msg,
        });
    }
    let v = crate::optbytes::result(
        Some(&family),
        Some(&db_family),
        &hex(&raw),
        &layout,
        crate::optbytes::from_ob16(&raw),
    );
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(v);
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        crate::optbytes::print(&v);
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// en: Resolve the DB family string for the attached target from its live chip id (the AttachChip
/// family byte is coarser: 0x06 covers CH32V30x while the DB keys on CH32V307).
/// ja: 生の chip_id から DB の family 文字列を引く(attach の family byte より細かい粒度)。
/// en: A `DtmAccess` behind a trait object, so one `DebugModule<DynDtm>` serves a WCH-Link session
/// and an OEP connection alike. ja: trait object の裏の `DtmAccess`(WCH と OEP を同じ型で扱う)。
pub(crate) struct DynDtm<'a>(pub(crate) &'a mut dyn ch32rv_dmi::DtmAccess);

impl ch32rv_dmi::DtmAccess for DynDtm<'_> {
    fn selected_hart(&self) -> u32 {
        self.0.selected_hart()
    }
    fn hart_count(&self) -> Option<u32> {
        self.0.hart_count()
    }

    fn dmi_read(&mut self, addr: u8) -> Result<u32, ch32rv_dmi::DmiError> {
        self.0.dmi_read(addr)
    }
    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ch32rv_dmi::DmiError> {
        self.0.dmi_write(addr, value)
    }
    fn dmi_nop(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        self.0.dmi_nop()
    }
    fn resume_hart(&mut self) -> Option<Result<(), ch32rv_dmi::DmiError>> {
        self.0.resume_hart()
    }
    fn dmi_sequence(
        &mut self,
        ops: &[ch32rv_dmi::DmiOp],
    ) -> Result<Vec<u32>, ch32rv_dmi::DmiError> {
        self.0.dmi_sequence(ops)
    }
}

/// en: Hart 0 under a halt request that is never lowered. A chip whose first instruction traps
/// (its trap vector 0, so the trap traps) goes from one LOCKUP reset to the next; a halt holds only
/// while DMCONTROL.haltreq stays set through them, and a [`ch32rv_dmi::DebugModule`] lowers it when
/// it looks for other harts before an abstract command. Those are not looked for here: after the
/// reset that starts this, the CH32H417's core 1 sleeps. (CH32H417, 2026-12-24: without it no
/// register or memory access got through, so the flash could not be unlocked.)
/// ja: haltreq を下ろさずに持つ hart 0。最初の命令が例外になり、例外の先も例外のチップは LOCKUP の
/// reset を繰り返し、haltreq を立てたままの間しか止まらない。`DebugModule` はほかの hart を探すときに
/// 下ろすので、ここでは探させない(始めの reset の後、H417 の core 1 は眠っている)。
pub(crate) struct HeldHalt<'a>(&'a mut dyn ch32rv_dmi::DtmAccess);

const DMCONTROL: u8 = 0x10;
const HALTREQ: u32 = 0x8000_0000;

impl<'a> HeldHalt<'a> {
    /// Reset the chip (ndmreset) with the halt requested, and keep the request.
    pub(crate) fn reset(
        d: &'a mut dyn ch32rv_dmi::DtmAccess,
    ) -> Result<Self, ch32rv_dmi::DmiError> {
        d.dmi_write(DMCONTROL, HALTREQ | 0x3)?;
        std::thread::sleep(Duration::from_millis(5));
        d.dmi_write(DMCONTROL, HALTREQ | 0x1)?;
        // ackhavereset, so that a later reset shows.
        d.dmi_write(DMCONTROL, HALTREQ | 0x1000_0001)?;
        let mut held = HeldHalt(d);
        for _ in 0..64 {
            if ch32rv_dmi::DebugModule::new(&mut held).is_halted()? {
                return Ok(held);
            }
        }
        Err(ch32rv_dmi::DmiError::OperationFailed(
            "hart did not halt out of reset".to_owned(),
        ))
    }
}

impl ch32rv_dmi::DtmAccess for HeldHalt<'_> {
    fn hart_count(&self) -> Option<u32> {
        Some(1)
    }
    fn dmi_read(&mut self, addr: u8) -> Result<u32, ch32rv_dmi::DmiError> {
        self.0.dmi_read(addr)
    }
    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ch32rv_dmi::DmiError> {
        let value = if addr == DMCONTROL {
            value | HALTREQ
        } else {
            value
        };
        self.0.dmi_write(addr, value)
    }
    fn dmi_nop(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        self.0.dmi_nop()
    }
    fn dmi_sequence(
        &mut self,
        ops: &[ch32rv_dmi::DmiOp],
    ) -> Result<Vec<u32>, ch32rv_dmi::DmiError> {
        self.0.dmi_sequence(ops)
    }
}

/// en: The target as the option-byte and recover commands use it, whichever probe holds it: a
/// WCH-Link session, or an OEP connection (directly, or a WCH-Link behind its broker).
/// ja: option bytes と recover が使う target。WCH-Link の session か OEP の接続のどちらか。
pub(crate) enum OnTarget<'a, 'b> {
    Wch(&'a mut Session),
    Oep(&'a mut crate::oep::Attached<'b>),
    /// en: Another hart of an OEP-attached target (`--core 1` on a CH32H417), over raw DMI: the
    /// probe's ops are hart 0's only. Its chip id rides along. ja: OEP の別 hart(生の DMI)。
    OepHart(crate::oep::OnHart<'a, 'b>, Option<u32>),
}

impl OnTarget<'_, '_> {
    /// The Debug Module's access.
    pub(crate) fn dtm(&mut self) -> DynDtm<'_> {
        match self {
            OnTarget::Wch(s) => DynDtm(s.link()),
            OnTarget::Oep(x) => DynDtm(&mut x.t),
            OnTarget::OepHart(h, _) => DynDtm(h),
        }
    }

    /// The command ends with the hart halted on purpose (a WCH-Link session would resume it).
    pub(crate) fn leave_halted(&mut self) {
        if let OnTarget::Wch(s) = self {
            s.leave_halted();
        }
    }

    /// Halt the hart (the probe's own halt on OEP).
    pub(crate) fn halt(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        match self {
            OnTarget::Wch(s) => s.dm().halt(),
            OnTarget::Oep(x) => ch32rv_dmi::TargetAccess::halt(&mut x.t),
            OnTarget::OepHart(h, _) => ch32rv_dmi::DebugModule::new(h).halt(),
        }
    }

    /// en: Reset the target and stop it at the reset vector, before its program runs (the DM's
    /// ndmreset with haltreq over a WCH-Link, the probe's halt-at-reset on OEP).
    /// ja: reset してリセットベクタで止める(プログラムが走る前)。
    pub(crate) fn reset_halt(&mut self) -> Result<(), String> {
        match self {
            OnTarget::Wch(s) => s.dm().reset_halt().map_err(|e| e.to_string()),
            OnTarget::Oep(x) => {
                ch32rv_dmi::TargetAccess::reset(&mut x.t, ch32rv_dmi::ResetMode::HaltAtReset)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            OnTarget::OepHart(..) => Err("a reset is not taken through core 1".to_owned()),
        }
    }

    /// Let the hart run (the probe's own resume on OEP, so it polls its console again).
    pub(crate) fn resume(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        match self {
            OnTarget::Wch(s) => s.dm().resume(),
            OnTarget::Oep(x) => match ch32rv_dmi::DtmAccess::resume_hart(&mut x.t) {
                Some(r) => r,
                None => ch32rv_dmi::DebugModule::new(&mut x.t).resume(),
            },
            OnTarget::OepHart(h, _) => ch32rv_dmi::DebugModule::new(h).resume(),
        }
    }

    /// en: [`clear_reset_flags`] on this connection (before a reset that runs what was written).
    /// ja: この接続で [`clear_reset_flags`](書いたものを動かす reset の前)。
    pub(crate) fn clear_reset_flags(&mut self, family: &str) {
        match self {
            OnTarget::Wch(s) => clear_reset_flags(&mut ch32rv_dmi::DmTarget::new(s.link()), family),
            OnTarget::Oep(x) => clear_reset_flags(&mut x.t, family),
            OnTarget::OepHart(..) => {}
        }
    }

    /// [`hold_watchdog`] on this connection.
    pub(crate) fn hold_watchdog(&mut self, family: &str) {
        match self {
            OnTarget::Wch(s) => hold_watchdog(&mut ch32rv_dmi::DmTarget::new(s.link()), family),
            OnTarget::Oep(x) => hold_watchdog(&mut x.t, family),
            OnTarget::OepHart(..) => {}
        }
    }

    /// [`stop_dma`] on this connection.
    pub(crate) fn stop_dma(&mut self, family: &str) {
        match self {
            OnTarget::Wch(s) => stop_dma(&mut ch32rv_dmi::DmTarget::new(s.link()), family),
            OnTarget::Oep(x) => stop_dma(&mut x.t, family),
            OnTarget::OepHart(..) => {}
        }
    }

    /// A system reset that applies new option bytes (the target runs after it).
    pub(crate) fn system_reset(&mut self) {
        match self {
            OnTarget::Wch(s) => {
                let _ = s.link().soft_reset();
            }
            OnTarget::Oep(x) => {
                let _ = ch32rv_dmi::TargetAccess::reset(&mut x.t, ch32rv_dmi::ResetMode::Run);
            }
            // `--core 1 dbg halt --reset` is refused before this (main's `--core` gate).
            OnTarget::OepHart(..) => {}
        }
    }

    /// en: Read `len` bytes from `addr` (word-aligned). On an OEP probe this is the read `read`
    /// uses (`Attached::read_words_any`): the probe's own memory read through core 0, or through
    /// core 1 over raw DMI when a CH32H417's core 0 answers no memory access (a V5F build running,
    /// cmderr 3). ch32rv's own abstract commands through core 0 skipped that, and `target option
    /// get` on such an H417 failed with cmderr 3 or decoded a stray word (`a09a0000` x4) as the
    /// option bytes. Elsewhere the Debug Module's memory read.
    /// ja: `addr` から `len` byte 読む。OEP は `read` と同じ読み出し(core 0 が答えない H417 は core 1
    /// から)。DM を直接叩くとそれを通らず、option get が cmderr 3 や化けた値になった。
    pub(crate) fn read_mem(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, String> {
        match self {
            OnTarget::Oep(x) => x.read_words_any(addr, len.div_ceil(4) as usize).map(|w| {
                let mut b: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
                b.truncate(len as usize);
                b
            }),
            _ => {
                let mut d = self.dtm();
                ch32rv_dmi::DebugModule::new(&mut d)
                    .read_mem(addr, len)
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// en: `f` on the Debug Module for a whole FLASH-controller operation that is safe to run again
    /// from the start; on an OEP probe a CH32H417 whose core 0 fails it gets it again through core
    /// 1 ([`crate::oep::on_flash_dm`]). ja: 最初からやり直してよい FLASH controller の操作を DM で
    /// する。OEP の H417 で core 0 が失敗したら core 1 で。
    pub(crate) fn with_flash_dm<T>(
        &mut self,
        mut f: impl FnMut(
            &mut ch32rv_dmi::DebugModule<'_, DynDtm<'_>>,
        ) -> Result<T, ch32rv_dmi::DmiError>,
    ) -> Result<T, String> {
        match self {
            OnTarget::Oep(x) => crate::oep::on_flash_dm(x, f),
            _ => {
                let mut d = self.dtm();
                f(&mut ch32rv_dmi::DebugModule::new(&mut d)).map_err(|e| e.to_string())
            }
        }
    }

    /// The chip id the attach read (DMI 0x7F on WCH parts), when there is one.
    pub(crate) fn chip_id(&self) -> Option<u32> {
        match self {
            OnTarget::Wch(s) => Some(s.attach.chip_id),
            OnTarget::Oep(x) => x.chip_id,
            OnTarget::OepHart(_, id) => *id,
        }
    }
}

/// en: Attach (halted) at whichever probe the command line names and run `f` with the target, its
/// family (for display) and its DB family (for the option block): an OEP address goes through the
/// OEP probe, anything else through a WCH-Link. On exit the OEP connection is detached and the
/// session ended; a WCH session drops as usual.
/// ja: コマンド行の probe に(止めて)attach し、target と family、DB の family を `f` に渡す。OEP の
/// address なら OEP、それ以外は WCH-Link。
pub(crate) fn on_target(
    cli: &Cli,
    cmd: &str,
    f: impl FnOnce(&mut OnTarget<'_, '_>, &str, &str) -> ExitCode,
) -> ExitCode {
    on_target_halted(cli, cmd, true, f)
}

/// [`on_target`], choosing whether an OEP attach halts the hart (a WCH-Link attach always does).
pub(crate) fn on_target_halted(
    cli: &Cli,
    cmd: &str,
    halt: bool,
    f: impl FnOnce(&mut OnTarget<'_, '_>, &str, &str) -> ExitCode,
) -> ExitCode {
    match crate::oep::addr(cli, cmd) {
        // en: `dbg` on another hart (`--core 1`, a CH32H417's V5F) goes over raw DMI with core 0
        // left running: a raw DMI write while the probe holds core 0 halted makes it drop the
        // registers it kept. DATA0 / DATA1 (a running program's dmseq / DMDATA console frame) are
        // put back afterwards, except under `dbg dmi`, whose writes are the user's. The hart stays
        // as the command leaves it, as on a WCH-Link (`dbg resume` lets it run).
        // ja: 別 hart の `dbg` は core 0 を走らせたまま生の DMI で。DATA0 / DATA1 は戻す
        // (`dbg dmi` を除く)。hart は WCH-Link と同じくコマンドが残した状態のまま。
        Ok(Some(a)) if cli.core != 0 => crate::oep::with_attached(cli, cmd, &a, false, |x| {
            if let Err(m) = crate::oep::other_hart_here(x) {
                return fail(cli, cmd, ErrorKind::CapabilityUnsupported, m, None);
            }
            let family = x.family.clone().unwrap_or_else(|| "unknown".to_owned());
            let mut h = crate::oep::OnHart::new(&mut x.t, x.core);
            let kept = (cmd != "dbg.dmi").then(|| h.keep_data()).flatten();
            let mut t = OnTarget::OepHart(h, x.chip_id);
            let code = f(&mut t, &family, &family);
            if let OnTarget::OepHart(mut h, _) = t {
                h.restore_data(kept);
            }
            code
        }),
        Ok(Some(a)) => crate::oep::with_attached(cli, cmd, &a, halt, |x| {
            let family = x.family.clone().unwrap_or_else(|| "unknown".to_owned());
            let db_family = family.clone();
            f(&mut OnTarget::Oep(x), &family, &db_family)
        }),
        Ok(None) => {
            let mut session = match crate::cmd_probe::attach(cli, cmd) {
                Ok(s) => s,
                Err(c) => return c,
            };
            let family = session.family();
            let db_family = db_family_of(&mut session);
            f(&mut OnTarget::Wch(&mut session), &family, &db_family)
        }
        Err(c) => c,
    }
}

/// en: The part a write went to, when the chip id (narrowed by `--chip`) names one: what the
/// summary line shows instead of the family, and `result.flash.sku`.
/// ja: 書き込んだ先の型番(chip id を `--chip` で絞って 1 つに決まったとき)。要約の行は family の
/// 代わりにこれを出し、`result.flash.sku` にも入れる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlashedPart {
    pub sku: String,
    pub flash_bytes: u32,
    pub sram_bytes: u32,
}

/// en: The flash window a write may use: the part's whole code flash when the DB knows it
/// (`ch32rv_target::code_flash_total`: the zero-wait part and the non-zero-wait part after it,
/// CH32V20x / V30x / V407 / X315), else `capacity` (what the probe reports, or the DB's
/// `flash_bytes` - the zero-wait part only on those families). The part comes from the chip id,
/// or `--chip` naming it.
/// ja: 書き込みに使える flash の窓。DB が型番の code flash の全体を知っていればそれ(zero-wait の外も
/// 含む)、無ければ `capacity`(probe の申告か DB の flash_bytes)。型番は chip id か `--chip`。
pub(crate) fn writable_flash(
    db: &ch32rv_target::Db,
    chip_id: u32,
    chip: Option<&str>,
    capacity: Option<u32>,
) -> Option<u32> {
    // The part's whole code flash, else its flash_bytes (a part `--chip` narrowed out of IDs
    // that several parts share: the probe and the ID alone leave `capacity` None there).
    let total = flashed_part(db, chip_id, chip)
        .map(|p| ch32rv_target::code_flash_total(&p.sku).unwrap_or(p.flash_bytes));
    match (capacity, total) {
        (Some(c), Some(t)) => Some(c.max(t)),
        (c, t) => c.or(t),
    }
}

/// en: Stop an image linked for more RAM than the attached part can have: the section that ends
/// highest in RAM (`.stack` at the top on ArduinoCore-CH32RV, NOLOAD) against the part's limit
/// ([`ch32rv_target::Resolution::ram_limit`]: the largest a RAM / flash split can give). Such an
/// image is written fine and dies at its first instruction. Only when certain: a bin / hex / UF2
/// (no sections), an unknown part, or a family whose RAM the DB does not describe pass.
/// `Err((message, hint))`.
/// ja: 付いている型番が持てる RAM より大きくリンクされた像を止める(書き込めても最初の命令で
/// 落ちる)。確かなときだけ: bin / hex / UF2、不明な型番、RAM を DB が描いていない family は通す。
pub(crate) fn check_ram(
    db: &ch32rv_target::Db,
    chip_id: u32,
    chip: Option<&str>,
    bytes: &[u8],
) -> Result<(), (String, &'static str)> {
    let Some(used) = ch32rv_flash::ram_use(bytes) else {
        return Ok(());
    };
    let part = db.resolve_with_chip(chip_id, chip);
    let Some(limit) = part.ram_limit() else {
        return Ok(());
    };
    if used.end <= ch32rv_flash::RAM_START.saturating_add(limit) {
        return Ok(());
    }
    let what = match &part {
        ch32rv_target::Resolution::Sku(s) => s.sku.clone(),
        ch32rv_target::Resolution::Family(_, c) => c
            .iter()
            .map(|s| s.sku.as_str())
            .collect::<Vec<_>>()
            .join(" / "),
        ch32rv_target::Resolution::Unknown => return Ok(()),
    };
    Err((
        format!(
            "this image is linked for {} of RAM ({} ends at {:#010x}), but this chip ({what}) has at most {}: it would fail at its first instruction",
            kib(used.bytes()),
            used.section,
            used.end,
            kib(limit)
        ),
        "build it for this chip's Part Number (or check --chip)",
    ))
}

fn kib(bytes: u32) -> String {
    if bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

pub(crate) fn flashed_part(
    db: &ch32rv_target::Db,
    chip_id: u32,
    chip: Option<&str>,
) -> Option<FlashedPart> {
    match db.resolve_with_chip(chip_id, chip) {
        ch32rv_target::Resolution::Sku(s) => Some(FlashedPart {
            sku: s.sku.clone(),
            flash_bytes: s.flash_bytes,
            sram_bytes: s.sram_bytes,
        }),
        _ => None,
    }
}

/// en: The summary line's target: `CH32V203C8T6 (64 KiB flash, 20 KiB SRAM; --chip CH32V20x)`
/// when the part is known (the `--chip` part only when it named something else, a family or a
/// series), else the family.
/// ja: 要約の行の書き込み先。型番が分かれば型番と大きさ(`--chip` が型番以外を名指したときはそれも)、
/// 分からなければ family。
pub(crate) fn flashed_to(family: &str, part: Option<&FlashedPart>, chip: Option<&str>) -> String {
    let Some(p) = part else {
        return family.to_owned();
    };
    let chip = chip
        .filter(|c| !c.eq_ignore_ascii_case(&p.sku))
        .map(|c| format!("; --chip {c}"))
        .unwrap_or_default();
    format!(
        "{} ({} KiB flash, {} KiB SRAM{chip})",
        p.sku,
        p.flash_bytes / 1024,
        p.sram_bytes / 1024
    )
}

pub(crate) fn db_family_of(session: &mut Session) -> String {
    let db = session.db();
    match db.resolve_by_chip_id(session.attach.chip_id) {
        ch32rv_target::Resolution::Sku(s) => s.family.clone(),
        ch32rv_target::Resolution::Family(fam, _) => fam,
        ch32rv_target::Resolution::Unknown => session.family(),
    }
}

/// en: RCC_RSTSCKR (reset flags, RMVF at bit 24) of a CH32 family: 0x4002_1028 on CH32H417 (its
/// RCC has PLLCFGR before INTR), 0x4002_1024 on every other CH32 (EVT headers). Not a CH32 (CH57x,
/// CH64x, ...): none.
/// ja: CH32 の RCC_RSTSCKR(reset 原因、bit24 が RMVF)。H417 だけ 0x4002_1028(INTR の前に PLLCFGR)。
pub(crate) fn reset_flags_register(family: &str) -> Option<u32> {
    let f = family.to_ascii_uppercase();
    if f.starts_with("CH32H41") {
        Some(0x4002_1028)
    } else if f.starts_with("CH32") {
        Some(0x4002_1024)
    } else {
        None
    }
}

const RCC_RMVF: u32 = 1 << 24;

/// en: Where a family's DBGMCU_CR keeps its watchdog freeze bits (EVT `*_dbgmcu.c` / `.h`).
/// ja: family の DBGMCU_CR の watchdog を止めるビットの在り処(EVT)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchdogFreeze {
    /// CSR 0x7C0 (`__get_DEBUG_CR`), these bits.
    Csr(u32),
    /// A memory-mapped DBGMCU register, these bits.
    Mmio(u32, u32),
}

/// en: The watchdog freeze for a CH32 family: IWDG_STOP / WWDG_STOP, which hold the watchdogs
/// while the core is halted. CH32V003 has them at bits 0 / 1 of CSR 0x7C0, the other CH32 with
/// that CSR at bits 8 / 9; CH32V103 in DBGMCU CFGR0 (0xE000D000, bits 0 / 1); CH32M030 has no
/// IWDG and its WWDG_STOP in DBGMCU CR2 (0xE000D004, bit 1). None elsewhere.
/// ja: family の watchdog の停止(core が止まっている間 watchdog を止める)。V003 は CSR 0x7C0 の
/// bit0/1、ほかの CH32 は bit8/9、V103 は 0xE000D000 の bit0/1、M030 は IWDG が無く 0xE000D004 の bit1。
pub(crate) fn watchdog_freeze(family: &str) -> Option<WatchdogFreeze> {
    let f = family.to_ascii_uppercase();
    if f == "CH32V003" {
        Some(WatchdogFreeze::Csr(0x3))
    } else if f.starts_with("CH32V10") {
        Some(WatchdogFreeze::Mmio(0xE000_D000, 0x3))
    } else if f.starts_with("CH32M030") {
        Some(WatchdogFreeze::Mmio(0xE000_D004, 0x2))
    } else if f.starts_with("CH32") {
        Some(WatchdogFreeze::Csr(0x300))
    } else {
        None
    }
}

/// en: Before a write, with the hart halted: freeze the watchdogs while it is halted (between a
/// stub's packets too) and give a running IWDG its longest timeout for when a stub or loader runs
/// (see [`ch32rv_flash::loader::stretch_iwdg`]). A reset-halt does not stop an IWDG that starts by
/// itself. Best effort.
/// ja: 書く前に(hart は止めておく)、止まっている間の watchdog を止め、stub や loader が走る間のために
/// 動いている IWDG の期限を延ばす。自動で始まる IWDG は reset-halt では止まらない。できるところだけ。
pub(crate) fn hold_watchdog<T: ch32rv_dmi::TargetAccess>(t: &mut T, family: &str) {
    if ch32rv_usb::replay::active() {
        return;
    }
    match watchdog_freeze(family) {
        Some(WatchdogFreeze::Csr(bits)) => {
            let mut dm = ch32rv_dmi::DebugModule::new(t);
            let csr = ch32rv_dmi::RegName::Csr(0x7C0);
            if let Ok(v) = dm.read_reg(csr) {
                let _ = dm.write_reg(csr, v | bits);
            }
        }
        Some(WatchdogFreeze::Mmio(addr, bits)) => {
            if let Ok(w) = t.read_words(addr, 1)
                && let Some(&v) = w.first()
            {
                let _ = t.write_words(addr, &[v | bits]);
            }
        }
        None => {}
    }
    if let Some(w) = ch32rv_flash::loader::iwdg(family) {
        let _ = ch32rv_flash::loader::stretch_iwdg(t, w);
    }
}

/// en: `flash --before halt`: stop the hart where it runs - no reset, so a board whose reset its
/// USB host sees (a USB device powered by its port: the hub took a reset for an unplug and cut
/// the port's power) is left alone - and freeze the watchdogs while it is halted (best effort:
/// set on what the family has, a failure is not reported), and stretch a running IWDG, which
/// counts again while a stub or loader runs.
/// ja: `flash --before halt`: reset せずにその場で止める(reset を host が抜き差しと見る USB 給電の
/// 板向け)。止まっている間の watchdog を止める(できるところだけ)。stub や loader が走る間はまた
/// 数えるので、動いている IWDG の期限も延ばす。
pub(crate) fn halt_in_place<T: ch32rv_dmi::TargetAccess>(
    t: &mut T,
    family: &str,
) -> Result<(), ch32rv_dmi::DmiError> {
    t.halt()?;
    if ch32rv_usb::replay::active() {
        return Ok(());
    }
    hold_watchdog(t, family);
    stop_dma(t, family);
    halve_hclk_for_flash(t, family);
    Ok(())
}

/// en: The channel configuration registers (CFGR, EN at bit 0) of a family's DMA controllers, by
/// controller (EVT `DMAy_Channelx_BASE`): from +8, 0x14 apart, but for the later ones of the
/// CH32V30x's DMA2 and the CH32V407's, 0x10 apart. A channel a part lacks reads 0.
/// ja: DMA の各チャネルの CFGR(EN は bit0)。0x14 おきで、V30x の DMA2 と V407 の後ろのほうは 0x10 おき。
fn dma_channels(family: &str) -> [Vec<u32>; 2] {
    let f = family.to_ascii_uppercase();
    let run = |base: u32, wide: u32, narrow: u32| -> Vec<u32> {
        let tail = base + 8 + 0x14 * wide;
        (0..wide)
            .map(|i| base + 8 + 0x14 * i)
            .chain((0..narrow).map(|i| tail - 4 + 0x10 * i))
            .collect()
    };
    let (one, two) = (0x4002_0000, 0x4002_0400);
    if f.starts_with("CH32V40") || f.starts_with("CH32V41") {
        [run(one, 7, 6), run(two, 7, 4)]
    } else if f.starts_with("CH32V30") || f.starts_with("CH32V31") {
        [run(one, 7, 0), run(two, 7, 4)]
    } else if f.starts_with("CH32X31") {
        [run(one, 11, 0), Vec::new()]
    } else if f.starts_with("CH32V10") {
        [run(one, 7, 0), run(two, 5, 0)]
    } else if f.starts_with("CH32V20") || f.starts_with("CH32H41") {
        [run(one, 8, 0), run(two, 8, 0)]
    } else if f.starts_with("CH32L103") || f.starts_with("CH32X035") {
        [run(one, 8, 0), Vec::new()]
    } else if f.starts_with("CH32") {
        [run(one, 7, 0), Vec::new()]
    } else {
        [Vec::new(), Vec::new()]
    }
}

/// en: Stop the DMA channels of a halted target before a stub or loader goes to its RAM - after a
/// reset too: a CH32V103 goes on with its DMA through an OEP probe's reset-halt (AHBPCENR and
/// CFGR kept, 2026-12-26), and would write into the next sketch's RAM as well. DMA does not stop
/// with the hart, and a circular one writes over the loader (a
/// CH32V203's ADC into 8 KB: "did not read back as written", every time, 2026-12-26). Only EN is
/// cleared, on the controllers whose clock is on; a USB peripheral's own DMA is another one, so
/// its host sees nothing. The reset after writing starts the program over; with `--reset none` /
/// `halt` the channels stay stopped. Best effort.
/// ja: 止めた target の DMA を、stub や loader を RAM に置く前に止める。reset の後でも要る(V103 は
/// OEP の reset-halt の後も DMA が動き続け、次の sketch の RAM も壊しうる)。DMA は hart を
/// 止めても動き続け、循環のものは loader を上書きする。落とすのは EN だけ。USB の周辺が持つ DMA は
/// 別なので、ホストからは何も見えない。`--reset none` / `halt` では止まったまま。できるところだけ。
pub(crate) fn stop_dma<T: ch32rv_dmi::TargetAccess>(t: &mut T, family: &str) {
    if ch32rv_usb::replay::active() {
        return;
    }
    // RCC_HBPCENR: after PLLCFGR on the CH32H417.
    let enable = if family.to_ascii_uppercase().starts_with("CH32H41") {
        0x4002_1018
    } else {
        0x4002_1014
    };
    let word = |t: &mut T, a: u32| t.read_words(a, 1).ok().and_then(|w| w.first().copied());
    let channels = dma_channels(family);
    if channels[0].is_empty() {
        return;
    }
    let Some(clocks) = word(t, enable) else {
        return;
    };
    for (i, regs) in channels.iter().enumerate() {
        if clocks & (1 << i) == 0 {
            continue;
        }
        for &reg in regs {
            if let Some(v) = word(t, reg)
                && v & 1 != 0
            {
                let _ = t.write_words(reg, &[v & !1]);
            }
        }
    }
}

/// A target that is only its registers, for the tests that read and write a few.
#[cfg(test)]
pub(crate) mod mmio_fake {
    use ch32rv_dmi::{DmiError, DtmAccess, ResetMode, ResetResult, RunResult, TargetAccess};
    use std::collections::BTreeMap;

    pub(crate) struct Mmio {
        pub regs: BTreeMap<u32, u32>,
        pub writes: Vec<(u32, u32)>,
    }

    impl Mmio {
        pub(crate) fn new(regs: &[(u32, u32)]) -> Self {
            Mmio {
                regs: regs.iter().copied().collect(),
                writes: Vec::new(),
            }
        }
    }

    impl DtmAccess for Mmio {
        fn dmi_read(&mut self, _: u8) -> Result<u32, DmiError> {
            Ok(0)
        }
        fn dmi_write(&mut self, _: u8, _: u32) -> Result<(), DmiError> {
            Ok(())
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
    }

    impl TargetAccess for Mmio {
        fn max_block_words(&self) -> usize {
            64
        }
        fn read_words(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
            Ok((0..count as u32)
                .map(|i| self.regs.get(&(addr + 4 * i)).copied().unwrap_or(0))
                .collect())
        }
        fn write_words(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
            for (i, w) in words.iter().enumerate() {
                self.regs.insert(addr + 4 * i as u32, *w);
                self.writes.push((addr + 4 * i as u32, *w));
            }
            Ok(())
        }
        fn run_until_halt(
            &mut self,
            _: u32,
            _: &[(u16, u32)],
            _: &[u16],
            _: std::time::Duration,
        ) -> Result<RunResult, DmiError> {
            Err(DmiError::Timeout)
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume_once(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn reset(&mut self, _: ResetMode) -> Result<ResetResult, DmiError> {
            Ok(ResetResult { pc: 0 })
        }
    }
}

#[cfg(test)]
mod dma_tests {
    use super::mmio_fake::Mmio;
    use super::*;

    #[test]
    fn dma_channels_are_where_the_headers_put_them() {
        assert_eq!(dma_channels("CH32V003")[0].last(), Some(&0x4002_0080));
        assert!(dma_channels("CH32V006")[1].is_empty());
        assert_eq!(dma_channels("CH32V20x")[0].last(), Some(&0x4002_0094));
        assert_eq!(dma_channels("CH32V103")[1].last(), Some(&0x4002_0458));
        assert_eq!(
            dma_channels("CH32V307")[1][6..],
            [
                0x4002_0480,
                0x4002_0490,
                0x4002_04A0,
                0x4002_04B0,
                0x4002_04C0
            ]
        );
        assert_eq!(dma_channels("CH32V407")[0].last(), Some(&0x4002_00E0));
        assert_eq!(dma_channels("CH32H417")[1].last(), Some(&0x4002_0494));
        assert_eq!(dma_channels("CH32X315")[0].last(), Some(&0x4002_00D0));
    }

    #[test]
    fn only_running_channels_of_a_clocked_controller_are_stopped() {
        let regs = [
            (0x4002_0008, 0x25A1),
            (0x4002_001C, 0x25A0),
            (0x4002_0408, 0x81),
        ];
        let mut t = Mmio::new(&regs);
        t.regs.insert(0x4002_1014, 0x5);
        stop_dma(&mut t, "CH32V307");
        assert_eq!(t.writes, [(0x4002_0008, 0x25A0)]);
        let mut t = Mmio::new(&regs);
        t.regs.insert(0x4002_1014, 0x4);
        stop_dma(&mut t, "CH32V307");
        assert!(t.writes.is_empty());
        // The CH32H417's clock register is one word further.
        let mut t = Mmio::new(&regs);
        t.regs.insert(0x4002_1018, 0x3);
        stop_dma(&mut t, "CH32H417");
        assert_eq!(t.writes, [(0x4002_0008, 0x25A0), (0x4002_0408, 0x80)]);
    }
}

/// RCC_CFGR0 on the CH32V20x / V30x.
const RCC_CFGR0: u32 = 0x4002_1004;

/// en: CH32V20x / V30x: halve HCLK when the system clock is the PLL and HCLK is not divided.
/// Their EVT (FLASH_Program) says that above 120 MHz HCLK must be halved for flash operations,
/// keeping the flash access clock at 60 MHz or less (FLASH_CTLR.SCKMOD halves it again by
/// default); a target halted in place may be running at 144 MHz, where a reset-halt starts at the
/// 8 MHz HSI. The PLL frequency is not worked out: halving it whenever it may be over is safe. The
/// `--reset run` that follows puts the clocks back; `--reset none` / `halt` leave HCLK halved.
/// Best effort, like the rest.
/// ja: V20x / V30x で、system clock が PLL で HCLK が分周されていなければ半分にする(EVT: 120 MHz を
/// 超えるとき flash の操作には HCLK を半分に。その場で止めた target は 144 MHz のことがある)。PLL の
/// 周波数は求めず、超えうるときは半分にする。続く `--reset run` で戻る(none / halt では半分のまま)。
fn halve_hclk_for_flash<T: ch32rv_dmi::TargetAccess>(t: &mut T, family: &str) {
    let f = family.to_ascii_uppercase();
    if !(f.starts_with("CH32V20X") || f.starts_with("CH32V30")) {
        return;
    }
    if let Ok(w) = t.read_words(RCC_CFGR0, 1)
        && let Some(&v) = w.first()
        && v & 0x0C == 0x08
        && v & 0x80 == 0
    {
        let _ = t.write_words(RCC_CFGR0, &[(v & !0xF0) | 0x80]);
    }
}

/// en: Clear the reset flags (RMVF) before a reset that runs what was just written. A bootloader
/// that stays on a pin reset (UIAPduino's, factory and custom: PINRSTF) otherwise keeps the board
/// in itself after the probe's reset when the board was put there with its RESET button, as the
/// flags survive a software reset. Read-modify-write (bit 0 is LSION); best effort - the reset
/// that follows is what matters, so a failure here is not reported.
/// ja: 書いたものを動かす reset の前に reset 原因を消す(RMVF)。PINRSTF で留まる bootloader
/// (UIAPduino の出荷時・自作)は、RESET ボタンで入れた後だと probe の reset の後も留まる(原因は
/// ソフトリセットでは消えない)。bit0 が LSION なので読んで足して書く。失敗しても続ける。
pub(crate) fn clear_reset_flags<T: ch32rv_dmi::TargetAccess + ?Sized>(t: &mut T, family: &str) {
    // en: A replay holds the traffic recorded before this step existed. ja: 再生はこの手順の前の録音。
    if ch32rv_usb::replay::active() {
        return;
    }
    let Some(reg) = reset_flags_register(family) else {
        return;
    };
    let _ = t.halt();
    if let Ok(w) = t.read_words(reg, 1)
        && let Some(&v) = w.first()
    {
        let _ = t.write_words(reg, &[v | RCC_RMVF]);
    }
}

/// en: The option-byte block base for a DB family, from the generated device DB. Fail-closed: the
/// block is **not** at a universal address - most parts put it at `0x1FFF_F800` but CH32M030 uses
/// `0x1FFF_F300` - so a family the DB does not carry gets an error instead of a guess that would
/// read, and worse program, the wrong memory.
/// ja: DB family の option byte ブロック先頭番地(生成 DB 由来)。**共通番地ではない**
/// (CH32M030 は `0x1FFF_F300`)ので、DB に無い family は推測せずエラーにする。
pub(crate) fn option_base(db_family: &str) -> Result<u32, String> {
    ch32rv_target::option_bytes_layout(db_family)
        .map(|l| l.base)
        .ok_or_else(|| {
            format!(
                "the option-byte block location for {db_family} is not in the device DB, and it is not the same address on every part (CH32M030 uses 0x1FFF_F300) - refusing to guess"
            )
        })
}

/// en: A warning when the family's reference manual describes a different option-byte programming
/// procedure than the half-word (OBPG) one implemented here. Not fatal: the OBPG path is verified
/// on CH32L103, which the DB classifies `ftpg`, so the classification alone must not gate the
/// write - but on an untested family it is worth saying out loud.
/// ja: RM が本実装(OBPG の half-word 書き)と別の手順を書いている family への警告。致命ではない
/// (`ftpg` 分類の L103 で OBPG 経路が実機検証済みのため)が、未検証 family では明示する。
fn option_method_warning(db_family: &str) -> Option<String> {
    let layout = ch32rv_target::option_bytes_layout(db_family)?;
    (layout.write_method == "ftpg" && db_family != "CH32L103").then(|| {
        format!(
            "{db_family}: the reference manual programs option bytes by the fast-page (FTPG) procedure, while this writes half-words (OPTPG). The half-word path is verified here on CH32L103 only"
        )
    })
}

/// en: The blanket option-byte image used only when the target's current bytes cannot be read
/// back: RDPR off, everything else `0xff`, each with its complement. It is a last resort - see
/// [`unprotect_image`] for why writing it unconditionally is wrong.
/// ja: 現在値が読めないときだけ使う一律 image(RDPR off + 他 `0xff`)。最後の手段。
pub(crate) const BLANKET_FACTORY: [u8; 16] = [
    0xA5, 0x5A, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00,
];

/// en: True when the 16 bytes read back look like real option bytes: RDPR and USER each agree with
/// their complement. Data/WRPR are deliberately not checked - CH32V103 ships those complements as
/// `0xff` rather than the inverse (measured 2026-09-06),
/// so requiring all eight pairs would reject a healthy part.
/// ja: 読み戻した 16 byte が本物の option bytes に見えるか(RDPR と USER が補数と整合)。V103 は
/// Data/WRPR の補数を持たない実測があるので、そこは検査しない。
pub(crate) fn option_bytes_plausible(raw: &[u8; 16]) -> bool {
    raw[0] ^ raw[1] == 0xFF && raw[2] ^ raw[3] == 0xFF
}

/// en: The image that clears read protection **without changing anything else the part carries**.
/// Writing a blanket `USER=0xff` is wrong on real silicon: the reference manuals leave some USER
/// bits indeterminate or non-`1` at reset, and the bench measurements show they differ per part -
/// CH32V20x/V307 ship `RAM_CODE_MOD` (`[7:5]`, the SRAM/flash split) as `001`/`101`, and CH32V003
/// ships `RST_MODE` (`[4:3]`, the NRST pin function) as `10b`. Clearing read protection must not
/// silently repartition SRAM or turn NRST into GPIO, so only RDPR and its complement are replaced.
/// ja: **他を一切変えずに**読み出し保護だけ解除する image。一律 `USER=0xff` は実機と合わない
/// (V20x/V307 の `RAM_CODE_MOD`、V003 の `RST_MODE` は出荷値が `0xff` ではない)。保護解除が
/// SRAM 分割や NRST の機能を書き換えてはいけないので、RDPR と補数だけ差し替える。
pub(crate) fn unprotect_image(current: &[u8; 16]) -> [u8; 16] {
    let mut img = *current;
    img[0] = 0xA5;
    img[1] = 0x5A;
    img
}

/// en: The USER byte for `option reset`: every bit the device DB documents goes back to its
/// reference-manual reset value, and every other bit keeps what the part currently has. The DB does
/// not carry the multi-bit fields (CH32V003 `RST_MODE`, CH32V20x/V307 `RAM_CODE_MOD`), and the
/// manuals give `RAM_CODE_MOD` no reset value at all, so those cannot be reconstructed - keeping the
/// part's own value is the only answer that does not invent one.
/// ja: `option reset` の USER byte。DB が定義する bit は RM の復位値へ戻し、それ以外は現在値を保つ。
/// 多 bit フィールド(`RST_MODE` / `RAM_CODE_MOD`)は DB に無く、RM も `RAM_CODE_MOD` の復位値を
/// 書いていないので、再構成せず現在値を残す。
pub(crate) fn reset_user_byte(db_family: &str, current: u8) -> u8 {
    ch32rv_target::option_user_fields(db_family)
        .iter()
        .fold(current, |user, f| f.set(user, f.default))
}

/// Confirm a destructive option-byte write (the shared gate: `--yes` skips it,
/// `--non-interactive` without `--yes` refuses, otherwise prompt on the terminal).
fn ob_confirm(cli: &Cli, prompt: &str) -> bool {
    crate::cmd_probe::confirm_destructive(cli, prompt).is_ok()
}

/// Parse exactly 16 hex bytes (optionally space/`:`-separated) for `option write-raw`.
fn parse_hex16(s: &str) -> Result<[u8; 16], String> {
    let clean: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '_')
        .collect();
    if clean.len() != 32 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "expected 16 hex bytes (32 hex digits), got {} digit(s)",
            clean.len()
        ));
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// en: Read the 16 option bytes plus the DB family string (for USER-field names) - attach, halt,
/// read, detach. ja: 16 byte の option bytes と DB family(USER field 名用)を読む。
/// en: The option bytes a write starts from, read with the target stopped at its reset vector:
/// what is read here is written back, and a read taken while the program ran can be wrong - on a
/// UIAPduino whose sketch holds D- low, SWIO read data0 0xff as 0xf7 / 0xd7 (2026-12-02), and
/// `option set` would have written that. Out of reset the pins and clocks are at their defaults.
/// CH32H417 (and a reset that cannot stop) is only halted, as before.
/// ja: 書き込みの元にする option bytes。リセットベクタで止めて読む(ここで読んだ値を書き戻すので。
/// D- を Low にするスケッチの UIAPduino では、走った後の SWIO の読みで data0 0xff が 0xf7 / 0xd7 に
/// なり、option set はそれを書くところだった)。H417 と止められないときは今までどおり halt だけ。
fn read_option_bytes(cli: &Cli, cmd: &str) -> Result<(String, [u8; 16]), ExitCode> {
    read_option_bytes_at(cli, cmd, true).map(|(_, db_family, ob)| (db_family, ob))
}

/// The option bytes with the target's family (for display) and DB family (for decoding).
fn read_option_bytes_full(cli: &Cli, cmd: &str) -> Result<(String, String, [u8; 16]), ExitCode> {
    read_option_bytes_at(cli, cmd, false)
}

/// [`read_option_bytes_full`], stopping the target at its reset vector first when `from_reset`.
fn read_option_bytes_at(
    cli: &Cli,
    cmd: &str,
    from_reset: bool,
) -> Result<(String, String, [u8; 16]), ExitCode> {
    let mut got = None;
    let code = on_target(cli, cmd, |t, family, db_family| {
        let base = match option_base(db_family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, cmd, ErrorKind::CapabilityUnsupported, msg, None),
        };
        let stopped =
            from_reset && !db_family.eq_ignore_ascii_case("CH32H417") && t.reset_halt().is_ok();
        if !stopped && let Err(e) = t.halt() {
            return fail(
                cli,
                cmd,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            );
        }
        match t.read_mem(base, 16) {
            Ok(v) if v.len() >= 16 => {
                let mut a = [0u8; 16];
                a.copy_from_slice(&v[..16]);
                got = Some((family.to_owned(), db_family.to_owned(), a));
                ExitCode::SUCCESS
            }
            Ok(_) => fail(
                cli,
                cmd,
                ErrorKind::TransferFailed,
                "the option-byte read came back short (fewer than 16 bytes)",
                None,
            ),
            Err(e) => fail(
                cli,
                cmd,
                ErrorKind::TransferFailed,
                format!("reading option bytes failed: {e}"),
                None,
            ),
        }
    });
    got.ok_or(code)
}

/// en: Erase + program the 16 option bytes to `new` (value+complement pairs, as `option get`
/// returns), then read back and verify. `new[0]` (RDPR) is programmed first so read protection is
/// re-established immediately. The bytes take effect after a system reset. ja: option bytes を
/// `new` へ erase+program し read-back で検証。RDPR を最初に書く。反映は system reset 後。
fn program_option(cli: &Cli, cmd: &str, new: &[u8; 16]) -> ExitCode {
    on_target(cli, cmd, |t, family, db_family| {
        let base = match option_base(db_family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, cmd, ErrorKind::CapabilityUnsupported, msg, None),
        };
        if let Some(w) = option_method_warning(db_family) {
            crate::warn("option-write-method", w);
        }
        // en: From a target stopped at its reset vector, as the bytes were read
        // ([`read_option_bytes`]): the program that ran in between does not run under the write.
        // ja: 読んだときと同じく、リセットベクタで止めてから書く(間に走ったプログラムを止める)。
        let stopped = !db_family.eq_ignore_ascii_case("CH32H417") && t.reset_halt().is_ok();
        if !stopped && let Err(e) = t.halt() {
            return fail(
                cli,
                cmd,
                ErrorKind::AttachFailed,
                format!("halt failed: {e}"),
                None,
            );
        }
        // A reset between the erase and the write would leave the option bytes erased (protected).
        t.hold_watchdog(db_family);
        let before = {
            let before = match t.read_mem(base, 16) {
                Ok(v) => v,
                Err(e) => {
                    return fail(
                        cli,
                        cmd,
                        ErrorKind::TransferFailed,
                        format!("reading option bytes failed: {e}"),
                        None,
                    );
                }
            };
            if let Err(e) = t.with_flash_dm(|dm| dm.flash_program_option_bytes(base, new)) {
                return fail(
                    cli,
                    cmd,
                    ErrorKind::TransferFailed,
                    format!(
                        "programming the option bytes failed: {e}; the target may be left with erased (read-protected) option bytes"
                    ),
                    Some(
                        "run `ch32rv recover` to diagnose the target (it changes nothing without --method)",
                    ),
                );
            }
            before
        };
        // en: Verify after a reset, not straight after the write. On CH32V103 the option area
        // keeps reading back the pre-write image until the target resets - `option set
        // STOPRST=0` was measured reporting a false verify-mismatch while the write had in fact
        // taken, and a fresh session showed the new value. Option bytes only take effect at
        // reset anyway, so resetting first is also what the caller wants. Re-read a couple of
        // times in case the reset is still settling; a mismatch that survives that is a genuine
        // write failure (exit 30).
        // ja: 検証は reset 後に行う。V103 は reset するまで書込前の像を読み続け、書けているのに
        // verify-mismatch を返していた(実測)。option bytes はどのみち reset で反映されるので、
        // reset してから読むのが意味的にも正しい。落ち着くまで数回読み直す。
        // en: The reset stops at the reset vector, so the program does not run before the
        // read-back: on a UIAPduino whose sketch holds D- low, SWIO reads after the sketch ran
        // came back wrong (data0 0xff as 0xf7 / 0xd7) and `option set` reported its own correct
        // write as a mismatch, 2026-12-02. Not on CH32H417 (as in `flash`: it stops only after
        // code copied to RAM ran), nor where the reset cannot stop: there, reset, run 50 ms, halt.
        // ja: reset はリセットベクタで止め、読み戻しの前にプログラムを走らせない(D- を Low にする
        // スケッチの UIAPduino では、走った後の SWIO の読みが化け、正しい書き込みを不一致と報告した)。
        // H417 と止められないときは、今までどおり reset、50 ms、halt。
        // en: A reset that stops is not a system reset everywhere: over a WCH-Link the DM's
        // ndmreset left a CH32V103 reading its old option bytes. A mismatch after it is read
        // again after a system reset (the program then runs for 50 ms first, as before).
        // ja: 止める reset は、どこでも system reset とは限らない(WCH-Link の ndmreset では V103
        // が古い option を読み続けた)。そこで不一致なら、system reset の後にもう一度読む。
        let matches = |after: &[u8]| (0..16).step_by(2).all(|i| after.get(i) == Some(&new[i]));
        let stopped = !db_family.eq_ignore_ascii_case("CH32H417") && t.reset_halt().is_ok();
        let mut after = Vec::new();
        for pass in 0..2 {
            if pass == 1 || !stopped {
                t.system_reset();
                std::thread::sleep(Duration::from_millis(50));
                if let Err(e) = t.halt() {
                    return fail(
                        cli,
                        cmd,
                        ErrorKind::AttachFailed,
                        format!("halt after the option reset failed: {e}"),
                        None,
                    );
                }
            }
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(50));
                }
                after = match t.read_mem(base, 16) {
                    Ok(v) => v,
                    Err(e) => {
                        return fail(
                            cli,
                            cmd,
                            ErrorKind::TransferFailed,
                            format!("reading the option bytes back after the write failed: {e}"),
                            None,
                        );
                    }
                };
                if matches(&after) {
                    break;
                }
            }
            if matches(&after) || !stopped {
                break;
            }
        }
        // en: With protection now in force the option area may read back something else: a
        // CH32V103 gave the start of its code flash, and a write that took was reported as a
        // mismatch (2026-12-24). FLASH_OBR.RDPRT says whether it is in force.
        // ja: 保護がかかると option の番地から別の値が読めることがある(V103 は code flash の先頭)。
        // かかったかどうかは FLASH_OBR.RDPRT で見る。
        let mut unreadable = false;
        if new[0] != 0xA5 && !matches(&after) {
            unreadable = t.read_mem(crate::cmd_isp::FLASH_OBR, 4).is_ok_and(|v| {
                v.first()
                    .is_some_and(|b| u32::from(*b) & crate::cmd_isp::OBR_RDPRT != 0)
            });
            if unreadable {
                after = new.to_vec();
            }
        }
        // The option bytes are in place: let the target run its (possibly erased) program.
        let _ = t.resume();
        if let Some(i) = (0..16).step_by(2).find(|&i| after.get(i) != Some(&new[i])) {
            return fail(
                cli,
                cmd,
                ErrorKind::VerifyMismatch,
                format!(
                    "option byte {i} reads back 0x{:02x}, not the requested 0x{:02x} (before={}, after={})",
                    after.get(i).copied().unwrap_or(0),
                    new[i],
                    hex(&before),
                    hex(&after)
                ),
                Some("the write did not take; check the target is not write-protected"),
            );
        }
        if cli.json {
            let mut env = ResultEnvelope::success(cmd);
            env.result = Some(serde_json::json!({
                "family": family,
                "before": hex(&before),
                "after": hex(&after),
                "verified": !unreadable,
                "note": if unreadable {
                    "read protection is in force; the option bytes do not read back under it, so \"after\" is what was written"
                } else {
                    "option bytes take effect after a power-on / system reset"
                },
            }));
            crate::print_envelope(&env)
        } else {
            println!(
                "option bytes: {} -> {} ({family})",
                hex(&before),
                hex(&after)
            );
            if unreadable {
                println!(
                    "note: read protection is in force; the option bytes do not read back under it, so the second value is what was written"
                );
            } else {
                println!("note: option bytes take effect after a power-on / system reset");
            }
            ExitCode::SUCCESS
        }
    })
}

/// `target option write-raw <hex>`: overwrite the 16 option bytes with a raw value (expert).
pub fn option_write_raw(cli: &Cli, hexstr: &str) -> ExitCode {
    const CMD: &str = "target.option.write-raw";
    let bytes = match parse_hex16(hexstr) {
        Ok(b) => b,
        Err(m) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                m,
                Some("e.g. a55aff00ff00ff00ff00ff00ff00ff00 (16 bytes: RDPR nRDPR USER nUSER ...)"),
            );
        }
    };
    if bytes[0] != 0xA5
        && !ob_confirm(
            cli,
            &format!(
                "RDPR byte is 0x{:02x} (not 0xA5): this ENABLES read protection - flash becomes unreadable until you unprotect (which erases it). Continue?",
                bytes[0]
            ),
        )
    {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "aborted: RDPR would enable read protection (pass --yes to force)",
            None,
        );
    }
    if !ob_confirm(cli, "Overwrite the target's option bytes?") {
        return fail(cli, CMD, ErrorKind::Usage, "aborted (no --yes)", None);
    }
    program_option(cli, CMD, &bytes)
}

/// `target option reset`: restore factory-default option bytes (RDPR off, USER/Data/WRP cleared).
pub fn option_reset(cli: &Cli) -> ExitCode {
    const CMD: &str = "target.option.reset";
    // Read first: the USER bits the DB does not document (CH32V003 `RST_MODE`, CH32V20x/V307
    // `RAM_CODE_MOD`) have no reconstructable reset value, and the parts do not ship them as 1, so
    // they are carried over instead of being blanked. Data/WRPR are genuinely cleared.
    let (db_family, current) = match read_option_bytes(cli, CMD) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let user = reset_user_byte(&db_family, current[2]);
    let mut defaults = BLANKET_FACTORY;
    defaults[2] = user;
    defaults[3] = !user;
    if !ob_confirm(
        cli,
        &format!(
            "Restore factory-default option bytes (RDPR off, USER=0x{user:02x}, Data/WRP cleared)?"
        ),
    ) {
        return fail(cli, CMD, ErrorKind::Usage, "aborted (no --yes)", None);
    }
    if current[2] != user {
        println!("option reset: USER 0x{:02x} -> 0x{user:02x}", current[2]);
    }
    program_option(cli, CMD, &defaults)
}

/// en: `target option set <key=value ...>`: read-modify-write in the one option vocabulary
/// (crate::optbytes, shared with `isp config set`). Complement bytes are recomputed.
/// `read-protect=off` on a protected part triggers a full mass erase.
/// ja: `target option set`。`isp config set` と同じ語彙で read-modify-write。補数は再計算。
/// 保護中の `read-protect=off` は全消去を伴う。
pub fn option_set(cli: &Cli, kv: &[String]) -> ExitCode {
    const CMD: &str = "target.option.set";
    let (db_family, ob) = match read_option_bytes(cli, CMD) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let layout = crate::optbytes::Layout::of(&db_family);
    let mut f = crate::optbytes::from_ob16(&ob);
    // en: `target protect on` writes 0xFF too. ja: `target protect on` と同じ 0xFF。
    let applied = match crate::optbytes::apply(&layout, &mut f, kv, 0xFF) {
        Ok(a) => a,
        Err(m) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                m,
                Some(&format!("keys for {db_family}: {}", layout.keys())),
            );
        }
    };
    let changes = applied.changes.join(", ");
    let prompt = match applied.read_protect {
        Some(false) => format!(
            "Apply option changes [{changes}]? read-protect=off ERASES ALL FLASH (mass erase)."
        ),
        Some(true) => format!(
            "Apply option changes [{changes}]? read-protect=on makes the flash unreadable/undebuggable."
        ),
        None => format!("Apply option changes [{changes}]?"),
    };
    if !ob_confirm(cli, &prompt) {
        return fail(cli, CMD, ErrorKind::Usage, "aborted (no --yes)", None);
    }
    program_option(cli, CMD, &crate::optbytes::to_ob16(f))
}

/// `target protect on|off`: enable/disable flash read protection (RDPR). Turning it OFF triggers a
/// full mass erase of the target's flash.
/// Emit a no-op success ("read protection is already <state>") that still produces a JSON envelope.
fn already_in_state(cli: &Cli, cmd: &str, protected: bool) -> ExitCode {
    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(serde_json::json!({ "changed": false, "read_protected": protected }));
        crate::print_envelope(&env)
    } else {
        println!(
            "read protection is already {}",
            if protected { "ON" } else { "OFF" }
        );
        ExitCode::SUCCESS
    }
}

pub fn protect(cli: &Cli, state: SwitchState) -> ExitCode {
    const CMD: &str = "target.protect";
    let mut ob = match read_option_bytes(cli, CMD) {
        Ok((_family, b)) => b,
        Err(c) => return c,
    };
    match state {
        SwitchState::On => {
            if ob[0] != 0xA5 {
                return already_in_state(cli, CMD, true);
            }
            if !ob_confirm(
                cli,
                "Enable read protection? The flash becomes unreadable/undebuggable until you turn it OFF (which ERASES all flash).",
            ) {
                return fail(cli, CMD, ErrorKind::Usage, "aborted (no --yes)", None);
            }
            ob[0] = 0xFF;
            ob[1] = 0x00;
        }
        SwitchState::Off => {
            if ob[0] == 0xA5 {
                return already_in_state(cli, CMD, false);
            }
            if !ob_confirm(
                cli,
                "Disable read protection? This ERASES ALL FLASH (mass erase) on the target.",
            ) {
                return fail(cli, CMD, ErrorKind::Usage, "aborted (no --yes)", None);
            }
            ob[0] = 0xA5;
            ob[1] = 0x5A;
        }
    }
    program_option(cli, CMD, &ob)
}

/// en: `target list`: every place a target can be reached, in `probe list`'s order (kind, then
/// the USB position as numbers) and with its first columns: WCH-Links (from USB descriptors, not
/// opened), each port of an OEP probe on USB (its labels read lock-free and briefly), the OEP
/// probes on the network, CH32RV applications and ISP / HID bootloaders (as discovery lists
/// them). With `identify`, the chip columns are filled from `target info` run in a child process
/// per place (the OEP ports by default; WCH-Links too with `all`, whose attach halts the target
/// and sets its clock); the columns stay the same.
/// ja: `target list`。`probe list` と同じ並びと先頭の列で、ターゲットに届く場所を出す。`identify`
/// なら子 process の `target info` でチップの列を埋める(列は変わらない)。
pub fn list(cli: &Cli, identify: Option<crate::args::IdentifyScope>) -> ExitCode {
    use crate::args::IdentifyScope;
    use crate::cmd_probe::topology_key;
    const CMD: &str = "target.list";
    struct Place {
        address: String,
        mode: &'static str,
        topology: String,
        model: String,
        label: String,
        properties: serde_json::Value,
        probe: Option<String>,
    }
    let mut places: Vec<Place> = Vec::new();
    // WCH-Links.
    let mut links = crate::cmd_probe::wch_devices().unwrap_or_default();
    links.sort_by_key(|e| topology_key(&e.dev.topology()));
    for e in &links {
        let topology = e.dev.topology();
        let (address, probe) = match e.dev.serial() {
            Some(sn) => (format!("wchlink://{sn}"), format!("serial:{sn}")),
            None => (
                format!("wchlink://usb-{topology}"),
                format!("topology:{topology}"),
            ),
        };
        places.push(Place {
            label: format!("WCH-Link {}", e.dev.serial().unwrap_or(&topology)),
            address,
            mode: crate::cmd_probe::mode_str(e.mode),
            // The model as `probe list` names it (the probe asked briefly, as there).
            model: crate::cmd_probe::report_for(e).0.model,
            properties: serde_json::json!({
                "usb": e.dev.usb_id(), "serial": e.dev.serial(), "topology": topology,
            }),
            topology,
            probe: Some(probe),
        });
    }
    // OEP probes on USB: one place per port their labels name (none: the probe is not a place).
    let mut oep = crate::oep::oep_devices();
    oep.sort_by_key(|d| topology_key(&d.topology()));
    let mut on_usb = Vec::new();
    for d in &oep {
        let id = crate::oep::probe_id(d);
        on_usb.push(id.clone());
        let ports = crate::oep::probe_for_listing(d)
            .and_then(|mut p| ch32rv_oep::config::labels(&mut p).ok())
            .map(|l| ch32rv_oep::config::ports_named(&l))
            .unwrap_or_default();
        let names = ports;
        for port in names {
            let address = format!("oep://{id}/{port}");
            places.push(Place {
                label: format!("{port} on OEP probe {id}"),
                mode: "oep",
                topology: d.topology(),
                model: d.product().unwrap_or("OEP probe").to_owned(),
                properties: serde_json::json!({
                    "usb": d.usb_id(), "serial": d.serial(), "topology": d.topology(),
                    "port_name": port, "ports": d.serial_ports(),
                }),
                probe: Some(address.clone()),
                address,
            });
        }
    }
    // The rest as discovery lists them: OEP probes on the network, applications, bootloaders.
    let mut rest: Vec<Place> = crate::cmd_arduino::list_ports()
        .into_iter()
        .filter_map(|p| {
            let protocol = p["protocol"].as_str().unwrap_or("").to_owned();
            let address = p["address"].as_str().unwrap_or("-").to_owned();
            let mode = match protocol.as_str() {
                "oep" => {
                    let unit = address
                        .strip_prefix("oep://")
                        .and_then(|a| a.split('/').next())
                        .unwrap_or("");
                    if on_usb.iter().any(|u| u.eq_ignore_ascii_case(unit)) {
                        return None;
                    }
                    "oep"
                }
                "ch32rv-app" => "app",
                "ch32rv-isp" => "isp",
                "ch32rv-hid" => "hid",
                _ => return None,
            };
            // An OEP probe reached over the network says `network` (its IP is in the JSON).
            let topology = p["properties"]["topology"]
                .as_str()
                .unwrap_or("-")
                .to_owned();
            let model = match p["properties"]["tcp"].as_str() {
                Some(addr) if mode == "oep" => crate::oep::net_model(addr),
                _ => p["protocolLabel"].as_str().unwrap_or("-").to_owned(),
            };
            Some(Place {
                probe: (mode == "oep").then(|| address.clone()),
                label: p["label"].as_str().unwrap_or("-").to_owned(),
                model,
                properties: p["properties"].clone(),
                address,
                mode,
                topology,
            })
        })
        .collect();
    let kind = |m: &str| match m {
        "oep" => 0,
        "app" => 1,
        "isp" => 2,
        _ => 3,
    };
    rest.sort_by(|a, b| {
        (kind(a.mode), topology_key(&a.topology), &a.address).cmp(&(
            kind(b.mode),
            topology_key(&b.topology),
            &b.address,
        ))
    });
    places.extend(rest);

    let exe = std::env::current_exe().ok();
    let mut rows = Vec::new();
    let mut out = Vec::new();
    for p in &places {
        let wanted = match identify {
            Some(IdentifyScope::All) => p.probe.is_some(),
            Some(IdentifyScope::Oep) => p.mode == "oep",
            None => false,
        };
        let mut chip = vec!["-".to_owned(); 5];
        let mut target = serde_json::Value::Null;
        if wanted && let (Some(sel), Some(exe)) = (&p.probe, &exe) {
            match identify_at(exe, sel) {
                Ok(t) => {
                    let kib = |v: &serde_json::Value| {
                        v.as_u64()
                            .map_or_else(|| "-".to_owned(), |b| format!("{} KiB", b / 1024))
                    };
                    chip = vec![
                        t["sku"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| candidates(&t["sku_candidates"]))
                            .or_else(|| t["family"].as_str().map(str::to_owned))
                            .unwrap_or_else(|| "unknown".to_owned()),
                        t["chip_id"].as_str().unwrap_or("-").to_owned(),
                        t["uid"].as_str().unwrap_or("-").to_owned(),
                        kib(&t["flash_bytes"]),
                        kib(&t["sram_bytes"]),
                    ];
                    target = t;
                }
                Err(e) => {
                    // The table keeps it short; the whole message is in the JSON.
                    chip[0] = if e.starts_with("name the pins") {
                        "(no pins labelled)".to_owned()
                    } else if e.contains("did not answer the probe") {
                        "(no answer)".to_owned()
                    } else {
                        format!("({})", e.chars().take(40).collect::<String>())
                    };
                    target = serde_json::json!({ "error": e });
                }
            }
        }
        let mut row = vec![
            p.address.clone(),
            p.mode.to_owned(),
            p.topology.clone(),
            p.model.clone(),
        ];
        row.extend(chip);
        rows.push(row);
        out.push(serde_json::json!({
            "address": p.address,
            "mode": p.mode,
            "topology": p.topology,
            "model": p.model,
            "label": p.label,
            "properties": p.properties,
            "target": target,
        }));
    }
    link_apps(&mut rows, &mut out);
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({ "places": out }));
        crate::print_envelope(&env)
    } else {
        if rows.is_empty() {
            eprintln!(
                "no probe, application or bootloader found (run `ch32rv doctor` for diagnostics)"
            );
        } else {
            let head = [
                "ADDRESS", "MODE", "TOPOLOGY", "MODEL", "CHIP", "CHIP ID", "UID", "FLASH", "SRAM",
            ];
            print!("{}", crate::parse::table(&head, &rows));
            if identify.is_none() {
                eprintln!(
                    "(`--identify` reads the chip at each OEP port without halting it; `--identify all` also attaches through each WCH-Link, which halts its target and sets its clock. An ADDRESS is a `--probe` selector as it is)"
                );
            }
        }
        ExitCode::SUCCESS
    }
}

/// A CH32RV application names itself by its chip's UID (its USB serial, UNIID1 then UNIID2 as
/// `target.uid` prints them; ArduinoCore-CH32RV 0edef113), so a chip read at a debug place also
/// tells which application runs on it: the application's row gets that chip's columns and target,
/// and `runs_on` the debug place. `rows` and `out` are the table rows and JSON places, in step.
fn link_apps(rows: &mut [Vec<String>], out: &mut [serde_json::Value]) {
    for i in 0..out.len() {
        if out[i]["mode"] != "app" {
            continue;
        }
        let Some(serial) = out[i]["address"]
            .as_str()
            .and_then(|a| a.rsplit_once("://"))
            .map(|(_, s)| s.to_owned())
        else {
            continue;
        };
        let Some(j) = out.iter().position(|o| {
            o["target"]["uid"]
                .as_str()
                .is_some_and(|u| u.eq_ignore_ascii_case(&serial))
        }) else {
            continue;
        };
        let chip = rows[j][4..].to_vec();
        rows[i].splice(4.., chip);
        out[i]["target"] = out[j]["target"].clone();
        out[i]["runs_on"] = out[j]["address"].clone();
    }
}

/// SKUs that share one chip id, written short: `CH32V006K8U6/U7` (the common prefix once).
fn candidates(v: &serde_json::Value) -> Option<String> {
    let names: Vec<&str> = v.as_array()?.iter().filter_map(|n| n.as_str()).collect();
    let first = *names.first()?;
    if names.len() == 1 {
        return Some(first.to_owned());
    }
    let common = names.iter().fold(first.len(), |n, s| {
        first
            .bytes()
            .zip(s.bytes())
            .take(n)
            .take_while(|(a, b)| a == b)
            .count()
    });
    // Keep the part number whole: cut back to where the package code starts (after the digits).
    let keep = first[..common]
        .rfind(|c: char| c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    let rest: Vec<&str> = names[1..].iter().map(|n| &n[keep..]).collect();
    Some(format!("{first}/{}", rest.join("/")))
}

/// The target block `target info --json` answers at `selector`, run in a child process (bounded
/// to 60 s), with `sram_bytes` from wherever the path puts it.
fn identify_at(exe: &std::path::Path, selector: &str) -> Result<serde_json::Value, String> {
    use std::io::Read;
    let mut child = std::process::Command::new(exe)
        .args([
            "--json",
            "--non-interactive",
            "--probe",
            selector,
            "target",
            "info",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer within 60 s".to_owned());
            }
        }
    }
    let mut text = String::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut text);
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| "no answer".to_owned())?;
    if v["ok"] != serde_json::Value::Bool(true) {
        return Err(v["error"]["msg"].as_str().unwrap_or("failed").to_owned());
    }
    // The WCH-Link path fills the envelope's `target` and `result.sram_bytes`; the OEP path
    // `result.target` (with `sram_bytes`).
    let mut t = if v["target"].is_object() {
        v["target"].clone()
    } else {
        v["result"]["target"].clone()
    };
    if let Some(m) = t.as_object_mut() {
        m.insert(
            "sku_candidates".to_owned(),
            v["result"]["sku_candidates"].clone(),
        );
    }
    if t["sram_bytes"].is_null() {
        let sram = if v["result"]["sram_bytes"].is_null() {
            v["result"]["target"]["sram_bytes"].clone()
        } else {
            v["result"]["sram_bytes"].clone()
        };
        if let Some(m) = t.as_object_mut() {
            m.insert("sram_bytes".to_owned(), sram);
        }
    }
    Ok(t)
}

#[cfg(test)]
mod ram_tests {
    #![allow(clippy::unwrap_used)]
    use super::check_ram;

    /// A section-table-only ELF32 LE: (name, sh_type, addr, size), each with SHF_ALLOC.
    fn elf(sections: &[(&str, u32, u32, u32)]) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut names = Vec::new();
        for (n, ..) in sections {
            names.push(strtab.len() as u32);
            strtab.extend_from_slice(n.as_bytes());
            strtab.push(0);
        }
        let strtab_name = strtab.len() as u32;
        strtab.extend_from_slice(b".shstrtab\0");
        let mut b = vec![0u8; 52];
        b[..6].copy_from_slice(b"\x7fELF\x01\x01");
        let strtab_off = b.len() as u32;
        b.extend_from_slice(&strtab);
        let shoff = b.len() as u32;
        let mut sh = |v: [u32; 10]| v.iter().for_each(|x| b.extend_from_slice(&x.to_le_bytes()));
        sh([0; 10]);
        for (i, (_, ty, addr, size)) in sections.iter().enumerate() {
            sh([names[i], *ty, 2, *addr, 0, *size, 0, 0, 4, 0]);
        }
        sh([
            strtab_name,
            3,
            0,
            0,
            strtab_off,
            strtab.len() as u32,
            0,
            0,
            1,
            0,
        ]);
        let n = sections.len() as u16 + 2;
        b[0x20..0x24].copy_from_slice(&shoff.to_le_bytes());
        b[0x2e..0x30].copy_from_slice(&40u16.to_le_bytes());
        b[0x30..0x32].copy_from_slice(&n.to_le_bytes());
        b[0x32..0x34].copy_from_slice(&(n - 1).to_le_bytes());
        b
    }

    /// ArduinoCore-CH32RV's layout: .data / .bss low, the NOLOAD .stack ending at the top of RAM.
    fn sketch(ram: u32) -> Vec<u8> {
        elf(&[
            (".data", 1, 0x2000_0330, 0x48),
            (".bss", 8, 0x2000_0378, 0xdc),
            (".stack", 8, 0x2000_0000 + ram - 0x200, 0x200),
        ])
    }

    #[test]
    fn an_image_linked_for_more_ram_than_the_chip_has_is_stopped() {
        let db = ch32rv_target::Db::builtin();
        // Built for the 62K / 8K V006 parts, on a CH32V006F4U6 (4 KiB).
        let (m, _) = check_ram(&db, 0x0064_0600, None, &sketch(8 * 1024)).unwrap_err();
        assert!(
            m.contains("8 KiB") && m.contains("CH32V006F4U6") && m.contains("4 KiB"),
            "{m}"
        );
        assert!(m.contains(".stack ends at 0x20002000"), "{m}");
        // The same image on a CH32V006F8U6 (8 KiB; its id is shared with F8U7): fine.
        assert!(check_ram(&db, 0x0062_0600, None, &sketch(8 * 1024)).is_ok());
        // A V003 image (2 KiB) on a V003: fine; a V006 image on a V003: stopped.
        assert!(check_ram(&db, 0x0030_0500, None, &sketch(2 * 1024)).is_ok());
        assert!(check_ram(&db, 0x0030_0500, None, &sketch(8 * 1024)).is_err());
    }

    #[test]
    fn only_when_certain() {
        let db = ch32rv_target::Db::builtin();
        // A RAM split by option byte: up to its largest choice (V307VC: 192 KiB).
        assert!(check_ram(&db, 0x3070_0508, None, &sketch(128 * 1024)).is_ok());
        assert!(check_ram(&db, 0x3070_0508, None, &sketch(192 * 1024)).is_ok());
        assert!(check_ram(&db, 0x3070_0508, None, &sketch(256 * 1024)).is_err());
        // A family the DB does not describe the RAM of (V317), and an unknown chip: not checked.
        assert!(check_ram(&db, 0x3170_b508, None, &sketch(256 * 1024)).is_ok());
        assert!(check_ram(&db, 0x1234_5678, None, &sketch(256 * 1024)).is_ok());
        // No RAM section (or not an ELF at all): nothing to check.
        assert!(check_ram(&db, 0x0064_0600, None, &[0u8; 64]).is_ok());
        assert!(check_ram(&db, 0x0064_0600, None, &elf(&[(".text", 1, 0, 0x100)])).is_ok());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    /// A debug module in a reset loop: halted only while haltreq has never been lowered.
    #[derive(Default)]
    struct Looping {
        held: bool,
    }

    impl ch32rv_dmi::DtmAccess for Looping {
        fn hart_count(&self) -> Option<u32> {
            Some(2)
        }
        fn dmi_read(&mut self, addr: u8) -> Result<u32, ch32rv_dmi::DmiError> {
            Ok(match addr {
                0x11 if self.held => 0x0040_0382,
                0x11 => 0x004c_0c82,
                0x16 if !self.held => 0x0800_0402,
                0x16 => 0x0800_0002,
                _ => 0,
            })
        }
        fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ch32rv_dmi::DmiError> {
            if addr == 0x10 {
                self.held = value & 0x8000_0000 != 0;
            }
            Ok(())
        }
        fn dmi_nop(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
            Ok(())
        }
    }

    #[test]
    fn a_held_halt_survives_register_access() {
        let pc = ch32rv_dmi::RegName::Csr(0x7b1);
        let mut d = Looping { held: true };
        assert!(
            ch32rv_dmi::DebugModule::new(&mut d).read_reg(pc).is_err(),
            "the usual access lowers the request"
        );
        let mut held = super::HeldHalt::reset(&mut d).unwrap();
        let mut dm = ch32rv_dmi::DebugModule::new(&mut held);
        dm.read_reg(pc).unwrap();
        dm.halt().unwrap();
        dm.read_reg(pc).unwrap();
    }

    use super::{
        BLANKET_FACTORY, WatchdogFreeze, option_base, option_bytes_plausible,
        option_method_warning, parse_hex16, reset_flags_register, reset_user_byte, unprotect_image,
        watchdog_freeze, writable_flash,
    };

    #[test]
    fn writable_flash_on_parts_that_share_an_id() {
        // CH32V006K8 / CH32V103R8 share their chip ID with other parts: no single SKU, and no
        // code_flash_total row. The shared geometry, or the --chip part, still bounds a write
        // (over OEP it went past the end: V103 wrote its mirror of page 0).
        let db = ch32rv_target::Db::builtin();
        for (id, sku, bytes) in [
            (0x0060_0600, "CH32V006K8U6", 63_488),
            (0x2500_410f, "CH32V103R8T6", 65_536),
        ] {
            let geometry = db.resolve_by_chip_id(id).geometry().map(|(f, _)| f);
            assert_eq!(
                writable_flash(&db, id, None, geometry),
                Some(bytes),
                "{sku}"
            );
            assert_eq!(
                writable_flash(&db, id, Some(sku), None),
                Some(bytes),
                "{sku}"
            );
        }
    }

    #[test]
    fn watchdog_freeze_per_family() {
        // EVT *_dbgmcu.c / .h: CSR 0x7C0 with IWDG_STOP / WWDG_STOP at bits 0 / 1 on V003 and
        // 8 / 9 elsewhere; V103 DBGMCU CFGR0; M030 DBGMCU CR2 (WWDG only).
        assert_eq!(watchdog_freeze("CH32V003"), Some(WatchdogFreeze::Csr(0x3)));
        assert_eq!(
            watchdog_freeze("CH32V00x"),
            Some(WatchdogFreeze::Csr(0x300))
        );
        assert_eq!(
            watchdog_freeze("CH32V20x"),
            Some(WatchdogFreeze::Csr(0x300))
        );
        assert_eq!(
            watchdog_freeze("CH32H417"),
            Some(WatchdogFreeze::Csr(0x300))
        );
        assert_eq!(
            watchdog_freeze("CH32V103"),
            Some(WatchdogFreeze::Mmio(0xE000_D000, 0x3))
        );
        assert_eq!(
            watchdog_freeze("CH32M030"),
            Some(WatchdogFreeze::Mmio(0xE000_D004, 0x2))
        );
        assert_eq!(watchdog_freeze("CH641"), None);
    }

    #[test]
    fn reset_flags_register_per_family() {
        // EVT headers: RCC at 0x4002_1000 everywhere; H417 has PLLCFGR before INTR.
        assert_eq!(reset_flags_register("CH32V003"), Some(0x4002_1024));
        assert_eq!(reset_flags_register("CH32V30x"), Some(0x4002_1024));
        assert_eq!(reset_flags_register("CH32X315"), Some(0x4002_1024));
        assert_eq!(reset_flags_register("CH32H417"), Some(0x4002_1028));
        assert_eq!(reset_flags_register("ch32h41x"), Some(0x4002_1028));
        assert_eq!(reset_flags_register("CH57x"), None);
    }

    #[test]
    fn an_application_gets_the_chip_whose_uid_it_carries() {
        let chip = |c: &str| vec![c.to_owned(); 5];
        let head =
            |a: &str, m: &str| vec![a.to_owned(), m.to_owned(), "-".to_owned(), "-".to_owned()];
        let mut rows: Vec<Vec<String>> = [
            ("wchlink://FB868F068059", "riscv", "CH32X035F8U6"),
            ("ch32rv-app://C016ABCD283FBC5C", "app", "-"),
            ("ch32rv-app://B6C99C7F640EB63C", "app", "-"),
        ]
        .iter()
        .map(|(a, m, c)| [head(a, m), chip(c)].concat())
        .collect();
        let mut out = vec![
            serde_json::json!({"address": "wchlink://FB868F068059", "mode": "riscv",
                "target": {"uid": "c016abcd283fbc5c"}}),
            serde_json::json!({"address": "ch32rv-app://C016ABCD283FBC5C", "mode": "app",
                "target": null}),
            serde_json::json!({"address": "ch32rv-app://B6C99C7F640EB63C", "mode": "app",
                "target": null}),
        ];
        super::link_apps(&mut rows, &mut out);
        assert_eq!(rows[1][4], "CH32X035F8U6");
        assert_eq!(out[1]["runs_on"], "wchlink://FB868F068059");
        assert_eq!(out[1]["target"]["uid"], "c016abcd283fbc5c");
        // No debug place read that UID (a word-swapped serial from an older core): left as it was.
        assert_eq!(rows[2][4], "-");
        assert!(out[2]["runs_on"].is_null());
    }

    #[test]
    fn flashed_to_names_the_part_and_a_family_chip() {
        use crate::cmd_target::{FlashedPart, flashed_part, flashed_to};
        let p = FlashedPart {
            sku: "CH32V203C8T6".to_owned(),
            flash_bytes: 64 * 1024,
            sram_bytes: 20 * 1024,
        };
        assert_eq!(
            flashed_to("CH32V20x", Some(&p), Some("CH32V20x")),
            "CH32V203C8T6 (64 KiB flash, 20 KiB SRAM; --chip CH32V20x)"
        );
        assert_eq!(
            flashed_to("CH32V20x", Some(&p), Some("ch32v203c8t6")),
            "CH32V203C8T6 (64 KiB flash, 20 KiB SRAM)"
        );
        assert_eq!(
            flashed_to("CH32V20x", Some(&p), None),
            "CH32V203C8T6 (64 KiB flash, 20 KiB SRAM)"
        );
        assert_eq!(flashed_to("CH32V20x", None, Some("CH32V20x")), "CH32V20x");
        let db = ch32rv_target::Db::builtin();
        assert_eq!(
            flashed_part(&db, 0x2031_0500, Some("CH32V20x")),
            Some(p.clone())
        );
        assert_eq!(flashed_part(&db, 0x2099_0500, None), None);
    }

    #[test]
    fn sku_candidates_written_short() {
        let v = serde_json::json!(["CH32V006K8U6", "CH32V006K8U7"]);
        assert_eq!(super::candidates(&v).as_deref(), Some("CH32V006K8U6/U7"));
        let one = serde_json::json!(["CH32V003F4P6"]);
        assert_eq!(super::candidates(&one).as_deref(), Some("CH32V003F4P6"));
        assert_eq!(super::candidates(&serde_json::json!([])), None);
        assert_eq!(super::candidates(&serde_json::Value::Null), None);
    }

    /// en: Clearing read protection must not disturb the family-specific USER bits. These are the
    /// bytes actually read off the bench (2026-09-06):
    /// CH32V20x ships `USER=0x3f` and CH32V003 `0xf7`, so a blanket 0xff would repartition SRAM
    /// (`RAM_CODE_MOD`) and change the NRST pin function (`RST_MODE`).
    /// ja: 保護解除で family 固有の USER bit を壊さないこと(実測値で固定)。
    #[test]
    fn unprotect_keeps_everything_but_rdpr() {
        // CH32V203C8T6 as shipped.
        let v20x = [
            0xa5, 0x5a, 0x3f, 0xc0, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00,
            0xff, 0x00,
        ];
        let out = unprotect_image(&v20x);
        assert_eq!(out[0], 0xA5, "RDPR cleared");
        assert_eq!(out[1], 0x5A, "RDPR complement");
        assert_eq!(
            out[2], 0x3f,
            "USER must survive (RAM_CODE_MOD = SRAM/flash split)"
        );
        assert_eq!(&out[4..], &v20x[4..], "Data/WRPR must survive");
        // A protected part reads back as something else; only RDPR changes either way.
        let protected = [
            0x00, 0xff, 0xf7, 0x08, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00,
            0xff, 0x00,
        ];
        let out = unprotect_image(&protected);
        assert_eq!((out[0], out[1]), (0xA5, 0x5A));
        assert_eq!(out[2], 0xf7, "CH32V003 RST_MODE must survive");
    }

    /// The plausibility gate decides whether the read-back bytes may be trusted. CH32V103 ships
    /// Data/WRPR complements as 0xff rather than the inverse, so those pairs must not be checked.
    #[test]
    fn plausibility_checks_rdpr_and_user_only() {
        let v103 = [
            0xa5, 0x5a, 0xff, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        assert!(
            option_bytes_plausible(&v103),
            "CH32V103 as shipped is valid"
        );
        let garbage = [0u8; 16];
        assert!(!option_bytes_plausible(&garbage));
        let half = [
            0xa5, 0x5a, 0xff, 0xff, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00,
            0xff, 0x00,
        ];
        assert!(!option_bytes_plausible(&half), "USER/complement disagree");
        assert!(option_bytes_plausible(&BLANKET_FACTORY));
    }

    /// `option reset` restores the bits the DB documents and keeps the ones it cannot know. On the
    /// bench parts every documented bit already sits at its reset value, so the USER byte must come
    /// back unchanged - a reset that "fixes" 0x3f into 0xff would be the bug this guards.
    #[test]
    fn reset_restores_known_bits_and_keeps_the_rest() {
        assert_eq!(reset_user_byte("CH32V20x", 0x3f), 0x3f);
        assert_eq!(reset_user_byte("CH32V307", 0xbf), 0xbf);
        assert_eq!(reset_user_byte("CH32V003", 0xf7), 0xf7);
        assert_eq!(reset_user_byte("CH32L103", 0xff), 0xff);
        // A cleared IWDGSW (bit0, reset value 1) is restored; the undocumented high bits are not.
        assert_eq!(reset_user_byte("CH32V20x", 0x3e), 0x3f);
        // An unknown family has no documented bits, so nothing is touched.
        assert_eq!(reset_user_byte("CH32V999", 0x12), 0x12);
    }

    /// en: The option-byte block is not at one universal address, and the writer must take it from
    /// the DB. CH32M030 is the counter-example that makes a hard-coded `0x1FFF_F800` wrong.
    /// ja: option byte の番地は共通ではない(M030 が反例)。DB から引けていることを固定する。
    #[test]
    fn option_base_comes_from_the_db_and_m030_differs() {
        assert_eq!(option_base("CH32V103").unwrap(), 0x1FFF_F800);
        assert_eq!(option_base("CH32L103").unwrap(), 0x1FFF_F800);
        assert_eq!(option_base("CH32V307").unwrap(), 0x1FFF_F800);
        assert_eq!(
            option_base("CH32M030").unwrap(),
            0x1FFF_F300,
            "CH32M030 keeps its option bytes at 0x1FFF_F300"
        );
    }

    /// A family the DB does not carry must fail closed rather than fall back to a guessed address.
    #[test]
    fn option_base_fails_closed_for_an_unknown_family() {
        assert!(option_base("CH32V999").is_err());
        assert!(option_base("unknown (family byte 0x4e)").is_err());
    }

    /// The DB classifies CH32L103's option programming as the fast-page procedure, but the
    /// half-word path is verified on that silicon here - so it must not warn, while an untested
    /// fast-page family must.
    #[test]
    fn option_method_warning_only_for_untested_fast_page_families() {
        assert!(option_method_warning("CH32L103").is_none());
        assert!(option_method_warning("CH32V103").is_none()); // classified obpg
        assert!(option_method_warning("CH32M030").is_some());
    }

    #[test]
    fn parses_16_contiguous_bytes() {
        let b = parse_hex16("a55aff00ff00ff00ff00ff00ff00ff00").unwrap();
        assert_eq!(b[0], 0xA5);
        assert_eq!(b[1], 0x5A);
        assert_eq!(b[15], 0x00);
    }

    #[test]
    fn accepts_separators() {
        let a = parse_hex16("a5:5a:ff:00:ff:00:ff:00:ff:00:ff:00:ff:00:ff:00").unwrap();
        let b = parse_hex16("a5 5a ff 00 ff 00 ff 00 ff 00 ff 00 ff 00 ff 00").unwrap();
        assert_eq!(a, b);
        assert_eq!(a[0], 0xA5);
    }

    #[test]
    fn rejects_wrong_length() {
        assert!(parse_hex16("abcd").is_err());
        assert!(parse_hex16("a55aff00ff00ff00ff00ff00ff00ff0000").is_err()); // 17 bytes
    }

    #[test]
    fn rejects_non_hex() {
        assert!(parse_hex16("zz5aff00ff00ff00ff00ff00ff00ff00").is_err());
    }
}
