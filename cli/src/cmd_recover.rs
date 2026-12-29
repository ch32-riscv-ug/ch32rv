//! en: `recover` without a method (diagnose) and `recover --method auto` (diagnose, then apply the
//! recommendation). The diagnosis writes nothing: it attaches (falling back to low speed), reads the
//! option bytes twice, and classifies what keeps the target from a normal flash. The fixed methods
//! (`power-off` / `nrst` / `unprotect` / `unbrick`) live in `cmd_flash`.
//! ja: method 無しの `recover`(診断)と `recover --method auto`(診断→推奨を適用)。診断は何も
//! 書かない。attach(low speed へ fallback)→ option bytes を 2 回読む→ 通常 flash を妨げている
//! 要因を分類する。固定 method の実体は `cmd_flash` 側。

use std::process::ExitCode;
use std::time::Duration;

use ch32rv_contract::policy::RecoverMethod;
use ch32rv_contract::{ErrorKind, ResultEnvelope, Warning};
use ch32rv_wchlink::Variant;

use crate::args::Cli;
use crate::cmd_probe::{confirm_destructive, fail, mode_str, select_entry};
use crate::parse;
use crate::session::{Session, SessionError};

const CMD: &str = "recover";

/// What the diagnosis found, most specific first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// Attached, option bytes sane and at their documented defaults: nothing to recover.
    Healthy,
    /// RDPR is not 0xA5: flash is read-protected (clearing it mass-erases).
    ReadProtected,
    /// USER bits the DB documents differ from their reset values (e.g. a watchdog forced on).
    OptionNonstandard,
    /// The option bytes read back inconsistent or implausible (complements do not match).
    OptionUnreadable,
    /// Nothing answered on the debug pins, at any speed.
    Unreachable,
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::ReadProtected => "read-protected",
            Self::OptionNonstandard => "option-nonstandard",
            Self::OptionUnreadable => "option-unreadable",
            Self::Unreachable => "unreachable",
        }
    }
}

/// The recommended next step for a [`State`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    None,
    Unprotect,
    OptionReset,
    PowerOff,
    /// Nothing ch32rv can do from here (e.g. unreachable behind a probe that cannot switch power).
    Manual,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Unprotect => "unprotect",
            Self::OptionReset => "option-reset",
            Self::PowerOff => "power-off",
            Self::Manual => "manual",
        }
    }
}

/// en: Classify option bytes read twice. Pure, so the decision table is unit-tested without a
/// target. ja: 2 回読んだ option bytes を分類する純関数(target 無しで判定表を試験できる)。
pub(crate) fn classify(db_family: &str, first: &[u8; 16], second: &[u8; 16]) -> State {
    if first != second {
        return State::OptionUnreadable;
    }
    // RDPR first: a protected part may not hand the rest back, so its complement pairs are not
    // evidence of anything.
    if first[0] != 0xA5 {
        return State::ReadProtected;
    }
    // USER and its complement both 0xff: erased (what a mass erase leaves, e.g. after clearing
    // read protection on a CH32X035), not unreadable - its documented defaults are written back.
    if first[2] == 0xFF && first[3] == 0xFF {
        return State::OptionNonstandard;
    }
    if !crate::cmd_target::option_bytes_plausible(first) {
        return State::OptionUnreadable;
    }
    if crate::cmd_target::reset_user_byte(db_family, first[2]) != first[2] {
        return State::OptionNonstandard;
    }
    State::Healthy
}

/// en: The state from two reads of the option bytes, and what to add to its notes: why a read
/// failed, or in what way the bytes are not to be trusted. A read that failed says nothing about
/// the bytes, so it does not recommend a write that erases the chip.
/// ja: 2 回の読みから状態と注記を決める。読めなかったときは中身について何も言えないので、全消去を伴う
/// 書き込みは勧めない。
fn judge(
    db_family: &str,
    reads: &Result<[[u8; 16]; 2], String>,
    power_capable: bool,
) -> (State, Action, Vec<String>) {
    let r = match reads {
        Ok(r) => r,
        Err(e) => {
            return (
                State::OptionUnreadable,
                Action::Manual,
                vec![format!("reading the option bytes failed: {e}")],
            );
        }
    };
    let state = classify(db_family, &r[0], &r[1]);
    let mut notes = user_notes(db_family, state, r[0][2]);
    if state == State::OptionUnreadable {
        notes.push(if r[0] != r[1] {
            format!(
                "two reads of the option bytes differ: {} and {}",
                crate::cmd_target::hex(&r[0]),
                crate::cmd_target::hex(&r[1])
            )
        } else {
            "an option byte and its complement do not match".to_owned()
        });
    }
    (state, recommend(state, power_capable), notes)
}

/// Read the option bytes twice with `read`.
fn read_twice<E: std::fmt::Display>(
    mut read: impl FnMut() -> Result<Vec<u8>, E>,
) -> Result<[[u8; 16]; 2], String> {
    let mut one = || -> Result<[u8; 16], String> {
        let v = read().map_err(|e| e.to_string())?;
        v.as_slice()
            .try_into()
            .map_err(|_| format!("{} bytes came back, not 16", v.len()))
    };
    Ok([one()?, one()?])
}

/// en: What to say of the USER byte: the documented fields away from their reset values, and the
/// bits that read 0 where the DB knows no reset value (reserved ones, `RAM_CODE_MOD`). Those are
/// not judged, only told: an erased byte reads 1, so on a part that has just lost its settings -
/// a CH32V407 that ran an image for a CH32V203, which rewrites the option bytes when bits 7:6 are
/// not what it wants (2026-12-23) - they are what gives it away.
/// ja: USER についての注記。復位値と違う field と、DB に復位値の無い bit(Reserved、`RAM_CODE_MOD`)で
/// 0 のもの。後者は判定せずに伝えるだけ(消した byte は 1。別のチップ向けの像が書き換えた跡が分かる)。
fn user_notes(db_family: &str, state: State, user: u8) -> Vec<String> {
    let mut notes = Vec::new();
    // A protected part may not hand its option bytes back.
    if !matches!(state, State::Healthy | State::OptionNonstandard) {
        return notes;
    }
    let fields = ch32rv_target::option_user_fields(db_family);
    let want = crate::cmd_target::reset_user_byte(db_family, user);
    if state == State::OptionNonstandard {
        let away: Vec<&str> = fields
            .iter()
            .filter(|f| (user ^ want) & f.mask() != 0)
            .map(|f| f.field.as_str())
            .collect();
        notes.push(format!(
            "USER 0x{user:02x}, documented defaults give 0x{want:02x} (fields: {})",
            away.join(", ")
        ));
    }
    let known = fields.iter().fold(0u8, |m, f| m | f.mask());
    let zero: Vec<String> = (0..8u8)
        .rev()
        .filter(|b| (known | user) & (1 << b) == 0)
        .map(|b| b.to_string())
        .collect();
    if !zero.is_empty() {
        notes.push(format!(
            "USER 0x{user:02x}: bit {} is 0, and the device DB has no reset value to check it against (an erased option byte reads 1); compare it with another part of the kind if this one misbehaves",
            zero.join(", ")
        ));
    }
    notes
}

fn recommend(state: State, power_capable: bool) -> Action {
    match state {
        State::Healthy => Action::None,
        State::ReadProtected | State::OptionUnreadable => Action::Unprotect,
        State::OptionNonstandard => Action::OptionReset,
        State::Unreachable if power_capable => Action::PowerOff,
        State::Unreachable => Action::Manual,
    }
}

struct Diagnosis {
    state: State,
    action: Action,
    probe: String,
    /// The speed class the target answered at (`None` when it never did).
    speed: Option<&'static str>,
    family: Option<String>,
    db_family: Option<String>,
    chip_id: Option<u32>,
    option_bytes: Option<[u8; 16]>,
    notes: Vec<String>,
    warnings: Vec<Warning>,
}

fn try_attach(
    cli: &Cli,
    entry: &crate::cmd_probe::Entry,
    spec: &str,
    warnings: &mut Vec<Warning>,
) -> Result<Session, SessionError> {
    let (speed, w) = parse::speed(spec).map_err(SessionError::Attach)?;
    warnings.extend(w);
    Session::attach(
        entry,
        speed,
        Duration::from_millis(cli.timeout.map(|s| s * 1000).unwrap_or(3000)),
        Duration::from_secs(cli.lock_timeout),
        cli.chip.as_deref(),
        cli.db.as_deref(),
        warnings,
    )
}

/// en: A CH32H417 starts from its BOOT area (the factory bootloader) at power-on, and goes on to
/// the program from there; with that area erased it runs only after a reset through a probe. One of
/// our CH32H417 was found so (what erased it is not known). Not every one does: a CH32H417WEU6 (the
/// WeAct Logic Analyzer V2's) starts from the user area at power-on, and FLASH_STATR.BOOT_AVA tells.
/// ja: H417 は電源投入時に BOOT 領域から起動する。そこが空だと、probe からの reset の後にしか動かない。
/// 直接 user 領域から起動する石もあり(WeAct LA V2 の WEU6)、BOOT_AVA で分かる。
fn erased_boot_area<E>(
    db_family: &str,
    mut read: impl FnMut(u32) -> Result<Vec<u8>, E>,
) -> Option<Warning> {
    const BOOT: u32 = 0x1FFF_0000;
    const FLASH_STATR: u32 = 0x4002_200C;
    const BOOT_AVA_HI: u8 = 1 << 4; // bit 12
    if db_family != "CH32H417" {
        return None;
    }
    if read(FLASH_STATR).ok()?.get(1)? & BOOT_AVA_HI == 0 {
        return None;
    }
    let head = read(BOOT).ok()?;
    (!head.is_empty() && ch32rv_flash::erase_plan::all_erased(&head, Some(0xe339_e339))).then(|| {
        Warning {
            code: "boot-area-empty".to_owned(),
            msg: format!(
                "the factory bootloader at 0x{BOOT:08x} is erased: this chip starts there at power-on, so its program runs only after a reset through a probe (`ch32rv reset`). Write a copy from another CH32H417 back: `ch32rv read --range 0x{BOOT:08x}+0x2c00 -o boot.bin` there, `ch32rv flash boot.bin --at 0x{BOOT:08x}` here"
            ),
        }
    })
}

/// en: The diagnosis through an OEP probe: attach (halted), read the option bytes twice through
/// the Debug Module, classify them, and leave the hart running. The probe has no power switch, so
/// an unreachable target is the attach's own error (it names what did not answer).
/// ja: OEP の probe での診断。止めて attach し、option bytes を 2 回読んで分類し、走らせて戻す。
fn diagnose_oep(cli: &Cli) -> Result<Diagnosis, ExitCode> {
    let mut out = None;
    let code = crate::cmd_target::on_target(cli, CMD, |t, family, db_family| {
        let base = match crate::cmd_target::option_base(db_family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None),
        };
        // Core 1 reads for core 0 where that fails (CH32H417), as in `target option get`.
        let halted = t.halt();
        let reads = match halted {
            Ok(()) => read_twice(|| t.read_mem(base, 16)),
            Err(e) => Err(format!("the target did not halt: {e}")),
        };
        let boot = erased_boot_area(db_family, |at| t.read_mem(at, 16));
        // Leave the target running as it was found: the diagnosis only looks.
        let _ = t.resume();
        let (state, action, notes) = judge(db_family, &reads, false);
        out = Some(Diagnosis {
            state,
            action,
            probe: "OEP".to_owned(),
            speed: Some("high"),
            family: Some(family.to_owned()),
            db_family: Some(db_family.to_owned()),
            chip_id: t.chip_id(),
            option_bytes: reads.ok().map(|r| r[0]),
            notes,
            warnings: boot.into_iter().collect(),
        });
        ExitCode::SUCCESS
    });
    out.ok_or(code)
}

fn diagnose(cli: &Cli) -> Result<Diagnosis, ExitCode> {
    if crate::oep::addr(cli, CMD)?.is_some() {
        return diagnose_oep(cli);
    }
    let entry = select_entry(cli, CMD)?;
    if entry.mode != ch32rv_contract::ProbeMode::Riscv {
        return Err(fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "the probe is in {} mode; recovering a target needs RISC-V mode",
                mode_str(entry.mode)
            ),
            crate::cmd_probe::riscv_mode_hint(entry.mode),
        ));
    }
    let mut warnings = Vec::new();
    let mut notes = Vec::new();

    // en: Identify the probe before any attach: whether power-off is on the table depends on it,
    // and asking afterwards means reopening a device the failed attach has only just released.
    // ja: attach より前に probe を特定する(power-off の可否がこれで決まる)。失敗した attach の
    // 直後に開き直すと、解放直後の device を開くことになる。
    let mut probe_errors = 0u32;
    let (probe, power_capable) = match crate::session::open_with_retry(&entry).and_then(|mut l| {
        // A LinkE has been seen answering GetProbeInfo with an error (`81 55 01 02`) while its
        // target "stopped answering" - and a replug of the probe brought the target back with
        // its option bytes untouched (CH32X035, 2026-09-25). So ask more than once, and remember
        // that it failed: it points at the probe, not the target.
        let mut last = l.probe_info();
        for _ in 0..2 {
            if last.is_ok() {
                break;
            }
            probe_errors += 1;
            std::thread::sleep(Duration::from_millis(100));
            last = l.probe_info();
        }
        last
    }) {
        Ok(i) => (
            i.variant.name(),
            matches!(i.variant, Variant::LinkE | Variant::LinkW),
        ),
        Err(e) => {
            notes.push(format!("could not identify the probe: {e}"));
            ("unknown".to_owned(), false)
        }
    };

    // en: The requested speed first, then low: a target running at a slow or odd clock, or with a
    // long cable, can answer at low speed when it does not at high. Only "no target" falls back;
    // `--chip` conflicts and lock timeouts are real answers and are rendered as such.
    // ja: 指定 speed → low の順。遅い/変なクロックや長い配線の target は low なら応答することが
    // ある。fallback するのは「応答なし」だけで、`--chip` 矛盾や lock timeout はそのまま返す。
    let requested = cli.speed.as_str();
    let mut tries: Vec<&'static str> = Vec::new();
    let mut session = None;
    for spec in [Some(requested), (requested != "low").then_some("low")]
        .into_iter()
        .flatten()
    {
        match try_attach(cli, &entry, spec, &mut warnings) {
            Ok(s) => {
                let label: &'static str = if spec == "low" { "low" } else { "requested" };
                tries.push(label);
                session = Some((s, label));
                break;
            }
            Err(SessionError::NoTarget | SessionError::Attach(_)) => {
                tries.push(if spec == "low" { "low" } else { "requested" });
            }
            Err(e) => return Err(crate::cmd_probe::session_error(cli, CMD, e)),
        }
    }

    let Some((mut session, label)) = session else {
        // Nothing answered. Whether power-off is on the table depends on the probe. Before any
        // erase, rule out the cheap causes: a target that "died" has come back from a probe replug
        // alone, option bytes and flash intact.
        if probe_errors > 0 {
            notes.push(format!(
                "the probe itself answered with an error ({probe_errors}x on GetProbeInfo): unplug and replug the probe before anything else - the target may be fine"
            ));
        }
        notes.push(
            "check first that the target is powered and SWDIO/SWCLK (or SWIO) and GND are wired, and try unplugging and replugging the probe: those are the common causes, and power-off erases the flash"
                .to_owned(),
        );
        // en: A known way to get here without any brick: a CH32X035 whose firmware runs with HPRE
        // bit 3 set (CFGR0 bit 7: HCLK /2, /4, ...) stops when a WCH-LinkE attaches - the attach
        // itself succeeds, its ESIG reads come back 0, and every later attach finds no target.
        // The option bytes are untouched (wch-protocols pc-to-link §11). It cannot be seen before attaching.
        // ja: brick でなくここに来る既知の経路: HPRE の bit 3(CFGR0 bit 7)を立てて走る X035 は
        // LinkE の attach で止まる(pc-to-link §11)。option bytes は変わらない。attach 前には判定できない。
        let x035 = cli
            .chip
            .as_deref()
            .is_none_or(|c| crate::cmd_flash::family_byte_from_name(c) == Some(0x0d));
        if x035 {
            notes.push(
                "a CH32X035 whose firmware divides HCLK with HPRE bit 3 set (CFGR0 bit 7: /2, /4, ...) stops when a WCH-LinkE attaches, option bytes untouched; power-off recovers it (ch32rv repeats it until the probe confirms)"
                    .to_owned(),
            );
        }
        // en: No "retry with --connect-under-reset": the flag is not implemented. And there is no
        // erase-free route through a WCH-LinkE (fw 2.22): only the special erase keeps knocking on a
        // target that no longer answers until it gets a halt, `probe power 3v3 off` does not cut the
        // target's power (pc-to-link §7), and DmiOp does not reach a target without a successful AttachChip
        // (wch-protocols pc-to-link §7).
        // ja: --connect-under-reset は未実装なので勧めない。LinkE では消さずに直す経路も無い(pc-to-link §7)。
        notes.push(
            "if the probe's RST line is wired to the target's NRST, --method nrst erases through it; through a WCH-LinkE there is no way back that keeps the flash"
                .to_owned(),
        );
        // en: Firmware that sleeps or takes the debug pins only after a boot wait (a delay at the
        // top of setup, CH32RV_BOOT_HOLD_MS) is caught by retrying the attach through that wait.
        // ja: 起動待ちの後に眠る・ピンを取る firmware は、その待ちの間に attach を繰り返せば止まる。
        if cli.attach_wait.is_none() {
            notes.push(
                "firmware that sleeps or takes the debug pins after a boot wait: run with --attach-wait 10 and power-cycle the target or press its RESET while it waits; the hart is halted inside the wait, flash untouched"
                    .to_owned(),
            );
        }
        return Ok(Diagnosis {
            state: State::Unreachable,
            action: recommend(State::Unreachable, power_capable),
            probe,
            speed: None,
            family: None,
            db_family: None,
            chip_id: None,
            option_bytes: None,
            notes,
            warnings,
        });
    };
    let speed: &'static str = if label == "low" {
        "low"
    } else {
        speed_class(requested)
    };
    if label == "low" {
        notes.push(format!(
            "the target did not answer at --speed {requested}, only at low: pass --speed low to other commands"
        ));
    }

    let probe = session.probe_info.variant.name();
    let family = session.family();
    let db_family = crate::cmd_target::db_family_of(&mut session);
    let chip_id = session.attach.chip_id;
    let base = crate::cmd_target::option_base(&db_family)
        .map_err(|msg| fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None))?;
    let mut dm = session.dm();
    dm.halt().map_err(|e| {
        fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("halt failed: {e}"),
            None,
        )
    })?;
    let reads = read_twice(|| dm.read_mem(base, 16));
    warnings.extend(erased_boot_area(&db_family, |at| dm.read_mem(at, 16)));
    // Leave the target running as it was found: the diagnosis only looks.
    let _ = dm.resume();
    let (state, action, found) = judge(&db_family, &reads, true);
    notes.extend(found);
    Ok(Diagnosis {
        state,
        action,
        probe,
        speed: Some(speed),
        family: Some(family),
        db_family: Some(db_family),
        chip_id: Some(chip_id),
        option_bytes: reads.ok().map(|r| r[0]),
        notes,
        warnings,
    })
}

fn speed_class(spec: &str) -> &'static str {
    match parse::speed(spec) {
        Ok((ch32rv_wchlink::Speed::Low, _)) => "low",
        Ok((ch32rv_wchlink::Speed::Medium, _)) => "medium",
        _ => "high",
    }
}

/// The command line that applies `action` (what a person would type next).
fn command_for(cli: &Cli, d: &Diagnosis, action: Action) -> Option<String> {
    let speed = match d.speed {
        Some("low") => " --speed low",
        _ => "",
    };
    let chip = d
        .db_family
        .clone()
        .or_else(|| cli.chip.clone())
        .unwrap_or_else(|| "<family>".to_owned());
    Some(match action {
        Action::None | Action::Manual => return None,
        Action::Unprotect => format!("ch32rv recover --method unprotect{speed}"),
        Action::OptionReset => format!("ch32rv target option reset{speed}"),
        Action::PowerOff => format!("ch32rv recover --method power-off --chip {chip}"),
    })
}

/// The hedged caveats of a power-off recovery, shown whenever it is recommended or run.
// en: Hedged on purpose. Despite its name, a WCH-LinkE (fw 2.22) keeps 3V3 up through this erase
// and pulses RST (wch-protocols pc-to-link §7). With RST unwired the power never drops (pc-to-link §7): a healthy
// target is halted and erased at once, and one stopped by an attach answers `0x00` first and
// erases on a later attempt, after a reset whose source is not settled.
// ja: 意図的に「可能性」で書く。LinkE fw 2.22 はこの消去の間も 3V3 を切らず RST を pulse する(pc-to-link §7)。
// RST 未配線でも電源は落ちない(pc-to-link §7)。正常な target は 1 回で消え、attach で止まった target は
// 1 回目が `0x00` で、出どころ未確定の reset の後の回で消える。
const POWER_OFF_CAVEATS: [&str; 3] = [
    "despite its name, a WCH-LinkE (fw 2.22) was measured keeping its 3V3 output on during this erase and pulsing its RST line; wiring RST to the target's NRST may make it more reliable",
    "without NRST wired the power never drops: a healthy target is halted and erased at once, while a CH32X035 stopped by an attach answered 0x00 first and erased on a later attempt (ch32rv retries)",
    "confirm the result with `ch32rv read --blank-check` (or a normal attach) afterwards",
];

fn render(cli: &Cli, d: &Diagnosis) -> ExitCode {
    let cmd = command_for(cli, d, d.action);
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.warnings = d.warnings.clone();
        env.result = Some(serde_json::json!({
            "state": d.state.as_str(),
            "probe": d.probe,
            "speed": d.speed,
            "family": d.family,
            "db_family": d.db_family,
            "chip_id": d.chip_id.map(|c| format!("0x{c:08x}")),
            "option_bytes": d.option_bytes.map(|b| crate::cmd_target::hex(&b)),
            "recommendation": { "action": d.action.as_str(), "command": cmd },
            "notes": d.notes,
            "caveats": if d.action == Action::PowerOff { POWER_OFF_CAVEATS.to_vec() } else { Vec::new() },
        }));
        return crate::print_envelope(&env);
    }
    for w in &d.warnings {
        eprintln!("warning[{}]: {}", w.code, w.msg);
    }
    println!("probe:  {}", d.probe);
    match (&d.family, d.chip_id) {
        (Some(f), Some(id)) => println!(
            "target: {} (chip_id 0x{id:08x}), attached at {} speed",
            d.db_family.as_deref().unwrap_or(f),
            d.speed.unwrap_or("?")
        ),
        _ => println!(
            "target: no response on the debug pins (tried --speed {})",
            if cli.speed == "low" {
                "low".to_owned()
            } else {
                format!("{} and low", cli.speed)
            }
        ),
    }
    if let Some(b) = d.option_bytes {
        println!(
            "option: {} (RDPR 0x{:02x}, USER 0x{:02x})",
            crate::cmd_target::hex(&b),
            b[0],
            b[2]
        );
    }
    println!("state:  {}", d.state.as_str());
    for n in &d.notes {
        println!("note:   {n}");
    }
    match (d.action, cmd) {
        (Action::None, _) => println!(
            "nothing to recover: the target attaches, read protection is off, and the documented USER bits are at their reset values"
        ),
        (Action::Manual, _) => println!(
            "recommended: {}",
            if d.chip_id.is_some() {
                "the target attaches but its option bytes could not be read, so its state is not known: power-cycle it and run this again. If you know it is read-protected, `ch32rv recover --method unprotect` clears that and erases all flash"
            } else if d.probe == "unknown" {
                "the probe could not be identified; if it is a WCH-LinkE / LinkW, try `ch32rv recover --method power-off --chip <family>`, otherwise power-cycle the target by hand, or wire NRST and use --method nrst"
            } else {
                "this probe cannot switch the target's power; retry with --attach-wait 10 and power-cycle the target or press its RESET by hand while it waits, or wire NRST and use --method nrst"
            }
        ),
        (a, Some(c)) => {
            let auto_chip = if a == Action::PowerOff {
                " --chip <family>"
            } else {
                ""
            };
            println!("recommended: {c}   (or: ch32rv recover --method auto{auto_chip})");
            if a == Action::PowerOff {
                for c in POWER_OFF_CAVEATS {
                    println!("caution: {c}");
                }
            }
        }
        (_, None) => {}
    }
    ExitCode::SUCCESS
}

/// `recover` (no `--method`): diagnose and print the recommendation. Writes nothing.
pub fn diagnose_only(cli: &Cli) -> ExitCode {
    match diagnose(cli) {
        Ok(d) => render(cli, &d),
        Err(c) => c,
    }
}

/// `recover --method auto`: diagnose, then apply the recommended action (each action keeps its own
/// confirmation prompt; `--yes` skips them).
pub fn auto(cli: &Cli) -> ExitCode {
    let d = match diagnose(cli) {
        Ok(d) => d,
        Err(c) => return c,
    };
    if matches!(d.action, Action::None | Action::Manual) {
        return render(cli, &d);
    }
    if !cli.json {
        println!(
            "diagnosis: {}; applying {}",
            d.state.as_str(),
            d.action.as_str()
        );
    }
    let speed = d.speed.unwrap_or("low");
    match d.action {
        Action::Unprotect => {
            crate::cmd_probe::with_speed(speed, || crate::cmd_flash::recover_unprotect(cli))
        }
        Action::OptionReset => {
            crate::cmd_probe::with_speed(speed, || crate::cmd_target::option_reset(cli))
        }
        Action::PowerOff => {
            if cli.chip.is_none() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    "the target does not answer; a power-off recovery needs --chip <family> (it cannot be read from the target)",
                    Some("e.g. ch32rv recover --method auto --chip CH32X035"),
                );
            }
            if !cli.json {
                for c in POWER_OFF_CAVEATS {
                    eprintln!("caution: {c}");
                }
            }
            if let Err(why) = confirm_destructive(
                cli,
                "ERASE the target's code flash with the WCH special erase? If you have not yet replugged the probe and checked the wiring, answer no and do that first.",
            ) {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    why,
                    Some("pass --yes to confirm"),
                );
            }
            crate::cmd_flash::recover_special_erase(cli, RecoverMethod::PowerOff)
        }
        Action::None | Action::Manual => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTHY: [u8; 16] = [
        0xA5, 0x5A, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF,
        0x00,
    ];

    #[test]
    fn an_erased_h417_boot_area_is_told() {
        let told = |family: &str, statr: u32, head: &[u8]| {
            erased_boot_area(family, |at| {
                Ok::<_, ()>(match at {
                    0x4002_200C => statr.to_le_bytes().to_vec(),
                    _ => head.to_vec(),
                })
            })
            .map(|w| w.code)
        };
        let erased = [0x39, 0xe3].repeat(8);
        let kept = [0x6f, 0x20, 0x80, 0x72, 0, 0, 0, 0];
        assert_eq!(
            told("CH32H417", 0xb000, &erased).as_deref(),
            Some("boot-area-empty")
        );
        assert_eq!(told("CH32V307", 0xb000, &erased), None);
        assert_eq!(told("CH32H417", 0xb000, &kept), None);
        // One that starts from the user area does not need it (a WeAct Logic Analyzer V2).
        assert_eq!(told("CH32H417", 0x8000, &erased), None);
        assert!(erased_boot_area("CH32H417", |_| Err(())).is_none());
    }

    #[test]
    fn classify_table() {
        assert_eq!(classify("CH32L103", &HEALTHY, &HEALTHY), State::Healthy);
        let mut prot = HEALTHY;
        prot[0] = 0x00;
        prot[1] = 0xFF;
        assert_eq!(classify("CH32L103", &prot, &prot), State::ReadProtected);
        let mut bad = HEALTHY;
        bad[3] = 0x12;
        assert_eq!(classify("CH32L103", &bad, &bad), State::OptionUnreadable);
        assert_eq!(
            classify("CH32L103", &HEALTHY, &bad),
            State::OptionUnreadable
        );
        // After a mass erase (read protection cleared on a CH32X035, 2026-10-02): USER and its
        // complement erased - not unreadable, but not at its defaults either.
        let mut erased = [0xFF; 16];
        erased[0] = 0xA5;
        erased[1] = 0x5A;
        assert_eq!(
            classify("CH32X035", &erased, &erased),
            State::OptionNonstandard
        );
    }

    #[test]
    fn a_failed_read_recommends_no_erase_and_says_why() {
        let failed = read_twice(|| Err::<Vec<u8>, _>("cmderr 4"));
        let (state, action, notes) = judge("CH32H417", &failed, true);
        assert_eq!((state, action), (State::OptionUnreadable, Action::Manual));
        assert!(notes[0].contains("cmderr 4"), "{notes:?}");

        let short = read_twice(|| Ok::<_, String>(vec![0xA5; 4]));
        assert!(matches!(short, Err(e) if e.contains("4 bytes")));

        let mut other = HEALTHY;
        other[8] = 0;
        let (state, action, notes) = judge("CH32H417", &Ok([HEALTHY, other]), true);
        assert_eq!(
            (state, action),
            (State::OptionUnreadable, Action::Unprotect)
        );
        assert!(notes[0].contains("differ"), "{notes:?}");
    }

    #[test]
    fn nonstandard_user_bit() {
        // Clearing a documented USER bit whose reset value is 1 is "nonstandard"; which bit that is
        // comes from the DB, so find one rather than hard-code it.
        let Some(f) = ch32rv_target::option_user_fields("CH32L103")
            .into_iter()
            .find(|f| f.width == 1 && f.default != 0)
        else {
            return;
        };
        let mut ob = HEALTHY;
        ob[2] &= !(1 << f.bit);
        ob[3] = !ob[2];
        assert_eq!(classify("CH32L103", &ob, &ob), State::OptionNonstandard);
    }

    #[test]
    fn user_bits_without_a_reset_value_are_told() {
        // CH32V407: bit 7 reserved, bit 6 RAM_CODE_MOD (no reset value in the manual).
        assert!(user_notes("CH32V407", State::Healthy, 0xff).is_empty());
        let n = user_notes("CH32V407", State::Healthy, 0x3f);
        assert!(n.len() == 1 && n[0].contains("bit 7, 6 is 0"), "{n:?}");
        // A documented field is judged, not told twice.
        let n = user_notes("CH32V407", State::OptionNonstandard, 0xfe);
        assert!(n.len() == 1 && n[0].contains("IWDGSW"), "{n:?}");
        assert!(user_notes("CH32V407", State::ReadProtected, 0).is_empty());
    }

    #[test]
    fn recommendations() {
        assert_eq!(recommend(State::Unreachable, true), Action::PowerOff);
        assert_eq!(recommend(State::Unreachable, false), Action::Manual);
        assert_eq!(recommend(State::OptionUnreadable, true), Action::Unprotect);
    }
}
