//! en: `flash`, `erase`, `reset`, and `recover` (docs/cli.ja.md §4.1). These write to the
//! target. `flash` erases (per policy), programs via the flash loader stub, verifies by
//! readback, resets to run, and (with `--confirm-run`) checks the target is actually running.
//! `recover --method power-off|nrst` is the "Clear All Code Flash" recovery for a target whose
//! debug pins were repurposed.
//! ja: `flash` / `erase` / `reset` / `recover`。target へ書き込む。flash は消去→stub 経由で
//! 書き込み→readback verify→reset run→(--confirm-run で)走行確認。recover は debug ピンを
//! 他用途に使った target の「Clear All Code Flash」復旧。

use std::process::ExitCode;
use std::time::Duration;

use ch32rv_contract::event::Event;
use ch32rv_contract::policy::{
    ConfirmRunMode, EraseMode, MonitorSource, RecoverMethod, ResetPolicy, VerifyMode,
};
use ch32rv_contract::progress::ProgressSink;
use ch32rv_contract::{ErrorKind, ResultEnvelope, Warning};
use ch32rv_flash::{CODE_FLASH_START, Image, Segment, params_for_family};

use std::path::Path;

use crate::args::{Cli, FlashArgs, RecoverArgs, SwitchState};
use crate::cmd_probe::{confirm_destructive, fail, mode_str, select_entry};
use crate::parse;
use crate::session::Session;

/// en: The hint for a halt that fails after the attach worked: the target lost power or its
/// wiring, or its firmware sleeps or took the debug pins.
/// ja: attach の後の halt が失敗したときの hint。
pub(crate) const HALT_HINT: &str = "check that the target is still powered and wired to the probe; firmware that sleeps or takes the debug pins can be caught with --connect-under-reset or --attach-wait";

/// en: The hint for an exchange with the probe that failed or timed out part way.
/// ja: 途中で probe とのやりとりが失敗 / timeout したときの hint。
pub(crate) const LINK_HINT: &str =
    "check that the target is still powered and wired to the probe, then try again";

/// en: The hint when the image is in flash but the reset that starts it failed.
/// ja: 書き込めたが起動の reset が失敗したときの hint。
const WRITTEN_RESET_HINT: &str =
    "the image is written; start it with `ch32rv reset` or by resetting the board";

/// en: Added to the hint of a write or verify that failed after the reset-halt before writing
/// (`--before reset-halt`, the default): a board powered through its own USB port can lose that
/// power to the reset (UIAPduino: the host saw D- drop and the hub cut the port mid-write).
/// ja: 書く前の reset-halt の後で書き込み / 照合が失敗したときに足す hint(USB の口から給電される
/// 板は reset で給電を失うことがある)。
pub(crate) const BEFORE_HALT_HINT: &str = "if the target's own USB is connected to a host, the reset before writing can cost the board its power (UIAPduino): try --before halt";

/// en: `hint`, with [`BEFORE_HALT_HINT`] after it when the target was reset-halted before writing
/// and the failure is not a refusal of the target's protection.
/// ja: 書く前に reset-halt していて、保護による拒否でなければ [`BEFORE_HALT_HINT`] を足す。
pub(crate) fn with_before_halt_hint(
    reset_halted: bool,
    kind: ErrorKind,
    hint: Option<&str>,
) -> Option<String> {
    if !reset_halted || kind == ErrorKind::TargetProtected {
        return hint.map(str::to_owned);
    }
    Some(match hint {
        Some(h) => format!("{h}; {BEFORE_HALT_HINT}"),
        None => BEFORE_HALT_HINT.to_owned(),
    })
}

/// en: [`LINK_HINT`] when the error is the probe exchange failing (not the target refusing).
/// ja: probe とのやりとりの失敗なら [`LINK_HINT`](target が断ったのでなければ)。
pub(crate) trait LinkHint {
    fn link_hint(&self) -> Option<&'static str>;
}

impl LinkHint for ch32rv_dmi::DmiError {
    fn link_hint(&self) -> Option<&'static str> {
        matches!(
            self,
            ch32rv_dmi::DmiError::Transport(_) | ch32rv_dmi::DmiError::Timeout
        )
        .then_some(LINK_HINT)
    }
}

impl LinkHint for ch32rv_wchlink::WchLinkError {
    fn link_hint(&self) -> Option<&'static str> {
        use ch32rv_wchlink::WchLinkError as W;
        matches!(
            self,
            W::Usb(_) | W::Protocol { .. } | W::UnexpectedResponse(_) | W::ShortWrite { .. }
        )
        .then_some(LINK_HINT)
    }
}

impl LinkHint for ch32rv_flash::loader::LoaderError {
    fn link_hint(&self) -> Option<&'static str> {
        match self {
            ch32rv_flash::loader::LoaderError::Probe(d) => d.link_hint(),
            _ => None,
        }
    }
}

/// en: Parse an image, treating a magic-less `.bin`/extensionless file as raw bin under
/// `--format auto` (ELF/HEX/UF2 are still detected by magic; anything else still errors).
/// ja: `--format auto` で magic の無い `.bin`/拡張子無しは raw bin 扱いにする。
pub(crate) fn parse_image(
    bytes: &[u8],
    format: ch32rv_contract::policy::ImageFormat,
    path: &Path,
    bin_offset: Option<u32>,
    code_flash_start: u32,
) -> Result<Image, ch32rv_flash::ImageError> {
    use ch32rv_contract::policy::ImageFormat;
    match Image::parse(bytes, format, bin_offset, code_flash_start) {
        Err(ch32rv_flash::ImageError::UnknownFormat) if format == ImageFormat::Auto => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("bin") | None) {
                Image::parse(bytes, ImageFormat::Bin, bin_offset, code_flash_start)
            } else {
                Err(ch32rv_flash::ImageError::UnknownFormat)
            }
        }
        other => other,
    }
}

/// en: Whether [`parse_image`] takes `bytes` as a bin, which carries no address of its own.
/// ja: [`parse_image`] が `bytes` を bin(番地を持たない)として読むか。
pub(crate) fn carries_no_address(
    bytes: &[u8],
    format: ch32rv_contract::policy::ImageFormat,
    path: &Path,
) -> bool {
    use ch32rv_contract::policy::ImageFormat;
    format == ImageFormat::Bin
        || (format == ImageFormat::Auto
            && matches!(
                Image::parse(bytes, format, None, CODE_FLASH_START),
                Err(ch32rv_flash::ImageError::UnknownFormat)
            )
            && parse_image(bytes, format, path, None, CODE_FLASH_START).is_ok())
}

/// en: Read `expected.len()` bytes at `addr` for verification. Uses the fast WCH-Link bulk read,
/// but when that disagrees with `expected` (or errors) it re-reads via the authoritative DMI path
/// and returns that instead. The fast read can return stale/garbage right after stub execution on
/// some probes - observed on the CH549 Link (fw 2.12): a false verify-mismatch even though the write
/// landed (capture: the readback was a `00 01 02 ..` ramp, not flash). DMI word reads (progbuf) are
/// the source of truth, so this makes verify robust without paying the DMI cost on the common match.
/// The hart must already be halted.
/// ja: verify 用に `addr` から `expected.len()` byte 読む。まず fast bulk read、`expected` と食い違う
/// (またはエラー)なら権威ある DMI 読みで読み直して返す。fast read は stub 実行直後に一部 probe
/// (CH549 Link fw2.12 で実測)で stale/ゴミを返し false verify-mismatch を起こす。DMI が真実。/// en: How a family gets programmed. Most families upload WCH's flash loader stub to the probe,
/// which then streams the image; the V00x line has no stub, so its own FLASH controller is driven
/// directly over DMI instead (what minichlink calls "direct mode" - the only route WCH's tooling
/// uses for these parts either).
/// ja: family ごとの書込経路。多くは probe へ WCH の flash loader stub を載せて流すが、V00x 系は
/// stub が無いので target の FLASH controller を DMI で直接叩く(minichlink の "direct mode")。
enum Programmer {
    /// The probe runs WCH's loader stub in target RAM.
    Stub(Box<ch32rv_wchlink::FlashParams>),
    /// The host drives the target's FLASH controller over DMI, page by page.
    Controller(ch32rv_flash::FlashCtrlProfile),
}

/// en: The stub families written after a Debug Module reset-halt (see where it is used):
/// CH32V103 (0x01) and CH32V20x / V30x (0x05 / 0x06). ja: reset-halt してから stub で書く family。
fn stub_reset_halts(family_byte: u8) -> bool {
    matches!(family_byte, 0x01 | 0x05 | 0x06)
}

/// en: Run `f` (memory accesses over the Debug Module) right before the WCH-Link's own stub, and
/// put back the program buffer the Link needs. Without it a CH32V103 is written and verified, but
/// the Link also rewrites its option bytes (USER 0xff -> 0x3f, one memory read is enough; CH549
/// Link 2.12, 2026-12-24), so a failure to put it back is an error.
/// ja: WCH-Link の stub の直前に DM でメモリに触るとき、Link が使う PROGBUF を元に戻す。戻さないと
/// V103 では書き込みも照合も通るのに、Link が option bytes を書き換える(読み 1 回で起きる)。
fn keeping_link_buffer<R>(
    session: &mut Session,
    f: impl FnOnce(
        &mut ch32rv_dmi::DmTarget<'_, ch32rv_wchlink::WchLink>,
    ) -> Result<R, ch32rv_dmi::DmiError>,
) -> Result<R, ch32rv_dmi::DmiError> {
    // A replayed session predates this, and `hold_watchdog` touches nothing there.
    let keep = !ch32rv_usb::replay::active()
        && ch32rv_flash::erase_plan::link_uses_program_buffer(session.attach.family_byte);
    let kept = keep.then(|| session.dm().program_buffer()).transpose()?;
    let r = f(&mut ch32rv_dmi::DmTarget::new(session.link()));
    if let Some(kept) = kept {
        session.dm().put_program_buffer(kept)?;
    }
    r
}

/// en: Whether `[start, start + len)` touches the code flash or its boot alias at 0: what read
/// protection hides. The option bytes, SRAM and peripherals stay readable.
/// ja: 範囲が code flash(0 番地の alias も)に掛かるか。読み出し保護が隠すのはここ。
pub(crate) fn touches_code_flash(start: u32, len: u32) -> bool {
    len > 0 && start < 0x1000_0000
}

/// en: Whether read protection is in force (FLASH_OBR.RDPRT), on the halted hart. Under it the
/// code flash reads as if erased with no error anywhere (`39 e3 39 e3` on a CH32V307VCT6 over a
/// WCH-LinkE, 2026-12-24). A failed read is "not known to be": the caller's own read goes on.
/// Not under --replay (the recordings predate it).
/// ja: 読み出し保護が効いているか。効いていると code flash は、どこにもエラーが出ないまま消去済みの
/// 値で読める(V307 + LinkE)。読めなければ「分からない」として先へ進む。--replay では読まない。
pub(crate) fn read_protected(session: &mut Session) -> bool {
    use ch32rv_dmi::TargetAccess;
    !ch32rv_usb::replay::active()
        && keeping_link_buffer(session, |t| t.read_words(crate::cmd_isp::FLASH_OBR, 1)).is_ok_and(
            |w| {
                w.first()
                    .is_some_and(|v| v & crate::cmd_isp::OBR_RDPRT != 0)
            },
        )
}

/// en: `read` / `verify` of a read-protected chip's code flash: refused, as what comes back is not
/// its contents. ja: 保護されたチップの code flash の `read` / `verify` は断る(返る値は中身でない)。
pub(crate) fn protected_read_refusal(cli: &Cli, cmd: &str, part: &str) -> ExitCode {
    fail(
        cli,
        cmd,
        ErrorKind::TargetProtected,
        format!(
            "the chip ({part}) is read-protected: its code flash cannot be read (what comes back is not its contents)"
        ),
        Some(
            "the contents cannot be recovered: turning the protection off (`ch32rv target protect off`) erases all of code flash",
        ),
    )
}

fn verify_read(session: &mut Session, addr: u32, expected: &[u8]) -> Result<Vec<u8>, String> {
    let len = expected.len() as u32;
    match session.link().read_mem(addr, len) {
        Ok(d) if d == expected => Ok(d),
        // Mismatch or transport error: re-read via the authoritative DMI path (progbuf word reads),
        // which goes through the real bus and reflects the just-programmed flash. The fast bulk read
        // is only an optimization, so silently preferring the authoritative source on disagreement is
        // correct - a real mismatch is still caught (DMI confirms it), a stale one is corrected.
        _ => session.dm().read_mem(addr, len).map_err(|e| e.to_string()),
    }
}

/// en: The set of flash pages (page-aligned start addresses) that the given `(addr, len)`
/// segments touch, for a `page`-byte page size. `--erase sector` erases exactly these pages, so
/// it never wipes flash outside the image. A segment that starts mid-page pulls in its whole
/// page; segments that share a page collapse to one entry.
/// ja: `(addr, len)` セグメント群が触れる flash page(page 境界の開始番地)の集合。`--erase sector`
/// はこの page だけを消すので image 外の flash を消さない。page 途中開始はその page 全体を含む。
/// en: What the chosen programmer will actually write, for a given image. Both the erase plan and
/// the program step go through this, so the pages that get erased are exactly the pages that get
/// programmed. The stub path must hand the probe ONE contiguous region ([`Image::program_span`] -
/// only the first `write_flash` of a session takes effect); the FLASH-controller path drives whole
/// pages itself and takes the image's natural blocks, gaps and all. Either way a linked ELF's
/// `.data` initialiser - its own segment, starting right behind `.text` - stops being a write the
/// programmer cannot start (the stub would drop it silently, the controller would re-program a page
/// it had already written).
/// ja: 選ばれた programmer が実際に書く単位。消去計画も書込も同じこれを通すので、**消される page と
/// 焼かれる page が一致する**。stub 経路は 1 つの連続 region を渡さなければならない
/// ([`Image::program_span`]。1 セッションで効くのは最初の `write_flash` だけ)。controller 経路は
/// page 単位で自分で駆動するので image 本来の block のままでよい。どちらでも、link 済み ELF の
/// `.data` 初期値(`.text` 直後から始まる独立 segment)が「programmer が書き始められない write」で
/// なくなる(stub は黙って捨て、controller は書いた page を二度焼きしていた)。
fn planned_writes(programmer: &Programmer, image: &Image) -> Vec<Segment> {
    match programmer {
        // The stub programs one data packet at a time; that packet is the family's flash page.
        Programmer::Stub(fp) => image
            .program_span(fp.data_packet_size as u32)
            .into_iter()
            .collect(),
        Programmer::Controller(profile) => image.program_blocks(profile.page_size),
    }
}

/// en: Before writing, put down mode bits a stopped earlier write left in FLASH_CTLR (see
/// `DebugModule::flash_clear_stale_mode`), with a `flash-controller-reset` warning when it found
/// any. A hart that was running runs again afterwards; a check that cannot run is skipped.
/// ja: 書く前に、止まった前の書き込みが FLASH_CTLR に残したビットを下ろす。見つけたら warning。
/// 走っていた hart は走らせ直す。
///
/// `runs_on`: the program goes on from where it was (`write`, `erase`), so its x5-x7, which the
/// check uses, are put back. A `flash` resets the chip after it and needs no such thing.
/// ja: `runs_on` は、その後もプログラムが続きから走る場合(`write`・`erase`)。使った x5〜x7 を戻す。
pub(crate) fn clear_stale_flash_mode(
    session: &mut Session,
    runs_on: bool,
    warnings: &mut Vec<Warning>,
) {
    // The Link's own flash work follows: leave it the program buffer it needs.
    let keep = ch32rv_flash::erase_plan::link_uses_program_buffer(session.attach.family_byte);
    let mut dm = session.dm();
    let Ok(was_halted) = dm.is_halted() else {
        return;
    };
    if !was_halted && dm.halt().is_err() {
        return;
    }
    let stale = if runs_on {
        dm.keeping_scratch(|dm| dm.flash_clear_stale_mode(keep))
            .and_then(|r| r)
    } else {
        dm.flash_clear_stale_mode(keep)
    };
    if let Ok(stale) = stale
        && stale != 0
    {
        warnings.push(Warning {
            code: "flash-controller-reset".to_owned(),
            msg: format!(
                "FLASH_CTLR held mode bits 0x{stale:08x} from a write that was stopped; cleared them"
            ),
        });
    }
    if !was_halted {
        let _ = dm.resume();
    }
}

pub(crate) fn covered_pages(
    segments: impl IntoIterator<Item = (u32, u32)>,
    page: u32,
) -> std::collections::BTreeSet<u32> {
    let mut pages = std::collections::BTreeSet::new();
    for (addr, len) in segments {
        let first = addr - (addr % page);
        let end = addr.saturating_add(len); // exclusive
        let mut p = first;
        while p < end {
            pages.insert(p);
            p = p.saturating_add(page);
        }
    }
    pages
}

/// en: The erase scope a flash reports: `result.flash.scope`, and with keep-store
/// `result.flash.store`.
/// ja: flash が報告する消去の範囲。keep-store では `store` も。
pub(crate) struct EraseReport {
    pub scope: &'static str,
    pub store: Option<serde_json::Value>,
}

impl EraseReport {
    /// The `erase:` line of the normal output.
    fn human(&self) -> String {
        let Some(st) = &self.store else {
            return self.scope.to_owned();
        };
        match (st["method"].as_str(), st["address"].as_str()) {
            (Some("none-present"), _) | (_, None) => {
                format!("{} (no STORE in the image: as sector)", self.scope)
            }
            (Some(m), Some(a)) => format!(
                "{} (STORE {} B at {a} {m})",
                self.scope,
                st["bytes"].as_u64().unwrap_or(0)
            ),
            (None, Some(_)) => self.scope.to_owned(),
        }
    }
}

/// en: `result.flash.store` under keep-store: the STORE's address and size (null / 0 when the
/// image names none) and `method` - untouched (no erase reached it), restored (chip erase, then
/// written back through the RAM loader and verified), blank (chip erase over a STORE that held
/// only the erased value: nothing to write back) or none-present.
/// ja: keep-store の `store`。address / bytes と method(untouched / restored / blank / none-present)。
pub(crate) fn store_json(
    store: Option<ch32rv_flash::StoreRegion>,
    method: &str,
) -> serde_json::Value {
    match store {
        Some(s) => serde_json::json!({
            "address": format!("0x{:08x}", s.addr),
            "bytes": s.len,
            "method": method,
        }),
        None => serde_json::json!({
            "address": null,
            "bytes": 0,
            "method": "none-present",
        }),
    }
}

/// en: keep-store by chip erase on the stub path: the STORE range rounded out to the stub's
/// pages, its backup, where the backup sits on the host until the STORE is back, and the RAM
/// loader that writes it back.
/// ja: chip erase で STORE を残すときの範囲・退避した中身・host に置いたファイル。
struct StoreRestore {
    lo: u32,
    hi: u32,
    backup: Vec<u8>,
    saved: Option<std::path::PathBuf>,
    /// The RAM loader that writes the STORE back.
    plan: ch32rv_flash::loader::LoaderPlan,
}

impl StoreRestore {
    /// The hint of a failure between the chip erase and the STORE written back.
    fn hint(&self) -> Option<String> {
        self.saved.as_ref().map(|p| {
            format!(
                "the STORE (0x{:08x}..0x{:08x}) was erased; its previous content is saved in {} - write it back with `ch32rv flash --erase sector --at 0x{:08x} {}`",
                self.lo,
                self.hi,
                p.display(),
                self.lo,
                p.display()
            )
        })
    }
}

/// en: Keep a STORE backup at `$XDG_RUNTIME_DIR/ch32rv/store-<id>.bin` (the runtime directory).
/// ja: STORE の退避を runtime dir の `store-<id>.bin` に置く。
fn save_store_backup(id: &str, data: &[u8]) -> std::io::Result<std::path::PathBuf> {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = ch32rv_usb::create_runtime_dir()?.join(format!("store-{safe}.bin"));
    std::fs::write(&path, data)?;
    Ok(path)
}

/// en: Overlay `segments` onto one page's pre-read `content` (the page starts at `page_addr` and
/// is `content.len()` bytes): bytes a segment covers take the segment's value, the rest keep their
/// original `content`. Used by `--restore-unwritten` so a page can be re-programmed whole without
/// losing bytes the image does not touch.
/// ja: `content`(page 先頭 `page_addr`、長さ=page サイズ)に `segments` を上書き合成する。segment
/// が覆う byte はその値、他は元の `content` のまま。`--restore-unwritten` で page 全体を再 program
/// するのに使う。
pub(crate) fn overlay_page(page_addr: u32, content: &mut [u8], segments: &[Segment]) {
    ch32rv_flash::overlay(page_addr, content, segments);
}

/// en: The flash flags ch32rv's RAM loader cannot honour, on either path that uses it (an OEP
/// probe, a WCH-Link family with no WCH stub). The loader erases the pages the image touches,
/// keeps the bytes around the image in them, and reads every page back, so `--erase
/// sector|keep-store` (the STORE lies outside the image), `--verify readback` and
/// `--restore-unwritten` say what it does, and `--erase chip` runs a mass erase over the DM first
/// ([`loader_chip_erase`]); `--erase none` (the loader always erases what it writes) and the rest
/// would be ignored.
/// ja: ch32rv の RAM loader(OEP の probe、WCH の stub が無い WCH-Link の family)が守れない flash の
/// フラグ。loader は image が触れる page を消し、その中の image の外の byte を残し、全 page を読み
/// 戻す。`--erase chip` は先に DM で全消去する。`--erase none` と残りは守れない。
pub(crate) fn loader_refusals(args: &FlashArgs) -> Vec<String> {
    let mut v = Vec::new();
    if args.erase == EraseMode::None {
        v.push("--erase none".to_owned());
    }
    if args.verify == VerifyMode::None {
        v.push("--verify none".to_owned());
    }
    if args.sdi.is_some() {
        v.push("--sdi".to_owned());
    }
    if args.monitor.is_some() {
        v.push("--monitor".to_owned());
    }
    v
}

/// en: `--erase chip` on the RAM-loader paths: the whole code flash erased over the DM before the
/// loader writes (and `erase --all` over OEP). A family whose FLASH controller has a mass erase
/// gets MER + STRT; CH32H417 (no MER) gets its 32 KiB block erases over the code flash, any other
/// family with a controller profile but no MER every erase page, `flash_size` bytes from the code
/// flash base (the H417's page loop took 5.9 s for 960 KiB over a LinkE). A family with none of
/// these, or with no known flash size for the block / page loop, is refused, exit 24, before
/// anything is erased. The hart must be halted. Err is the failure to report (kind, message).
/// ja: RAM loader の経路の `--erase chip`(と OEP の `erase --all`)。DM で全消去する。MER のある
/// family は MER、H417 は 32 KiB の block 消去、ほかは page を順に消す。どれもできなければ exit 24
/// で断る(何も消す前)。
/// en: CH32H417's block erase step: BER erases 32 KiB, or 64 KiB under FLASH_CFGR0.DBMODE (RM
/// §46.2.1), so 32 KiB steps cover the code flash either way. ja: H417 の block 消去の歩み。
const H417_BLOCK: u32 = 32 * 1024;

/// en: Whether [`loader_chip_erase`] erases more than a page at a time for `family`: a mass erase
/// (MER), or CH32H417's block erase. ja: 全消去か H417 の block 消去を使えるか。
pub(crate) fn chip_erases_at_once(family: &str) -> bool {
    ch32rv_flash::erase_plan::mass_erase_mode(family).is_some()
        || ch32rv_flash::flash_controller_profile_for(family)
            .is_some_and(|p| p.mode == ch32rv_dmi::FlashProgMode::PgStartSectorErase8K)
}

pub(crate) fn loader_chip_erase<T: ch32rv_dmi::DtmAccess>(
    dtm: &mut T,
    family: &str,
    flash_size: Option<u32>,
) -> Result<(), (ErrorKind, String, Option<&'static str>)> {
    let size = chip_erase_size(family, flash_size).map_err(|(k, m)| (k, m, None))?;
    chip_erase_ops(&mut ch32rv_dmi::DebugModule::new(dtm), family, size).map_err(|e| {
        (
            ErrorKind::TransferFailed,
            format!("erasing the chip failed: {e}"),
            e.link_hint(),
        )
    })
}

/// en: A whole-chip erase through a WCH-Link: the Link's own (`Program 0x01`) for the families WCH
/// has a write stub for, else ch32rv's own over the Debug Module ([`loader_chip_erase`]), which
/// keeps to the code flash. A precaution: a bench CH32H417QEU6 was found with its BOOT area (the
/// factory bootloader, which a power-on starts from) erased, by what is not known. The Link's erase
/// was among what it had been through; a reading of the LinkE firmware by [core] has it erase
/// 0x08000000..0x080EFFFF only. ch32rv's own erases are measured to leave the BOOT area (H417,
/// V205, V006, X315, V407). A CH32V307 and a CH32V103 that had the Link's many times still have theirs.
/// ja: WCH-Link での全消去。WCH の書き込み stub がある family は Link 自身の消去(`Program 0x01`)、
/// ほかは DM 越しに code flash だけを消す。用心のため: ベンチの H417 の 1 台で BOOT 領域(電源投入時に
/// ここから起動する)が消えていたが、何が消したかは分かっていない。ch32rv 自身の消去では残ることを確かめた。
fn link_chip_erase(session: &mut Session) -> Result<(), (ErrorKind, String, Option<&'static str>)> {
    let family = session.family();
    if params_for_family(session.attach.family_byte).is_none()
        && ch32rv_flash::flash_controller_profile_for(&family).is_some()
    {
        session.dm().halt().map_err(|e| {
            (
                ErrorKind::AttachFailed,
                format!("could not halt the target: {e}"),
                Some(HALT_HINT),
            )
        })?;
        // en: The larger of the probe's and the DB's: a Link whose firmware is older than the part
        // must not leave the rest of its flash. ja: Link と DB の大きい方(古い Link が知らない石)。
        let size = session
            .flash_capacity()
            .0
            .max(Some(known_flash_bytes(Some(session.attach.chip_id))));
        return loader_chip_erase(session.link(), &family, size);
    }
    session.link().erase_flash().map_err(|e| {
        (
            ErrorKind::TransferFailed,
            format!("erasing the chip failed: {e}"),
            e.link_hint(),
        )
    })
}

/// en: The checks of [`loader_chip_erase`] before anything is erased: the code flash size its
/// erases cover (0 with MER, which needs none), or exit 24 for a family with no FLASH controller
/// profile or, without MER, no known size. ja: 消す前の検査。消す大きさ(MER なら 0)か exit 24。
pub(crate) fn chip_erase_size(
    family: &str,
    flash_size: Option<u32>,
) -> Result<u32, (ErrorKind, String)> {
    if ch32rv_flash::erase_plan::mass_erase_mode(family).is_some() {
        return Ok(0);
    }
    if ch32rv_flash::flash_controller_profile_for(family).is_none() {
        return Err((
            ErrorKind::CapabilityUnsupported,
            format!("--erase chip: ch32rv has no FLASH controller profile for {family}"),
        ));
    }
    flash_size.filter(|&n| n > 0).ok_or_else(|| {
        (
            ErrorKind::CapabilityUnsupported,
            format!(
                "--erase chip: the code flash size of this {family} is not known, so the page erase cannot be sized"
            ),
        )
    })
}

/// en: The erases of a whole-chip erase for `family`, `size` bytes of code flash from its base
/// (MER where the controller has it, CH32H417's 32 KiB blocks, otherwise every page). The caller
/// has checked the family has a controller profile and, without MER, the size; a failure names
/// the address. Safe to run again from the start. ja: 全消去の操作だけ(検査は呼ぶ側)。
pub(crate) fn chip_erase_ops<T: ch32rv_dmi::DtmAccess>(
    dm: &mut ch32rv_dmi::DebugModule<'_, T>,
    family: &str,
    size: u32,
) -> Result<(), ch32rv_dmi::DmiError> {
    if let Some(mode) = ch32rv_flash::erase_plan::mass_erase_mode(family) {
        return dm.flash_mass_erase(mode);
    }
    let Some(profile) = ch32rv_flash::flash_controller_profile_for(family) else {
        return Err(ch32rv_dmi::DmiError::OperationFailed(format!(
            "no FLASH controller profile for {family}"
        )));
    };
    let (step, block) = if profile.mode == ch32rv_dmi::FlashProgMode::PgStartSectorErase8K {
        (H417_BLOCK, true)
    } else {
        (profile.page_size, false)
    };
    for i in 0..size.div_ceil(step) {
        let addr = CODE_FLASH_START + i * step;
        let r = if block {
            dm.flash_block_erase(addr, profile.mode)
        } else {
            dm.flash_page_erase(addr, profile.mode)
        };
        // en: Only the target's own failure takes the address; a failed exchange with the probe
        // (Transport / Timeout) stays what it is, so it keeps its power / wiring hint (LinkHint).
        // ja: target 自身の失敗にだけ番地を付ける。probe とのやりとりの失敗はそのまま(配線の hint が残る)。
        r.map_err(|e| match e {
            ch32rv_dmi::DmiError::OperationFailed(m) => {
                ch32rv_dmi::DmiError::OperationFailed(format!("at 0x{addr:08x}: {m}"))
            }
            e => e,
        })?;
    }
    Ok(())
}

/// en: The `scope` / `store` a RAM-loader flash reports: the loader never touches flash outside
/// the image, so a STORE stays untouched.
/// ja: loader の経路の報告。loader は image の外に触れないので STORE は untouched。
pub(crate) fn loader_erase_report(
    erase: EraseMode,
    bytes: &[u8],
) -> (&'static str, Option<serde_json::Value>) {
    let store = (erase == EraseMode::KeepStore).then(|| {
        store_json(
            ch32rv_flash::store_region(bytes, CODE_FLASH_START),
            "untouched",
        )
    });
    (erase.as_str(), store)
}

/// en: Refuse (exit 24) the flags a flash path cannot honour, before anything is written.
/// ja: その経路で守れないフラグを、何か書く前に断る(exit 24)。
pub(crate) fn refuse_flags(cli: &Cli, path: &str, flags: &[String]) -> Option<ExitCode> {
    (!flags.is_empty()).then(|| {
        fail(
            cli,
            "flash",
            ErrorKind::CapabilityUnsupported,
            format!("{path} cannot honour {}", flags.join(", ")),
            Some("leave them out (docs/cli.ja.md §4.1 lists what each path does)"),
        )
    })
}

pub fn flash(cli: &Cli, args: &FlashArgs) -> ExitCode {
    // en: The IDE passes the port the user picked as `--probe` as it is; when that is a write target
    // (a CH32RV application, its USB bootloader, the waiting port, an HID bootloader), write
    // through it as `isp flash` / `boot hid flash` would, rather than refuse it as no debug probe.
    // ja: IDE は選ばれた port をそのまま `--probe` に渡す。書き込み先(CH32RV のアプリ、その USB の
    // bootloader、待つポート、HID の bootloader)なら、断らずに `isp flash` / `boot hid flash` と同じに書く。
    if let Some(addr) = cli.probe.as_deref() {
        use crate::cmd_isp::{APP_SCHEME, BOOTLOADER_SCHEME, ISP_SCHEME};
        if [APP_SCHEME, ISP_SCHEME, BOOTLOADER_SCHEME]
            .iter()
            .any(|s| addr.starts_with(s))
        {
            return crate::cmd_isp::flash_through_app(cli, args, addr);
        }
        if addr.starts_with(crate::cmd_iap::IAP_SCHEME) {
            if !cli.json {
                println!(
                    "{addr} is WeAct's CH32H417 IAP, not a debug probe: writing through it (boot iap flash --device {addr})"
                );
            }
            return crate::cmd_iap::iap_flash(
                cli,
                "flash",
                &args.file,
                args.format,
                None,
                Some(addr),
                30,
                args.erase,
                true,
            );
        }
        if addr.starts_with(crate::cmd_uf2::UF2_SCHEME) {
            if !cli.json {
                println!(
                    "{addr} is a UF2 bootloader's drive, not a debug probe: writing through it (boot uf2 flash --device {addr})"
                );
            }
            if args.reset == ResetPolicy::Halt
                && let Some(c) = refuse_flags(
                    cli,
                    "writing through a UF2 bootloader",
                    &["--reset halt".to_owned()],
                )
            {
                return c;
            }
            return crate::cmd_uf2::uf2_flash(
                cli,
                "flash",
                &crate::cmd_uf2::Uf2Flash {
                    file: &args.file,
                    format: args.format,
                    at: None,
                    family: None,
                    board_id: None,
                    device: Some(addr),
                    wait: 30,
                    erase: args.erase,
                    entry_hint: None,
                },
            );
        }
        if [crate::cmd_ota::OTA_SCHEME, crate::cmd_ota::ESPOTA_SCHEME]
            .iter()
            .any(|s| addr.starts_with(s))
        {
            if !cli.json {
                println!(
                    "{addr} is a sketch on the network, not a debug probe: writing through it (ota flash --device {addr})"
                );
            }
            let password = std::env::var("CH32RV_OTA_PASSWORD").ok();
            return crate::cmd_ota::flash(
                cli,
                "flash",
                &args.file,
                args.format,
                addr,
                password.as_deref(),
                0,
                args.erase,
            );
        }
        if addr.starts_with(crate::cmd_boot::HID_SCHEME) {
            if !cli.json {
                println!(
                    "{addr} is a board on a software USB (HID bootloader), not a debug probe: writing through it (boot hid flash --device {addr})"
                );
            }
            return crate::cmd_boot::hid_flash(
                cli,
                "flash",
                &args.file,
                None,
                30,
                Some(addr),
                args.erase,
            );
        }
    }
    // en: An image for the BOOT area (system memory): a bootloader of one's own, written through
    // the FLASH controller on either probe kind (`crate::boot_area`).
    // ja: BOOT 領域向けの image(自作の bootloader)。どちらの probe でも FLASH controller で書く。
    let image = image_of(args);
    match crate::boot_area::for_boot_area(cli, image.as_ref()) {
        Ok(true) => {
            if let Some(image) = image {
                return crate::boot_area::flash(cli, args, image);
            }
        }
        Ok(false) => {
            if let Some(image) = &image
                && let Some(c) = refuse_chip_erase_in_front(cli, args.erase, image)
            {
                return c;
            }
        }
        Err(c) => return c,
    }
    // en: An OEP probe's path is known from the address alone: refuse what it cannot do before
    // connecting (`--repeat` too, whose wait for the next target only looks through a WCH-Link).
    // ja: OEP の経路はアドレスだけで分かるので、つなぐ前に断る(`--repeat` も。次の target を待つ
    // のは WCH-Link 越しだけ)。
    let addr = match crate::oep::addr(cli, "flash") {
        Ok(a) => a,
        Err(c) => return c,
    };
    // en: A serial port that is a CH32RV application's own (its CDC), not a debug probe's: the IDE
    // passes the port the user picked as `--probe` as it is. It is written through the factory ISP
    // bootloader the application reboots into, as `isp flash --entry auto --device <port>` does;
    // taken for an OEP probe, it timed out ("COM6: transport: semaphore timeout", Windows).
    // ja: debug probe のではなく CH32RV のアプリ自身の serial port(CDC)。IDE は選ばれた port を
    // そのまま `--probe` に渡す。アプリが再起動して入る工場の ISP の bootloader で書く
    // (`isp flash --entry auto --device <port>` と同じ)。OEP の probe とみなすとタイムアウトした。
    if let Some(crate::oep::OepAddr::Serial(port)) = &addr
        && crate::cmd_isp::is_app_port(port)
    {
        return crate::cmd_isp::flash_through_app(cli, args, port);
    }
    if addr
        .as_ref()
        .is_some_and(|a| !matches!(a, crate::oep::OepAddr::Wch(_)))
        && let Some(c) = refuse_flags(cli, "an OEP probe", &crate::oep::flash_refusals(cli, args))
    {
        return c;
    }
    if args.unprotect
        && let Err(c) = unprotect_first(cli)
    {
        return c;
    }
    if args.repeat {
        flash_repeat(cli, args)
    } else {
        flash_once(cli, args, addr)
    }
}

/// The image `flash` is told to write, or `None` where the ordinary path will say what is wrong.
fn image_of(args: &FlashArgs) -> Option<Image> {
    let at = match &args.at {
        Some(s) => Some(parse::u32_addr(s).ok()?),
        None => None,
    };
    let bytes = std::fs::read(&args.file).ok()?;
    parse_image(&bytes, args.format, &args.file, at, CODE_FLASH_START).ok()
}

/// en: `--erase chip` with an image that does not start at the start of code flash (behind a UF2
/// bootloader, in a slot of WeAct's IAP): refused, since it would leave the image alone on the
/// chip, with nothing to start it. ja: 先頭から始まらない像(UF2 の bootloader の後ろ、WeAct の IAP の
/// スロット)での `--erase chip` は断る。前の bootloader も消え、像を起動するものが居なくなる。
fn refuse_chip_erase_in_front(cli: &Cli, erase: EraseMode, image: &Image) -> Option<ExitCode> {
    (erase == EraseMode::Chip && !image.from_flash_start()).then(|| {
        fail(
            cli,
            "flash",
            ErrorKind::CapabilityUnsupported,
            format!(
                "the image starts at {:#010x}, and --erase chip would also erase what is in front of it: the bootloader that starts it",
                image.base_addr().unwrap_or_default()
            ),
            Some(
                "leave --erase out (the IDE's Erase All Flash: Disabled), or write an image that starts at the start of code flash; `ch32rv erase --all` first, if the whole flash is to go",
            ),
        )
    })
}

/// en: A read-protected chip, found over the debug wire (FLASH_OBR.RDPRT) before anything is
/// written: refused with the way out, instead of the transfer fault the write then ends in
/// ("read_block: fault (0x03)" through an OEP probe, a CH32V203).
/// ja: debug 線で読み出し保護を書く前に見つけたら、外し方を添えて断る(書けば転送の fault で終わる)。
pub(crate) fn protected_refusal(cli: &Cli, cmd: &str, part: &str) -> ExitCode {
    fail(
        cli,
        cmd,
        ErrorKind::TargetProtected,
        format!("the chip ({part}) is read-protected: code flash cannot be written while it is"),
        Some(
            "write with --unprotect (this erases all of code flash), or `ch32rv target protect off`",
        ),
    )
}

/// en: `flash --unprotect` over a debug probe (WCH-Link / OEP): `target protect off` first, in a
/// child process of this same ch32rv (it reports and resets on its own; its envelope is not this
/// command's), which does nothing when the chip is not read-protected. Turning the protection off
/// erases all of code flash; the flag is the user's consent, so the child gets --yes.
/// ja: debug probe 経由の `flash --unprotect`。先に `target protect off` を子 process で走らせる
/// (保護が無ければ何もしない)。外すと code flash は全部消える。フラグが同意なので子には --yes。
fn unprotect_first(cli: &Cli) -> Result<(), ExitCode> {
    const CMD: &str = "flash";
    let exe = std::env::current_exe().map_err(|e| {
        fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!("--unprotect: {e}"),
            None,
        )
    })?;
    let mut args: Vec<String> = vec!["--json".into(), "--non-interactive".into(), "--yes".into()];
    if let Some(p) = &cli.probe {
        args.extend(["--probe".into(), p.clone()]);
    }
    if let Some(c) = &cli.chip {
        args.extend(["--chip".into(), c.clone()]);
    }
    args.extend(["--speed".into(), cli.speed.clone()]);
    args.extend(["--lock-timeout".into(), cli.lock_timeout.to_string()]);
    if cli.connect_under_reset {
        args.push("--connect-under-reset".into());
    }
    if let Some(p) = &cli.pins {
        args.extend(["--pins".into(), p.clone()]);
    }
    args.extend(["target".into(), "protect".into(), "off".into()]);
    let out = std::process::Command::new(exe)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("--unprotect: {e}"),
                None,
            )
        })?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if v["ok"] != serde_json::Value::Bool(true) {
        return Err(fail(
            cli,
            CMD,
            ErrorKind::TargetProtected,
            format!(
                "--unprotect: turning read protection off failed: {}",
                v["error"]["msg"].as_str().unwrap_or("no answer")
            ),
            Some("`ch32rv recover --method unprotect` diagnoses and tries the other ways in"),
        ));
    }
    if v["result"]["changed"] != serde_json::Value::Bool(false) && !cli.json {
        println!("read protection was on: turned it off (code flash erased)");
    }
    Ok(())
}

/// en: `--repeat` (production): program the current target, then wait for the operator to remove it
/// and insert the next one, and program that too - looping until interrupted (Ctrl-C). A failed
/// board is reported and the loop moves on to the next, matching a production line's flow.
/// ja: `--repeat`(量産): 今の target を焼き、operator が外して次を挿すのを待って焼く、を Ctrl-C まで
/// 繰り返す。失敗 board は報告して次へ進む(産線の流れに合わせる)。
fn flash_repeat(cli: &Cli, args: &FlashArgs) -> ExitCode {
    let mut count = 0u32;
    loop {
        count += 1;
        eprintln!("repeat: programming target #{count} (Ctrl-C to stop)");
        // A WCH-Link's broker may have started or ended since the last board: look again.
        let _ = match crate::oep::addr(cli, "flash") {
            Ok(a) => flash_once(cli, args, a),
            Err(c) => c,
        };
        eprintln!("repeat: remove the programmed target ...");
        wait_for_chip(cli, false);
        eprintln!("repeat: insert the next target ...");
        wait_for_chip(cli, true);
    }
}

/// en: Poll the selected probe until a target chip is present (`want == true`) or absent
/// (`want == false`). The probe (WCH-Link) stays enumerated across a target swap, so this attaches
/// to the chip through it; only Ctrl-C (process signal) breaks the wait.
/// ja: 選択 probe に target chip が有る(want=true)/無い(want=false)になるまで poll。probe 自体は
/// target 交換で再列挙されないので、それ越しに chip へ attach を試す。抜けるのは Ctrl-C のみ。
fn wait_for_chip(cli: &Cli, want: bool) {
    loop {
        if chip_present(cli) == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Whether a target chip currently answers AttachChip on the selected probe.
fn chip_present(cli: &Cli) -> bool {
    let Ok(entry) = select_entry(cli, "flash") else {
        return false;
    };
    let Ok(mut link) = ch32rv_wchlink::WchLink::open(&entry.dev) else {
        return false;
    };
    let _ = link.probe_info();
    let present = link.attach_chip().is_ok();
    let _ = link.detach_chip();
    present
}

/// `flash` once, at `addr` (`crate::oep::addr`: an OEP probe, a WCH-Link's broker, or None).
fn flash_once(cli: &Cli, args: &FlashArgs, addr: Option<crate::oep::OepAddr>) -> ExitCode {
    const CMD: &str = "flash";
    let bytes = match std::fs::read(&args.file) {
        Ok(d) => d,
        Err(e) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("read {}: {e}", args.file.display()),
                None,
            );
        }
    };

    // An OEP probe (`oep://`, a serial port no WCH-Link owns) takes the OEP path. A
    // WCH-Link whose broker runs (an open monitor) is borrowed from it for the direct path below -
    // WCH's stub stays - and handed back when this returns.
    // A gdb session on the Link's target refuses the write, naming itself (oep::take_hold).
    let _hold = match &addr {
        Some(a @ crate::oep::OepAddr::Wch(_)) => match crate::oep::take_hold(cli, CMD, a) {
            Ok(h) => Some(h),
            Err(c) => return c,
        },
        _ => None,
    };
    let _lend = match addr {
        Some(crate::oep::OepAddr::Wch(t)) => match crate::broker::lend(&t) {
            Ok(l) => Some(crate::broker::LendScope::new(l)),
            Err(e) if e.other_version => return crate::oep::broker_fail(cli, CMD, e),
            Err(e) => return fail(cli, CMD, ErrorKind::DeviceBusy, e.msg, None),
        },
        Some(a) => return crate::oep::flash(cli, args, &bytes, &a),
        None => None,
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
            format!(
                "probe is in {} mode; flashing requires RISC-V mode",
                mode_str(entry.mode)
            ),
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
    clear_stale_flash_mode(&mut session, false, &mut warnings);
    // en: Not under --replay: the recorded sessions predate this read, and a replay serves only
    // what was recorded. ja: --replay では読まない(記録はこの読み出しより前のもの)。
    if !ch32rv_usb::replay::active()
        && session
            .dm()
            .read_mem32(crate::cmd_isp::FLASH_OBR)
            .is_ok_and(|v| v & crate::cmd_isp::OBR_RDPRT != 0)
    {
        let part = part_name(cli, &mut session);
        return protected_refusal(cli, CMD, &part);
    }

    // en: `--before`: whether the target's USB is in use by a host decides `auto`; a software
    // USB's D- is held low from here while it is halted (see usb_host). The reads used the
    // Link's PROGBUF (the V003 stub erases with it): a fresh attach puts it back.
    // ja: `--before` を決める(`auto` は USB がホストに使われているか)。ソフト USB の D- はここから
    // 止まっている間 low に保つ。読み出しで Link の PROGBUF を使ったので attach し直す。
    let stop = {
        let family = crate::cmd_target::db_family_of(&mut session);
        let mut t = ch32rv_dmi::DmTarget::new(session.link());
        crate::usb_host::decide(&mut t, &family, args.before)
    };
    crate::usb_host::note(cli, args.before, &stop);
    if stop.touched {
        session.link().detach_chip().ok();
        let _ = session.link().attach_chip();
    }

    // en: A target whose USB a host uses is written by ch32rv's RAM loader, not WCH's stub: the
    // stub reset a CH32X035 at the start of its write (the host saw an unplug the moment the
    // program phase began, 2026-12-09; the loader kept it enumerated until the reset after
    // writing). Not when the loader path refuses a flag the stub path takes.
    // ja: USB をホストが使っている target は WCH の stub でなく ch32rv の RAM loader で書く(stub は
    // 書き始めに X035 を reset した。loader なら書き終わりの reset まで列挙されたまま)。loader の
    // 経路が断るフラグがあるときは stub のまま。
    let for_usb_host = stop.host.is_some()
        && params_for_family(session.attach.family_byte).is_some()
        && !args.preverify
        && loader_refusals(args).is_empty()
        && ch32rv_flash::loader::plan_for_family(&crate::cmd_target::db_family_of(&mut session))
            .is_some();
    if args.programmer == crate::args::ProgrammerChoice::Loader || for_usb_host {
        return flash_via_loader(cli, args, &bytes, session, warnings, stop);
    }

    let family = session.attach.family_byte;
    // en: No WCH stub: ch32rv's RAM loader when it has a plan - several times faster than driving
    // the FLASH controller word by word over DMI (64 KiB on a CH32H417: 8 s against 61 s) - else
    // the DMI-driven controller.
    // ja: WCH の stub が無ければ、plan のある RAM ローダー(DMI で 1 語ずつ書くより数倍速い。H417 の
    // 64 KiB で 8 秒と 61 秒)、無ければ DMI の FLASH controller。
    let loader_plan = params_for_family(family).is_none()
        && ch32rv_flash::loader::plan_for_family(&crate::cmd_target::db_family_of(&mut session))
            .is_some();
    if loader_plan {
        return flash_via_loader(cli, args, &bytes, session, warnings, stop);
    }
    let programmer = match params_for_family(family) {
        Some(fp) => Programmer::Stub(Box::new(fp)),
        None => match ch32rv_flash::flash_controller_profile(family) {
            Some(profile) => Programmer::Controller(profile),
            None => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    format!(
                        "flashing family 0x{family:02x} ({}) is not supported yet (no flash stub and no FLASH-controller profile)",
                        session.family()
                    ),
                    Some("`capabilities` lists what this probe/target pair can do"),
                );
            }
        },
    };

    // Parse the input into flash segments (ELF / Intel HEX / UF2 / raw bin).
    let bin_offset = match &args.at {
        Some(s) => match parse::u32_addr(s) {
            Ok(a) => Some(a),
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        },
        None => None,
    };
    let image = match parse_image(
        &bytes,
        args.format,
        &args.file,
        bin_offset,
        CODE_FLASH_START,
    ) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    // en: The probe reports flash size (the zero-wait part on V20x / V30x); the window takes the
    // part's whole code flash when the DB knows it. ja: probe の申告。DB が全体を知っていればそれ。
    let flash_size = crate::cmd_target::writable_flash(
        session.db(),
        session.attach.chip_id,
        cli.chip.as_deref(),
        session.flash_capacity().0,
    )
    .unwrap_or(0);
    if flash_size > 0
        && let Err(e) = image.check_within_flash(CODE_FLASH_START, flash_size)
    {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            e.to_string(),
            Some("wrong --chip or --offset?"),
        );
    }
    if let Err((m, hint)) = crate::cmd_target::check_ram(
        session.db(),
        session.attach.chip_id,
        cli.chip.as_deref(),
        &bytes,
    ) {
        return fail(cli, CMD, ErrorKind::Usage, m, Some(hint));
    }
    let total = image.total_len() as u64;
    // The STORE (ELF `.ch32rv_store`) `--erase keep-store` keeps, and the name its host backup
    // takes (the chip's UID, else the probe's serial).
    let store = ch32rv_flash::store_region(&bytes, CODE_FLASH_START);
    // en: The far STORE (`.ch32rv_far_store`, past the zero-wait flash): a chip erase would take it
    // with everything else, so keep-store never chooses one while it is there.
    // ja: 外側の STORE。全消去はこれも消すので、あるときは keep-store が全消去を選ばない。
    let far_store = ch32rv_flash::far_store_region(&bytes, CODE_FLASH_START);
    let backup_id = match session.uid() {
        Some(u) => u,
        None => entry
            .dev
            .serial()
            .map(str::to_owned)
            .unwrap_or_else(|| entry.dev.topology()),
    };

    let sink = crate::progress::sink(cli);

    // --preverify: if the target already holds this exact image, skip erase+program entirely (saves
    // a flash cycle and its wear). Read the image region and compare before doing anything
    // destructive; on a mismatch, reset the link state and fall through to a normal flash.
    if args.preverify {
        sink.event(&Event::Phase {
            name: "preverify".into(),
            total: Some(total),
        });
        let already_matches = {
            if let Err(e) = session.dm().halt() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::AttachFailed,
                    format!("could not halt the target to compare its flash with the image: {e}"),
                    Some(HALT_HINT),
                );
            }
            let mut all = true;
            for seg in &image.segments {
                // Fast bulk read via the WCH-Link; fall back to DMI word reads on error.
                let readback = match session.link().read_mem(seg.addr, seg.data.len() as u32) {
                    Ok(d) => d,
                    Err(_) => match session.dm().read_mem(seg.addr, seg.data.len() as u32) {
                        Ok(d) => d,
                        Err(e) => {
                            return fail(
                                cli,
                                CMD,
                                ErrorKind::TransferFailed,
                                format!(
                                    "reading the flash at {:#010x} to compare it with the image failed: {e}",
                                    seg.addr
                                ),
                                e.link_hint(),
                            );
                        }
                    },
                };
                if readback != seg.data {
                    all = false;
                    break;
                }
            }
            all
        };
        // We halted the core to read; reset the link/target state before whatever comes next.
        session.link().detach_chip().ok();
        let _ = session.link().attach_chip();
        if already_matches {
            if args.reset == ResetPolicy::None
                && let Some(held) = stop.held
            {
                crate::usb_host::release(&mut ch32rv_dmi::DmTarget::new(session.link()), held);
            }
            return finish_flash(
                cli,
                CMD,
                session,
                total,
                &EraseReport {
                    scope: "none",
                    store: None,
                },
                true,
                Some(true),
                warnings,
                args.reset,
                args.confirm_run,
                args.sdi,
                args.monitor,
            );
        }
    }

    // Erase per policy (docs/cli.ja.md §4.1).
    //   chip       - one fast whole-chip erase (the Link's MER).
    //   sector     - only the pages the image covers. Where WCH's stub erases every page it
    //                programs itself (`stub_erases_pages`), ch32rv erases nothing first; the
    //                controller path, and a stub that does not (V103), erase them over DMI.
    //   keep-store - the STORE (ELF `.ch32rv_store`) is kept. On the stub path, the cheaper of the
    //                stub's own erase (= sector) and backup -> chip erase -> program -> STORE
    //                written back ([`ch32rv_flash::erase_plan::choose_keep_store`]). No STORE:
    //                the same as sector.
    //   none       - no erase: not on a stub that erases what it writes.
    let erase = args.erase;
    let stub_packet = match &programmer {
        Programmer::Stub(fp) => Some(fp.data_packet_size as u32),
        Programmer::Controller(_) => None,
    };
    let stub_erases = stub_packet.is_some() && ch32rv_flash::erase_plan::stub_erases_pages(family);
    if erase == EraseMode::None && stub_erases {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "WCH's flash stub for {} erases every page it writes, so it cannot honour --erase none",
                session.family()
            ),
            Some("use --erase sector or keep-store (the default)"),
        );
    }
    // `--restore-unwritten` re-programs whole pages, so it needs a page-granular erase.
    if args.restore_unwritten && matches!(erase, EraseMode::Chip | EraseMode::None) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!(
                "--restore-unwritten needs page-granular erase, but --erase is {}",
                erase.as_str()
            ),
            Some("use --erase sector or keep-store"),
        );
    }
    let planned = planned_writes(&programmer, &image);
    // keep-store on the stub path: which way, and the STORE range rounded out to the stub's pages.
    let mut restore: Option<StoreRestore> = None;
    // The STORE goes back through ch32rv's RAM loader (a second stub run after the image does not
    // take: V307 bench 2026-11-01), so way (b) needs the family's loader plan.
    let loader_plan = if erase == EraseMode::KeepStore && store.is_some() && stub_packet.is_some() {
        ch32rv_flash::loader::plan_for_family(&crate::cmd_target::db_family_of(&mut session))
    } else {
        None
    };
    if erase == EraseMode::KeepStore
        && !args.restore_unwritten
        && let (Some(packet), Some(st), Some(plan)) = (stub_packet, store, loader_plan)
    {
        let lo = st.addr - st.addr % packet;
        let hi = st.end().div_ceil(packet).saturating_mul(packet);
        let overlaps = planned
            .iter()
            .any(|s| s.addr < hi && s.addr.saturating_add(s.data.len() as u32) > lo);
        let written: u32 = planned.iter().map(|s| s.data.len() as u32).sum();
        let choice = ch32rv_flash::erase_plan::choose_keep_store(
            family,
            image.from_flash_start(),
            written,
            hi - lo,
        );
        if !overlaps
            && far_store.is_none()
            && choice.way == ch32rv_flash::erase_plan::KeepStoreWay::ChipAndRestore
        {
            restore = Some(StoreRestore {
                lo,
                hi,
                backup: Vec::new(),
                saved: None,
                plan,
            });
        }
    }
    let mut store_method = match (erase, store, &restore) {
        (EraseMode::KeepStore, None, _) => Some("none-present"),
        (EraseMode::KeepStore, Some(_), Some(_)) => Some("restored"),
        (EraseMode::KeepStore, Some(_), None) => Some("untouched"),
        _ => None,
    };
    // Full pages to program instead of the sparse image, populated only under --restore-unwritten
    // (each covered page read before it is erased, with the image overlaid, so unwritten bytes
    // survive).
    let mut restored: Option<Vec<Segment>> = None;
    match erase {
        EraseMode::None => {}
        EraseMode::Chip => {
            sink.event(&Event::Phase {
                name: "erase".into(),
                total: None,
            });
            if let Err(e) = session.link().erase_flash() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("erasing the chip failed: {e}"),
                    e.link_hint(),
                );
            }
        }
        EraseMode::KeepStore if restore.is_some() => {
            let Some(r) = restore.as_mut() else {
                unreachable!("checked above")
            };
            sink.event(&Event::Phase {
                name: "erase".into(),
                total: None,
            });
            if let Err(e) = session.dm().halt() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::AttachFailed,
                    format!("could not halt the target to back up the STORE: {e}"),
                    Some(HALT_HINT),
                );
            }
            let len = r.hi - r.lo;
            r.backup = match session.link().read_mem(r.lo, len) {
                Ok(d) if d.len() == len as usize => d,
                _ => match session.dm().read_mem(r.lo, len) {
                    Ok(d) => d,
                    Err(e) => {
                        return fail(
                            cli,
                            CMD,
                            ErrorKind::TransferFailed,
                            format!(
                                "reading the STORE at 0x{:08x} for its backup failed: {e}",
                                r.lo
                            ),
                            e.link_hint(),
                        );
                    }
                },
            };
            let erased_word =
                ch32rv_target::flash_geometry(&crate::cmd_target::db_family_of(&mut session))
                    .and_then(|g| g.erased_word);
            if ch32rv_flash::erase_plan::all_erased(&r.backup, erased_word) {
                // Nothing to put back: the chip erase leaves the STORE as it was.
                store_method = Some("blank");
            } else {
                // Kept on the host until the STORE is back and verified, so a write that stops
                // in between loses nothing.
                match save_store_backup(&backup_id, &r.backup) {
                    Ok(p) => r.saved = Some(p),
                    Err(e) => {
                        return fail(
                            cli,
                            CMD,
                            ErrorKind::TransferFailed,
                            format!(
                                "could not keep the STORE backup on the host ({e}); nothing was erased"
                            ),
                            Some("use --erase sector to leave the STORE in place"),
                        );
                    }
                }
            }
            session.link().detach_chip().ok();
            let _ = session.link().attach_chip();
            if let Err(e) = session.link().erase_flash() {
                let hint = r.hint();
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("erasing the chip failed: {e}"),
                    hint.as_deref(),
                );
            }
        }
        EraseMode::Sector | EraseMode::KeepStore => {
            let cprofile = ch32rv_flash::flash_controller_profile(family);
            let controller = matches!(programmer, Programmer::Controller(_));
            // The controller path erases the covered pages itself, and --restore-unwritten reads
            // them first: both need the family's verified page size.
            // ch32rv erases the covered pages over DMI unless the stub does it.
            let pre_erase = controller || !stub_erases;
            let cprofile = match cprofile {
                Some(p) => Some(p),
                None if pre_erase || args.restore_unwritten => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::CapabilityUnsupported,
                        format!(
                            "--erase {} is not supported for {} (0x{family:02x}) yet",
                            erase.as_str(),
                            session.family()
                        ),
                        Some("use --erase chip to erase the whole chip"),
                    );
                }
                None => None,
            };
            // restore-unwritten needs a true 0xff readback for erased cells, so a blank byte in a
            // page is not confused with real data and re-programmed as a placeholder.
            if args.restore_unwritten && cprofile.is_some_and(|p| !p.erased_reads_ff) {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    format!(
                        "--restore-unwritten is not supported on {} (erased cells do not read back as 0xff)",
                        session.family()
                    ),
                    Some("omit --restore-unwritten; sector erase clears whole covered pages"),
                );
            }
            if let Some(cprofile) = cprofile
                && (pre_erase || args.restore_unwritten)
            {
                let page = cprofile.page_size;
                // The planned writes, not the raw segments: the stub path programs one contiguous
                // region, so a gap inside it is programmed too (`--restore-unwritten` puts its
                // previous content back).
                let pages =
                    covered_pages(planned.iter().map(|s| (s.addr, s.data.len() as u32)), page);
                if let Err(e) = session.dm().halt() {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::AttachFailed,
                        format!("could not halt the target to erase its flash: {e}"),
                        Some(HALT_HINT),
                    );
                }
                // Halted where it ran: an IWDG its sketch started resets it mid-erase (CH32V103).
                let family = crate::cmd_target::db_family_of(&mut session);
                crate::cmd_target::hold_watchdog(
                    &mut ch32rv_dmi::DmTarget::new(session.link()),
                    &family,
                );
                // restore-unwritten: capture each page's current content (before it is erased)
                // and overlay the image on it, so the program step rewrites whole pages and
                // unwritten bytes survive.
                if args.restore_unwritten {
                    let mut dm = session.dm();
                    let mut merged = Vec::with_capacity(pages.len());
                    for &pg in &pages {
                        let mut buf = match dm.read_mem(pg, page) {
                            Ok(b) => b,
                            Err(e) => {
                                return fail(
                                    cli,
                                    CMD,
                                    ErrorKind::TransferFailed,
                                    format!(
                                        "restore-unwritten read of page 0x{pg:08x} failed: {e}"
                                    ),
                                    None,
                                );
                            }
                        };
                        buf.resize(page as usize, 0xff);
                        overlay_page(pg, &mut buf, &image.segments);
                        merged.push(Segment {
                            addr: pg,
                            data: buf,
                        });
                    }
                    restored = Some(merged);
                }
                // Erase first unless the stub does (a DMI pre-erase is pure overhead there).
                if pre_erase {
                    let total_pages = pages.len() as u64;
                    sink.event(&Event::Phase {
                        name: "erase".into(),
                        total: Some(total_pages),
                    });
                    let mode = cprofile.mode;
                    let mut dm = session.dm();
                    for (i, pg) in pages.iter().enumerate() {
                        if let Err(e) = dm.flash_page_erase(*pg, mode) {
                            return fail(
                                cli,
                                CMD,
                                ErrorKind::TransferFailed,
                                format!("erasing the flash page at 0x{pg:08x} failed: {e}"),
                                e.link_hint(),
                            );
                        }
                        sink.event(&Event::Progress {
                            phase: "erase".into(),
                            done: (i + 1) as u64,
                            total: Some(total_pages),
                        });
                    }
                }
                // The stub gets a clean slate: the reads and the erase halted the core and used
                // the program buffer, which the Link fills again at attach.
                if !controller {
                    session.link().detach_chip().ok();
                    let _ = session.link().attach_chip();
                }
            }
        }
    }
    let store_hint = restore.as_ref().and_then(StoreRestore::hint);

    // Program each segment. Under --restore-unwritten we program the merged whole pages instead of
    // the sparse image (so unwritten bytes in a partially-filled page keep their original values).
    // Either way what goes out is `planned_writes`, not the raw segments.
    let program_segments = match &restored {
        Some(segs) => planned_writes(
            &programmer,
            &Image {
                segments: segs.clone(),
            },
        ),
        None => planned,
    };
    let program_segments: &[Segment] = &program_segments;
    let program_total: u64 = program_segments.iter().map(|s| s.data.len() as u64).sum();
    // en: The stub runs from target RAM, and a halted core does not stop the peripherals' DMA: an
    // Ethernet sketch on a CH32V203RB kept receiving into RAM and overwrote 60 bytes of what the
    // stub wrote (verify-mismatch at 0x...2d0 / 0x...8d0, 3 runs of 3 through a CH549 Link,
    // 2026-11-13; the Link has no RstOut). Reset-halt through the Debug Module first: ndmreset
    // resets the peripherals (and a running watchdog with them). DMCONTROL only - no attach
    // again, which would put the Link's PROGBUF back and stop the V003 stub erasing. Only on the
    // families measured with it (CH32V103, CH32V20x / V30x: written and verified through a
    // WCH-Link, 2026-11-13). Not on a CH32V003: its system reset also resets the Debug Module
    // (dmactive drops), which may take the PROGBUF its stub erases with; and not on X035 / L103
    // until measured.
    // ja: stub は RAM で走り、core を止めても周辺の DMA は止まらない(Ethernet の sketch が受信で
    // stub の書く中身を 60 byte 壊した)。DM で reset-halt して周辺ごと止める(DMCONTROL だけ。
    // attach し直すと Link の PROGBUF が戻り、V003 の stub が消去しなくなる)。実機で確かめた
    // V103 / V20x / V30x だけ。V003 は system reset で DM もリセットされ(dmactive が落ちる)、stub が
    // 消去に使う PROGBUF を失うおそれがある。X035 / L103 は確かめるまで入れない。
    // `--before halt`: no reset (the host of a USB board sees one); halted in place instead.
    let reset_halted = matches!(programmer, Programmer::Stub(_))
        && stop.mode == crate::args::BeforeMode::ResetHalt
        && stub_reset_halts(session.attach.family_byte);
    if matches!(programmer, Programmer::Stub(_)) && stop.mode == crate::args::BeforeMode::Halt {
        let family = crate::cmd_target::db_family_of(&mut session);
        let halted = keeping_link_buffer(&mut session, |t| {
            crate::cmd_target::halt_in_place(t, &family)
        });
        if let Err(e) = halted {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target before writing its flash: {e}"),
                store_hint.as_deref(),
            );
        }
    } else if reset_halted && let Err(e) = session.dm().reset_halt() {
        return fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("could not reset and halt the target before writing its flash: {e}"),
            store_hint.as_deref(),
        );
    }
    // en: The stub reloads the IWDG only in its erase loop: on a chip just erased it programs for
    // longer than the 0.4 s an IWDG that starts by itself allows, and the reset does not stop
    // that one. ja: stub が IWDG を再装填するのは消去の待ちだけ。全消去の後は 0.4 秒を超えて書き続け、
    // 自動で始まる IWDG は reset しても止まらないので、期限を延ばしておく。
    if reset_halted {
        let family = crate::cmd_target::db_family_of(&mut session);
        let held = keeping_link_buffer(&mut session, |t| {
            crate::cmd_target::hold_watchdog(t, &family);
            crate::cmd_target::stop_dma(t, &family);
            Ok(())
        });
        if let Err(e) = held {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("could not prepare the target for the WCH-Link's write: {e}"),
                store_hint.as_deref(),
            );
        }
    }
    sink.event(&Event::Phase {
        name: "program".into(),
        total: Some(program_total),
    });
    match &programmer {
        Programmer::Stub(fp) => {
            let s = &sink;
            let mut base = 0u64;
            for seg in program_segments {
                let seg_len = seg.data.len() as u64;
                if let Err(e) = session.link().write_flash(seg.addr, &seg.data, fp, |done| {
                    s.event(&Event::Progress {
                        phase: "program".into(),
                        done: base + done,
                        total: Some(program_total),
                    });
                }) {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("writing the flash at {:#010x} failed: {e}", seg.addr),
                        with_before_halt_hint(
                            reset_halted,
                            ErrorKind::TransferFailed,
                            store_hint.as_deref().or(e.link_hint()),
                        )
                        .as_deref(),
                    );
                }
                base += seg_len;
            }
        }
        // No stub for this family: drive the target's own FLASH controller over DMI, page by page.
        // Uncovered bytes of a partially-filled page go out as 0xff, which is what the page holds
        // after the erase step - the same result the stub path produces. `--restore-unwritten` has
        // already merged the old content into `program_segments` when the caller asked for it.
        Programmer::Controller(profile) => {
            if let Err(e) = session.dm().halt() {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::AttachFailed,
                    format!("could not halt the target to write its flash: {e}"),
                    Some(HALT_HINT),
                );
            }
            let page = profile.page_size;
            let mode = profile.mode;
            let mut dm = session.dm();
            let mut done = 0u64;
            for seg in program_segments {
                let one = std::slice::from_ref(seg);
                for pg in covered_pages([(seg.addr, seg.data.len() as u32)], page) {
                    let mut buf = vec![0xffu8; page as usize];
                    overlay_page(pg, &mut buf, one);
                    if let Err(e) = dm.flash_program_page(pg, &buf, mode) {
                        return fail(
                            cli,
                            CMD,
                            ErrorKind::TransferFailed,
                            format!("writing the flash page at {pg:#010x} failed: {e}"),
                            e.link_hint(),
                        );
                    }
                    done = (done + u64::from(page)).min(program_total);
                    sink.event(&Event::Progress {
                        phase: "program".into(),
                        done,
                        total: Some(program_total),
                    });
                }
            }
        }
    }

    // keep-store by chip erase: the STORE goes back through ch32rv's RAM loader over DMI (it
    // erases, programs and reads back each page). A second stub run after the image did not take
    // effect (V307, LinkE 2.22, 2026-11-01: the STORE read back blank).
    if let Some(r) = &restore
        && r.saved.is_some()
    {
        sink.event(&Event::Phase {
            name: "store".into(),
            total: Some(r.backup.len() as u64),
        });
        if let Err(e) = session.dm().reset_halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not reset and halt the target to write the STORE back: {e}"),
                store_hint.as_deref(),
            );
        }
        let seg = [Segment {
            addr: r.lo,
            data: r.backup.clone(),
        }];
        let result = {
            let family = crate::cmd_target::db_family_of(&mut session);
            let mut t = ch32rv_dmi::DmTarget::new(session.link());
            crate::cmd_target::stop_dma(&mut t, &family);
            ch32rv_flash::loader::program(&mut t, r.plan, &seg, &mut |_, _| {})
        };
        if let Err(e) = result {
            return fail(
                cli,
                CMD,
                loader_error_kind(&e),
                format!("writing the STORE back at {:#010x} failed: {e}", r.lo),
                store_hint.as_deref().or(e.link_hint()),
            );
        }
    }

    // Verify (readback), unless disabled. A STORE written back is always checked.
    let mut verified = None;
    let mut checks: Vec<(u32, &[u8])> = Vec::new();
    if !matches!(args.verify, VerifyMode::None) {
        checks.extend(image.segments.iter().map(|s| (s.addr, s.data.as_slice())));
    }
    if let Some(r) = &restore
        && r.saved.is_some()
    {
        checks.push((r.lo, r.backup.as_slice()));
    }
    if !checks.is_empty() {
        sink.event(&Event::Phase {
            name: "verify".into(),
            total: Some(checks.iter().map(|(_, d)| d.len() as u64).sum()),
        });
        session.link().detach_chip().ok();
        let _ = session.link().attach_chip();
        if let Err(e) = session.dm().halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target to verify its flash: {e}"),
                store_hint.as_deref(),
            );
        }
        for (addr, data) in checks {
            // Fast bulk readback, re-checked via the authoritative DMI read on mismatch/error
            // (fast read can return stale data right after stub execution on the CH549 Link).
            let readback = match verify_read(&mut session, addr, data) {
                Ok(d) => d,
                Err(e) => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("reading the flash back to verify it failed: {e}"),
                        with_before_halt_hint(
                            reset_halted,
                            ErrorKind::TransferFailed,
                            store_hint.as_deref(),
                        )
                        .as_deref(),
                    );
                }
            };
            if readback != data {
                let at = readback
                    .iter()
                    .zip(data)
                    .position(|(a, b)| a != b)
                    .unwrap_or(0);
                return fail(
                    cli,
                    CMD,
                    ErrorKind::VerifyMismatch,
                    format!("verify mismatch at {:#010x}", addr as usize + at),
                    with_before_halt_hint(
                        reset_halted,
                        ErrorKind::VerifyMismatch,
                        store_hint.as_deref(),
                    )
                    .as_deref(),
                );
            }
        }
        if !matches!(args.verify, VerifyMode::None) {
            verified = Some(true);
        }
    }
    // The STORE is back and verified: the host copy is no longer needed.
    if let Some(p) = restore.as_ref().and_then(|r| r.saved.as_ref()) {
        let _ = std::fs::remove_file(p);
    }

    let report = EraseReport {
        scope: erase.as_str(),
        store: store_method.map(|m| store_json(store, m)),
    };
    if args.reset == ResetPolicy::None
        && let Some(held) = stop.held
    {
        crate::usb_host::release(&mut ch32rv_dmi::DmTarget::new(session.link()), held);
    }
    finish_flash(
        cli,
        CMD,
        session,
        total,
        &report,
        false,
        verified,
        warnings,
        args.reset,
        args.confirm_run,
        args.sdi,
        args.monitor,
    )
}

/// en: Apply the reset policy (run/halt/none, with `--confirm-run`), optionally set the SDI print
/// state (`--sdi`) and hand off to a monitor session (`--monitor`), then print/emit the result.
/// Shared by the normal end of `flash` and the `--preverify` "already matches" skip path. Takes the
/// session by value so it can be dropped (releasing the probe's USB handle) before a monitor
/// session re-opens the probe.
/// ja: reset 方針を適用し、必要なら SDI print 状態を設定(`--sdi`)して monitor へ移行(`--monitor`)、
/// 結果を出す。`flash` の通常終了と `--preverify` スキップ経路で共有。monitor が probe を開き直せる
/// よう session を値で受け、drop で USB を解放してから渡す。
#[allow(clippy::too_many_arguments)]
fn finish_flash(
    cli: &Cli,
    cmd: &str,
    mut session: Session,
    total: u64,
    erase: &EraseReport,
    skipped: bool,
    verified: Option<bool>,
    warnings: Vec<Warning>,
    reset: ResetPolicy,
    confirm: Option<ConfirmRunMode>,
    sdi: Option<SwitchState>,
    monitor: Option<MonitorSource>,
) -> ExitCode {
    // Which writer programmed it: WCH's stub where the family has one, else the FLASH controller.
    let programmer = if params_for_family(session.attach.family_byte).is_some() {
        "stub"
    } else {
        "controller"
    };
    let mut running = None;
    // en: A Link borrowed from its broker (a monitor is open) is handed back with the reset: the
    // broker reopens its consoles first, so the firmware's first output is polled.
    // ja: ブローカーから借りた Link は reset ごと返す(ブローカーが console を開き直してから reset
    // するので、firmware の最初の出力を汲める)。
    let part =
        crate::cmd_target::flashed_part(session.db(), session.attach.chip_id, cli.chip.as_deref());
    let part = part.as_ref();
    if reset == ResetPolicy::Run {
        let family = session.family();
        crate::cmd_target::clear_reset_flags(
            &mut ch32rv_dmi::DmTarget::new(session.link()),
            &family,
        );
    }
    if reset == ResetPolicy::Run && crate::broker::lend_active() {
        let family = session.family();
        drop(session);
        running = crate::broker::hand_back_with_reset(confirm == Some(ConfirmRunMode::Pc));
        if confirm.is_some() && running != Some(true) {
            return finish_lent(
                cli, cmd, &family, part, programmer, total, erase, skipped, verified, running,
                warnings,
            );
        }
        return finish_lent_ok(
            cli, cmd, &family, part, programmer, total, erase, skipped, verified, running,
            warnings, monitor,
        );
    }
    match reset {
        ResetPolicy::Run => {
            if let Err(msg) = soft_reset_and_run(&mut session) {
                return fail(
                    cli,
                    cmd,
                    ErrorKind::TransferFailed,
                    msg,
                    Some(WRITTEN_RESET_HINT),
                );
            }
            if let Some(mode) = confirm {
                std::thread::sleep(Duration::from_millis(200));
                running = Some(confirm_run(&mut session, mode));
                if running == Some(false) {
                    return finish(
                        cli,
                        cmd,
                        &session.family(),
                        part,
                        programmer,
                        total,
                        erase,
                        skipped,
                        verified,
                        running,
                        warnings,
                        Some((
                            ErrorKind::NotRunningAfterWrite,
                            "programmed and verified, but the target is not running after reset"
                                .to_owned(),
                        )),
                    );
                }
            }
        }
        ResetPolicy::Halt => {
            session.leave_halted();
            let _ = session.dm().reset_halt();
        }
        ResetPolicy::None => session.leave_halted(),
    }

    // --sdi: set the probe's SDI-print forwarding after the target is (re)started. A failure here
    // must not fail the flash (programming already succeeded) - surface it as a warning.
    if let Some(state) = sdi {
        let on = matches!(state, SwitchState::On);
        if let Err(e) = session.link().set_sdi_print_enabled(on) {
            crate::warn(
                "sdi",
                format!(
                    "could not set SDI print {}: {e}",
                    if on { "on" } else { "off" }
                ),
            );
        }
    }

    let exit = finish(
        cli,
        cmd,
        &session.family(),
        part,
        programmer,
        total,
        erase,
        skipped,
        verified,
        running,
        warnings,
        None,
    );

    // --monitor: hand off to a monitor session (runs until Ctrl-C). Drop the flash session first so
    // its USB handle is released and the monitor backend can open the probe / its CDC port.
    if let Some(source) = monitor {
        drop(session);
        let margs = crate::args::MonitorArgs {
            cmd: None,
            source: Some(source),
            port: None,
            baud: 115_200,
        };
        return crate::cmd_monitor::monitor(cli, &margs);
    }
    exit
}

/// The flash's result after a reset the broker did, failing (exit 50) when it was not seen running.
#[allow(clippy::too_many_arguments)]
fn finish_lent(
    cli: &Cli,
    cmd: &str,
    family: &str,
    part: Option<&crate::cmd_target::FlashedPart>,
    programmer: &str,
    total: u64,
    erase: &EraseReport,
    skipped: bool,
    verified: Option<bool>,
    running: Option<bool>,
    warnings: Vec<Warning>,
) -> ExitCode {
    finish(
        cli,
        cmd,
        family,
        part,
        programmer,
        total,
        erase,
        skipped,
        verified,
        running,
        warnings,
        Some((
            ErrorKind::NotRunningAfterWrite,
            "programmed and verified, but the target is not running after the broker's reset"
                .to_owned(),
        )),
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_lent_ok(
    cli: &Cli,
    cmd: &str,
    family: &str,
    part: Option<&crate::cmd_target::FlashedPart>,
    programmer: &str,
    total: u64,
    erase: &EraseReport,
    skipped: bool,
    verified: Option<bool>,
    running: Option<bool>,
    warnings: Vec<Warning>,
    monitor: Option<MonitorSource>,
) -> ExitCode {
    let exit = finish(
        cli, cmd, family, part, programmer, total, erase, skipped, verified, running, warnings,
        None,
    );
    if let Some(source) = monitor {
        let margs = crate::args::MonitorArgs {
            cmd: None,
            source: Some(source),
            port: None,
            baud: 115_200,
        };
        return crate::cmd_monitor::monitor(cli, &margs);
    }
    exit
}

/// en: Soft-reset the target and make sure it is actually executing afterwards. The probe's
/// "reset and run" (`0x0b 0x01`) puts the hart back at its reset vector, but when the probe still
/// holds the halt request from attach - always the case for a standalone `reset`, which attaches
/// and immediately resets - the hart re-enters Debug Mode on reset, and DetachChip only drops the
/// request; a halted hart needs an explicit resume to leave. Two steps make that decision sound:
/// first acknowledge the reset (DMCONTROL `ackhavereset`) - on the CH32V00x Debug Module the
/// halt/running bits in DMSTATUS stay frozen at their reset-time values until the pending
/// `havereset` is acknowledged, so without the ack a running hart still reads as halted (and the
/// reverse could happen) - then read DMSTATUS and resume if halted. Measured 2026-09-16 on a
/// CH32V006 with a UART heartbeat: before, `reset` printed "running" and the UART stayed silent
/// (3/3) with DMSTATUS `0x004c0382` (halted, havereset); after, the heartbeat appears 5/5 and
/// DMSTATUS reads `0x00430c82` (allrunning). `flash` never showed the symptom because its verify
/// step halts through the DM, whose `halt` clears the request before the reset.
/// ja: soft reset 後、target が本当に走っていることを保証する。probe の「reset して実行」
/// (`0x0b 0x01`)は hart をリセットベクタへ戻すが、attach 由来の halt 要求を probe が保持したまま
/// だと(attach 直後に reset する standalone `reset` は常にこれ)hart はリセット時に Debug Mode へ
/// 再突入し、DetachChip は要求を落とすだけで、halt した hart は明示的な resume がなければ走らない。
/// 判定を確実にするために 2 段: まず reset を ack する(DMCONTROL `ackhavereset`) — CH32V00x の DM は
/// 保留中の `havereset` を ack するまで DMSTATUS の halt/running bit がリセット時の値で固着し、走って
/// いても halted と読める — 次に DMSTATUS を読み、halt なら resume。2026-09-16 CH32V006 + UART
/// heartbeat で実測: 修正前は `reset` が "running" と出しつつ UART 無音(3/3)・DMSTATUS `0x004c0382`
/// (halted, havereset)、修正後は heartbeat 5/5・DMSTATUS `0x00430c82`(allrunning)。`flash` は verify
/// で DM 経由の `halt`(reset 前に要求をクリア)を通るため症状が出なかった。
/// en: `flash --programmer loader`: program through ch32rv's own RAM loader (the OEP path) over
/// the WCH-Link's plain DMI, to check the loader and its procedure on real silicon. The family is
/// resolved from the chip id (not the family byte), as on an OEP probe.
/// ja: `flash --programmer loader`: ch32rv 自前の RAM loader(OEP の経路)で、WCH-Link の素の DMI 越し
/// に書く。loader と手順を実機で確かめるため。family は OEP と同じく chip id から引く。
fn flash_via_loader(
    cli: &Cli,
    args: &FlashArgs,
    bytes: &[u8],
    mut session: Session,
    warnings: Vec<Warning>,
    stop: crate::usb_host::Stop,
) -> ExitCode {
    const CMD: &str = "flash";
    let mut refused = loader_refusals(args);
    if args.preverify {
        refused.push("--preverify".to_owned());
    }
    if let Some(c) = refuse_flags(cli, "the ch32rv loader path (no WCH stub)", &refused) {
        return c;
    }
    let family = crate::cmd_target::db_family_of(&mut session);
    let part =
        crate::cmd_target::flashed_part(session.db(), session.attach.chip_id, cli.chip.as_deref());
    let Some(plan) = ch32rv_flash::loader::plan_for_family(&family) else {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!("the device DB has no loader plan for {family}"),
            None,
        );
    };
    let bin_offset = match &args.at {
        Some(s) => match parse::u32_addr(s) {
            Ok(a) => Some(a),
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        },
        None => None,
    };
    let image = match parse_image(bytes, args.format, &args.file, bin_offset, CODE_FLASH_START) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    let flash_size = crate::cmd_target::writable_flash(
        session.db(),
        session.attach.chip_id,
        cli.chip.as_deref(),
        session.flash_capacity().0,
    )
    .unwrap_or(0);
    if flash_size > 0
        && let Err(e) = image.check_within_flash(CODE_FLASH_START, flash_size)
    {
        return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None);
    }
    if let Err((m, hint)) = crate::cmd_target::check_ram(
        session.db(),
        session.attach.chip_id,
        cli.chip.as_deref(),
        bytes,
    ) {
        return fail(cli, CMD, ErrorKind::Usage, m, Some(hint));
    }
    // Halt before the first instruction, so a running watchdog cannot reset the part mid-write.
    // en: Not on a CH32H417: its reset-halt does not stop at the reset vector (the boot copies
    // the code to RAM and it runs before the halt lands, measured 2026-10-20), so it only gives
    // that code a fresh start - and code that turns PB8 / PB9 (SWCLK / SWDIO) into USB cuts the
    // link mid-write. The hart is halted where it is instead.
    // ja: H417 では reset-halt しない(リセット直後に止まらず、RAM に写したコードが走ってから止まる。
    // そのコードが PB8 / PB9 を USB にすると書き込みの途中で線が切れる)。今いる所で止める。
    let halted = if stop.mode == crate::args::BeforeMode::Halt {
        // `--before halt`: in place, watchdogs frozen.
        crate::cmd_target::halt_in_place(&mut ch32rv_dmi::DmTarget::new(session.link()), &family)
    } else if family.eq_ignore_ascii_case("CH32H417") {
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
            Some(HALT_HINT),
        );
    }
    // A chip erase comes before the loader, which stretches it again.
    crate::cmd_target::hold_watchdog(&mut ch32rv_dmi::DmTarget::new(session.link()), &family);
    crate::cmd_target::stop_dma(&mut ch32rv_dmi::DmTarget::new(session.link()), &family);
    let started = std::time::Instant::now();
    if args.erase == EraseMode::Chip {
        // en: On a CH32H417 too, never the Link's own chip erase (see [`link_chip_erase`]).
        // ja: H417 でも Link の全消去は使わない([`link_chip_erase`])。
        let erased = loader_chip_erase(
            session.link(),
            &family,
            (flash_size > 0).then_some(flash_size),
        );
        if let Err((kind, msg, hint)) = erased {
            return fail(cli, CMD, kind, msg, hint);
        }
    }
    let result = {
        let mut t = ch32rv_dmi::DmTarget::new(session.link());
        ch32rv_flash::loader::program(&mut t, plan, &image.segments, &mut |_, _| {})
    };
    let report = match result {
        Ok(r) => r,
        Err(e) => {
            let kind = loader_error_kind(&e);
            let reset_halted = stop.mode == crate::args::BeforeMode::ResetHalt
                && !family.eq_ignore_ascii_case("CH32H417");
            return fail(
                cli,
                CMD,
                kind,
                e.to_string(),
                with_before_halt_hint(reset_halted, kind, e.link_hint()).as_deref(),
            );
        }
    };
    let secs = started.elapsed().as_secs_f64();
    if args.reset != ResetPolicy::Run {
        session.leave_halted();
    }
    let reset = match args.reset {
        ResetPolicy::Run => {
            crate::cmd_target::clear_reset_flags(
                &mut ch32rv_dmi::DmTarget::new(session.link()),
                &family,
            );
            soft_reset_and_run(&mut session)
        }
        // Out of reset, at the reset vector: the loader's own ebreak is not where a resume
        // should start the program.
        ResetPolicy::Halt => session
            .dm()
            .reset_halt()
            .map_err(|e| format!("could not reset and halt the target: {e}")),
        ResetPolicy::None => {
            if let Some(held) = stop.held {
                crate::usb_host::release(&mut ch32rv_dmi::DmTarget::new(session.link()), held);
            }
            Ok(())
        }
    };
    if let Err(e) = reset {
        return fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            e,
            Some(WRITTEN_RESET_HINT),
        );
    }
    let running = match args.confirm_run {
        Some(mode) if args.reset == ResetPolicy::Run => {
            std::thread::sleep(Duration::from_millis(200));
            runs_or_unknown(session.link(), mode)
        }
        _ => None,
    };
    let total = image.total_len();
    let (scope, store) = loader_erase_report(args.erase, bytes);
    if cli.json {
        let mut env = if running == Some(false) {
            ResultEnvelope::failure(CMD, ErrorKind::NotRunningAfterWrite, NOT_RUNNING.to_owned())
        } else {
            ResultEnvelope::success(CMD)
        };
        env.result = Some(serde_json::json!({
            "flash": {
                "bytes": total,
                "programmer": "loader",
                "family": family,
                "sku": part.as_ref().map(|p| p.sku.clone()),
                "pages": report.pages,
                "rewritten": report.rewritten,
                "restarted_runs": report.restarted_runs,
                // Every page is read back after it is written: verified, or the run failed.
                "verified": true,
                "skipped": false,
                "scope": scope,
                "running": running,
                "seconds": secs,
            }
        }));
        if let (Some(st), Some(r)) = (store, env.result.as_mut()) {
            r["flash"]["store"] = st;
        }
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        println!(
            "flashed {total} bytes to {} with the ch32rv loader in {secs:.2} s: {} page(s), {} rewritten, {} run(s) re-issued, verified",
            crate::cmd_target::flashed_to(&family, part.as_ref(), cli.chip.as_deref()),
            report.pages,
            report.rewritten,
            report.restarted_runs
        );
        match running {
            Some(false) => {
                eprintln!(
                    "ch32rv: error[{}]: {NOT_RUNNING}",
                    ErrorKind::NotRunningAfterWrite.as_str()
                );
                return ErrorKind::NotRunningAfterWrite.exit_code().into();
            }
            Some(true) => println!("running: yes"),
            None => {}
        }
        ExitCode::SUCCESS
    }
}

const NOT_RUNNING: &str = "programmed and verified, but the target is not running after reset";

/// en: `--confirm-run` after the loader path's reset. `None` when the debug module does not answer
/// any more: a sketch may have taken the debug pins (a CH32H417's PB8 / PB9 are its USB 3 pins),
/// and that is no failure.
/// ja: loader の経路の reset の後の `--confirm-run`。DM が答えなければ `None`(スケッチが debug の
/// 端子を取ることがあり、H417 の PB8 / PB9 は USB 3 の端子。失敗とはしない)。
fn runs_or_unknown<T: ch32rv_dmi::DtmAccess>(dtm: &mut T, mode: ConfirmRunMode) -> Option<bool> {
    let mut dm = ch32rv_dmi::DebugModule::new(dtm);
    let status = dm.dmstatus().ok()?;
    // The version field of a debug module that answers is neither 0 nor all ones.
    if matches!(status & 0xf, 0 | 0xf) {
        return None;
    }
    if !dm.is_running().ok()? {
        return Some(false);
    }
    drop(dm);
    Some(mode == ConfirmRunMode::Status || !stays_at_reset_vector(dtm))
}

pub(crate) fn soft_reset_and_run(session: &mut Session) -> Result<(), String> {
    session.mark_reset_run();
    soft_reset_and_run_link(session.link())
}

/// en: [`soft_reset_and_run`] on a raw link (the SDI forwarding and the direct gdb keep no
/// Session): reset, acknowledge it, and resume the hart if the reset left it halted (the LinkE's
/// soft reset leaves the H417's core 0 halted).
/// ja: raw link 版(SDI 転送と直接の gdb は Session を持たない)。reset → 確認 → 止まっていれば resume。
pub(crate) fn soft_reset_and_run_link(link: &mut ch32rv_wchlink::WchLink) -> Result<(), String> {
    // en: Breakpoints a killed debugger left outlast the reset, so out with them first (not on a
    // replay: the recordings are older than this).
    // ja: 落ちたデバッガの breakpoint は reset の後も残るので、先に消す(再生ではしない)。
    let looked = clear_left_triggers(link);
    link.soft_reset()
        .map_err(|e| format!("could not reset the target: {e}"))?;
    // Give the hart a moment to come out of reset before judging its state.
    std::thread::sleep(Duration::from_millis(20));
    let running = {
        let mut dm = ch32rv_dmi::DebugModule::new(link);
        dm.ack_have_reset()
            .map_err(|e| format!("the target did not acknowledge its reset: {e}"))?;
        dm.is_running()
    };
    if matches!(running, Ok(true)) {
        return Ok(());
    }
    // One that ran before the reset could not be looked at then.
    if !looked {
        clear_left_triggers(link);
    }
    // Halted on reset (or the DM could not tell): a resume request is what releases it.
    ch32rv_dmi::DebugModule::new(link)
        .resume()
        .map_err(|e| format!("could not start the program after the reset: {e}"))
}

/// en: Take out the hardware breakpoints a debugger left, if the hart is halted (its CSRs answer
/// only then), and say so. False when it was not looked at.
/// ja: hart が止まっていれば、残った hardware breakpoint を消して伝える。見ていなければ false。
pub(crate) fn clear_left_triggers<T: ch32rv_dmi::DtmAccess>(dtm: &mut T) -> bool {
    if ch32rv_usb::replay::active() {
        return true;
    }
    let mut dm = ch32rv_dmi::DebugModule::new(dtm);
    if !matches!(dm.is_halted(), Ok(true)) {
        return false;
    }
    crate::cmd_gdb::told_left_triggers(dm.clear_left_triggers());
    true
}

/// en: confirm-run: sample whether the target is actually executing. `status` checks the
/// running bit; `pc` additionally halts, reads dpc, checks it lies in flash, and resumes.
/// ja: confirm-run。`status` は running bit を見る。`pc` はさらに halt→dpc→flash 判定→resume。
fn confirm_run(session: &mut Session, mode: ConfirmRunMode) -> bool {
    let flash = session
        .flash_capacity()
        .0
        .filter(|&n| n > 0)
        .unwrap_or(0x10_0000);
    let h417 = crate::cmd_target::db_family_of(session).eq_ignore_ascii_case("CH32H417");
    let mut dm = session.dm();
    match mode {
        ConfirmRunMode::Status => dm.is_running().unwrap_or(false),
        ConfirmRunMode::Pc => {
            // en: At the reset vector it is looked at again: a program has left it long before, and
            // one whose first instruction traps goes back to it for ever (a CH32V305 that did not
            // start was told to run, Windows bench 2026-12-29).
            // ja: リセットの番地に居たら見直す。起動できず trap を繰り返す石は、いつ見てもそこに居る。
            for look in 0..4 {
                if look > 0 {
                    std::thread::sleep(Duration::from_millis(15));
                }
                if dm.halt().is_err() {
                    return false;
                }
                let pc = dm.read_reg(ch32rv_dmi::RegName::Pc).ok();
                let _ = dm.resume();
                match pc {
                    Some(p) if at_reset_vector(p) => {}
                    Some(p) => return pc_runs_the_image(p, flash, h417),
                    None => return false,
                }
            }
            false
        }
    }
}

/// en: Whether a hart that runs never gets past the reset vector: its first instruction traps, over
/// and over (a blank or broken image). For the ways that only see the running bit (an OEP probe's
/// reset, the broker's). A hart that cannot be halted now counts as gone from there: a sketch may
/// have taken the debug pins.
/// ja: 走っているが、リセットの番地から進まないか(最初の命令で trap を繰り返す)。running bit しか
/// 見ない経路(OEP の probe とブローカーの reset)で使う。止められないものは進んだとみなす
/// (スケッチが debug の端子を使うことがある)。
pub(crate) fn stays_at_reset_vector<T: ch32rv_dmi::DtmAccess>(dtm: &mut T) -> bool {
    let mut dm = ch32rv_dmi::DebugModule::new(dtm);
    for look in 0..4 {
        if look > 0 {
            std::thread::sleep(Duration::from_millis(15));
        }
        let halted = dm.halt().is_ok();
        let pc = if halted {
            dm.read_reg(ch32rv_dmi::RegName::Pc).ok()
        } else {
            None
        };
        let _ = dm.resume();
        if !pc.is_some_and(at_reset_vector) {
            return false;
        }
    }
    true
}

/// The first instruction of the code flash, by either of its addresses.
fn at_reset_vector(pc: u32) -> bool {
    pc == 0 || pc == 0x0800_0000
}

/// en: Whether `pc` lies where a flashed image runs: code flash, through its low alias or the
/// 0x0800_0000 window (`flash` bytes of it); on a CH32H417 also ITCM (0x200A_0000, a V5F build)
/// and RAM_CODE (0x2010_0000, where
/// the boot copies the code and it runs - ch32rv's loader at 0x2012_0000 is not that). SRAM
/// elsewhere means the program never left a reset stub or loader.
/// ja: pc がイメージの走る場所か。code flash(別名と 0x0800_0000)、H417 は RAM_CODE も。
fn pc_runs_the_image(p: u32, flash: u32, h417: bool) -> bool {
    p < flash
        || (0x0800_0000..0x0800_0000u32.saturating_add(flash)).contains(&p)
        || (h417
            && ((0x2010_0000..0x2012_0000).contains(&p) || (0x200A_0000..0x200C_0000).contains(&p)))
}

#[allow(clippy::too_many_arguments)]
fn finish(
    cli: &Cli,
    cmd: &str,
    family: &str,
    part: Option<&crate::cmd_target::FlashedPart>,
    programmer: &str,
    total_bytes: u64,
    erase: &EraseReport,
    skipped: bool,
    verified: Option<bool>,
    running: Option<bool>,
    warnings: Vec<Warning>,
    error: Option<(ErrorKind, String)>,
) -> ExitCode {
    let ok = error.is_none();
    if cli.json {
        let mut env = if let Some((kind, msg)) = &error {
            ResultEnvelope::failure(cmd, *kind, msg.clone())
        } else {
            ResultEnvelope::success(cmd)
        };
        env.result = Some(serde_json::json!({
            "flash": {
                "bytes": total_bytes,
                "family": family,
                "sku": part.map(|p| p.sku.clone()),
                "programmer": programmer,
                "skipped": skipped,
                "scope": erase.scope,
                "verified": verified,
                "running": running,
            }
        }));
        if let (Some(store), Some(r)) = (&erase.store, env.result.as_mut()) {
            r["flash"]["store"] = store.clone();
        }
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        if ok {
            if skipped {
                // --preverify: the target already held the image, so nothing was erased/programmed.
                println!("preverify: target already matches - skipped");
            } else {
                println!(
                    "flashed {total_bytes} bytes to {}",
                    crate::cmd_target::flashed_to(family, part, cli.chip.as_deref())
                );
                println!("erase:   {}", erase.human());
                if let Some(v) = verified {
                    println!(
                        "verify:  {}",
                        if v {
                            "OK (readback matches)"
                        } else {
                            "MISMATCH"
                        }
                    );
                }
            }
            if let Some(r) = running {
                println!("running: {}", if r { "yes" } else { "NO" });
            }
        }
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        if let Some((kind, msg)) = &error {
            eprintln!("ch32rv: error[{}]: {msg}", kind.as_str());
            return kind.exit_code().into();
        }
        ExitCode::SUCCESS
    }
}

pub fn erase(cli: &Cli, args: &crate::args::EraseArgs) -> ExitCode {
    const CMD: &str = "erase";
    match crate::oep::addr(cli, CMD) {
        Ok(Some(_)) => return erase_oep(cli, args),
        Ok(None) => {}
        Err(c) => return c,
    }
    if args.region.is_some() || args.range.is_some() {
        return erase_range(cli, args);
    }
    // --all: whole-chip erase.
    let mut session = match crate::cmd_probe::attach(cli, CMD) {
        Ok(s) => s,
        Err(c) => return c,
    };
    if let Err(why) = confirm_destructive(cli, "Erase the entire chip flash?") {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    let mut warnings = Vec::new();
    clear_stale_flash_mode(&mut session, false, &mut warnings);
    if let Err((kind, msg, hint)) = link_chip_erase(&mut session) {
        return fail(cli, CMD, kind, msg, hint);
    }
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({ "scope": "chip", "family": session.family() }));
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        println!("erased entire chip flash ({})", session.family());
        ExitCode::SUCCESS
    }
}
/// en: `erase` through an OEP probe: over the Debug Module, `--all` is one mass erase (MER) where
/// the controller has one (as the WCH-Link's own chip erase), otherwise page erases by the FLASH
/// controller over the whole code flash (the size from the DB by the chip id); `--range` /
/// `--region` erase the page-aligned span page by page.
/// ja: OEP の probe での `erase`。Debug Module 越し。`--all` は MER のある family なら一度の全消去、
/// 無ければ code flash 全体(大きさは chip id から DB で引く)を page ごとに消す。`--range` /
/// `--region` は page 境界の範囲を page ごとに消す。
fn erase_oep(cli: &Cli, args: &crate::args::EraseArgs) -> ExitCode {
    const CMD: &str = "erase";
    crate::cmd_target::on_target(cli, CMD, |t, family, _db_family| {
        let Some(profile) = ch32rv_flash::flash_controller_profile_for(family) else {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!("erasing {family} through the FLASH controller is not supported yet"),
                None,
            );
        };
        let page = profile.page_size;
        let flash_bytes = known_flash_bytes(t.chip_id());
        // en: `--all` where the controller erases more than a page at once: one mass erase (MER)
        // or, on CH32H417, 32 KiB block erases ([`loader_chip_erase`]), as fast as a WCH-Link's
        // chip erase (the page loop took 5 s on a CH32V006 over an OEP probe). A failure is tried
        // again after halting anew (an erase is idempotent).
        // ja: `--all` は MER の全消去か H417 の block 消去(page を回すより速い)。失敗は止め直して再試行。
        if args.range.is_none() && args.region.is_none() && chip_erases_at_once(family) {
            if let Err(why) = confirm_destructive(cli, "Erase the entire chip flash?") {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    why,
                    Some("pass --yes to confirm"),
                );
            }
            if ch32rv_flash::erase_plan::mass_erase_mode(family).is_none() && flash_bytes == 0 {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TargetNotInDb,
                    "the code flash size is not known for this chip id, so --all cannot be sized",
                    Some("erase a span with --range instead"),
                );
            }
            let mut last = None;
            for _ in 0..3 {
                if let Err(e) = t.halt() {
                    last = Some((
                        ErrorKind::AttachFailed,
                        format!("could not halt the target: {e}"),
                        Some(HALT_HINT),
                    ));
                    continue;
                }
                // The error comes back as text: its hint is taken while it is still typed.
                let mut hint = None;
                match t.with_flash_dm(|dm| {
                    chip_erase_ops(dm, family, flash_bytes).inspect_err(|e| hint = e.link_hint())
                }) {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) => {
                        last = Some((
                            ErrorKind::TransferFailed,
                            format!("erasing the chip failed: {e}"),
                            hint,
                        ))
                    }
                }
            }
            if let Some((kind, msg, hint)) = last {
                return fail(cli, CMD, kind, msg, hint);
            }
            if cli.json {
                let mut env = ResultEnvelope::success(CMD);
                env.result = Some(serde_json::json!({ "scope": "chip", "family": family }));
                return crate::print_envelope(&env);
            }
            println!("erased entire chip flash ({family})");
            return ExitCode::SUCCESS;
        }
        let (start, len, scope) = if let Some(r) = &args.range {
            match parse::range(r) {
                Ok((s, l)) => (s, l, "range"),
                Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
            }
        } else if let Some(region) = &args.region {
            match parse::resolve_region(region, flash_bytes, flash_bytes, None) {
                Ok((start, _)) if !(CODE_FLASH_START..0x1000_0000).contains(&start) => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::Usage,
                        "erase operates on the flash (code) region only",
                        Some("to erase a sub-range use --region code+<off>+<len> or --range"),
                    );
                }
                Ok((s, l)) => (s, l, "range"),
                Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
            }
        } else {
            if flash_bytes == 0 {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TargetNotInDb,
                    "the code flash size is not known for this chip id, so --all cannot be sized",
                    Some("erase a span with --range instead"),
                );
            }
            (CODE_FLASH_START, flash_bytes, "chip")
        };
        if len == 0 {
            return fail(cli, CMD, ErrorKind::Usage, "empty range", None);
        }
        if start % page != 0 || len % page != 0 {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!(
                    "range 0x{start:08x}+0x{len:x} is not aligned to the {page}-byte flash page"
                ),
                Some("align both the start and the length to the page size"),
            );
        }
        let pages = len / page;
        let end = start.saturating_add(len);
        if let Err(why) = confirm_destructive(
            cli,
            &format!("Erase {len} bytes ({pages} page(s)) at 0x{start:08x}..0x{end:08x}?"),
        ) {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                why,
                Some("pass --yes to confirm"),
            );
        }
        if let Err(e) = t.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target: {e}"),
                Some(HALT_HINT),
            );
        }
        // en: A page erase that fails is tried again after halting anew (an erase is idempotent):
        // on CH32L103 over OEP one in many stopped with a DMI error now and then. On a CH32H417
        // whose core 0 fails it, [`OnTarget::with_flash_dm`] runs it again through core 1.
        // ja: 失敗した page erase は、止め直してやり直す(消去は何度やっても同じ)。
        // A program in the pages kept runs on after this, with its own registers.
        let scratch = t.with_flash_dm(|dm| dm.save_scratch()).ok();
        for i in 0..pages {
            let addr = start + i * page;
            let mut last = None;
            for _ in 0..3 {
                let r = t.with_flash_dm(|dm| dm.flash_page_erase(addr, profile.mode));
                match r {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) => {
                        last = Some(e);
                        let _ = t.halt();
                    }
                }
            }
            if let Some(e) = last {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("erasing the flash page at 0x{addr:08x} failed: {e}"),
                    None,
                );
            }
        }
        if let Some(kept) = scratch {
            let _ = t.with_flash_dm(|dm| dm.restore_scratch(kept));
        }
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({
                "scope": scope,
                "addr": format!("0x{start:08x}"),
                "len": len,
                "pages": pages,
                "page_size": page,
                "family": family,
            }));
            crate::print_envelope(&env)
        } else {
            println!(
                "erased {pages} page(s) ({len} bytes) at 0x{start:08x}..0x{end:08x} ({family})"
            );
            ExitCode::SUCCESS
        }
    })
}

/// en: `erase --range <a+len|a..b>` / `--region code[+off+len]`: page-granular erase via the
/// direct FLASH controller (docs/cli.ja.md §4.1). Requires page alignment (fail-closed) since
/// erase is per-page. `code` resolves to the probe-reported code-flash window.
/// ja: `erase --range/--region` を FLASH controller の page 単位消去で実装。page 境界必須。
fn erase_range(cli: &Cli, args: &crate::args::EraseArgs) -> ExitCode {
    const CMD: &str = "erase";
    let mut session = match crate::cmd_probe::attach(cli, CMD) {
        Ok(s) => s,
        Err(c) => return c,
    };
    clear_stale_flash_mode(&mut session, true, &mut Vec::new());
    let family = session.attach.family_byte;
    let Some(profile) = ch32rv_flash::flash_controller_profile(family) else {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "range/region erase is not yet supported for {} (0x{family:02x})",
                session.family()
            ),
            Some(
                "verified so far: V20x/V30x, V003/CH641, V00x, X035/CH643, L103 (CH32V103 is a follow-up)",
            ),
        );
    };
    let page = profile.page_size;

    // Resolve (start, len) from --range or --region.
    let (start, len) = if let Some(r) = &args.range {
        match parse::range(r) {
            Ok(v) => v,
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        }
    } else if let Some(region) = &args.region {
        let flash_bytes = session.flash_capacity().0.unwrap_or(0);
        // erase is flash-only; pass flash_bytes for the SRAM size too so a `ram` spec still resolves
        // to a non-empty range and is then caught by the flash-window check below with a clear error.
        // erase rejects non-flash regions below, so the option base is irrelevant here.
        match parse::resolve_region(region, flash_bytes, flash_bytes, None) {
            // erase operates on flash pages only, so reject a non-flash region (e.g. ram/option).
            Ok((start, _)) if !(CODE_FLASH_START..0x1000_0000).contains(&start) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    "erase operates on the flash (code) region only",
                    Some("to erase a sub-range use --region code+<off>+<len> or --range"),
                );
            }
            Ok(v) => v,
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        }
    } else {
        return fail(cli, CMD, ErrorKind::Usage, "no --range or --region", None);
    };

    if len == 0 {
        return fail(cli, CMD, ErrorKind::Usage, "empty range", None);
    }
    // Erase is per-page: demand page alignment so we never silently wipe neighbours.
    if start % page != 0 || len % page != 0 {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!("range 0x{start:08x}+0x{len:x} is not aligned to the {page}-byte flash page"),
            Some("align both the start and the length to the page size"),
        );
    }
    let pages = len / page;
    let end = start.saturating_add(len);

    if let Err(why) = confirm_destructive(
        cli,
        &format!("Erase {len} bytes ({pages} page(s)) at 0x{start:08x}..0x{end:08x}?"),
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }

    if let Err(e) = session.dm().halt() {
        return fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("could not halt the target: {e}"),
            Some(HALT_HINT),
        );
    }
    let mode = profile.mode;
    let mut dm = session.dm();
    // A program in the pages kept runs on after this, with its own registers.
    let erased = dm
        .keeping_scratch(|dm| {
            (0..pages).try_for_each(|i| {
                let addr = start + i * page;
                dm.flash_page_erase(addr, mode).map_err(|e| (addr, e))
            })
        })
        .unwrap_or_else(|e| Err((start, e)));
    if let Err((addr, e)) = erased {
        return fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            format!("erasing the flash page at 0x{addr:08x} failed: {e}"),
            e.link_hint(),
        );
    }

    drop(dm);
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "scope": "range",
            "addr": format!("0x{start:08x}"),
            "len": len,
            "pages": pages,
            "page_size": page,
            "family": session.family(),
        }));
        crate::print_envelope(&env)
    } else {
        println!(
            "erased {pages} page(s) ({len} bytes) at 0x{start:08x}..0x{end:08x} ({})",
            session.family()
        );
        ExitCode::SUCCESS
    }
}

pub fn reset(cli: &Cli, args: &crate::args::ResetArgs) -> ExitCode {
    // An OEP probe (`oep://`, or a serial port no WCH-Link owns) takes the OEP path.
    match crate::oep::addr(cli, "reset") {
        Ok(Some(a)) => return crate::oep::reset(cli, args, &a),
        Ok(None) => {}
        Err(c) => return c,
    }
    const CMD: &str = "reset";
    let mut session = match crate::cmd_probe::attach(cli, CMD) {
        Ok(s) => s,
        Err(c) => return c,
    };
    if args.dm {
        // Reset the debug module only (no target reset).
        // Best-effort: DMCONTROL dmactive toggle is inside the DM layer's halt path; here we
        // just detach/re-attach which re-initializes the DM.
        let _ = session.link().detach_chip();
        let _ = session.link().attach_chip();
    } else if args.halt {
        // Reset and halt: soft reset, then halt immediately.
        session.leave_halted();
        if let Err(e) = session.link().soft_reset() {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("could not reset the target: {e}"),
                e.link_hint(),
            );
        }
        let mut dm = session.dm();
        if let Err(e) = dm.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target after resetting it: {e}"),
                Some(HALT_HINT),
            );
        }
    } else if let Err(msg) = soft_reset_and_run(&mut session) {
        return fail(cli, CMD, ErrorKind::TransferFailed, msg, None);
    }

    let mut running = None;
    if let Some(mode) = args.confirm_run
        && !args.halt
        && !args.dm
    {
        std::thread::sleep(Duration::from_millis(200));
        running = Some(confirm_run(&mut session, mode));
    }

    if cli.json {
        let mode = if args.dm {
            "dm"
        } else if args.halt {
            "halt"
        } else {
            "run"
        };
        let mut env = if running == Some(false) {
            ResultEnvelope::failure(
                CMD,
                ErrorKind::NotRunningAfterWrite,
                "target not running after reset",
            )
        } else {
            ResultEnvelope::success(CMD)
        };
        env.result = Some(serde_json::json!({ "mode": mode, "running": running }));
        crate::print_envelope(&env)
    } else {
        let what = if args.dm {
            "debug module reset"
        } else if args.halt {
            "reset and halted"
        } else {
            "reset, running"
        };
        println!("{what}");
        if running == Some(false) {
            eprintln!("ch32rv: error[not-running-after-write]: target not running after reset");
            return ErrorKind::NotRunningAfterWrite.exit_code().into();
        }
        ExitCode::SUCCESS
    }
}

/// The part as the summary line names it (the family when the id leaves several).
pub(crate) fn part_name(cli: &Cli, session: &mut Session) -> String {
    let family = session.family();
    crate::cmd_target::flashed_part(session.db(), session.attach.chip_id, cli.chip.as_deref())
        .map_or(family, |p| p.sku)
}

pub fn verify(cli: &Cli, args: &crate::args::VerifyArgs) -> ExitCode {
    const CMD: &str = "verify";
    let bytes = match std::fs::read(&args.file) {
        Ok(d) => d,
        Err(e) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("read {}: {e}", args.file.display()),
                None,
            );
        }
    };
    match crate::oep::addr(cli, CMD) {
        Ok(Some(a)) => return crate::oep::verify(cli, args, &bytes, &a),
        Ok(None) => {}
        Err(c) => return c,
    }
    let bin_offset = match &args.at {
        Some(s) => match parse::u32_addr(s) {
            Ok(a) => Some(a),
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        },
        None => None,
    };
    let mut session = match crate::cmd_probe::attach(cli, CMD) {
        Ok(s) => s,
        Err(c) => return c,
    };
    // Verify only reads the flash back, which needs nothing of the family (it used to be gated
    // on a write path, which left CH32H417 / CH32M030 out).
    let image = match parse_image(
        &bytes,
        args.format,
        &args.file,
        bin_offset,
        CODE_FLASH_START,
    ) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    if let Err(e) = session.dm().halt() {
        return fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("could not halt the target: {e}"),
            Some(HALT_HINT),
        );
    }
    if image
        .segments
        .iter()
        .any(|s| touches_code_flash(s.addr, s.data.len() as u32))
        && read_protected(&mut session)
    {
        let part = part_name(cli, &mut session);
        return protected_read_refusal(cli, CMD, &part);
    }
    for seg in &image.segments {
        // Fast bulk read via the WCH-Link; fall back to DMI word reads on error.
        let read = match session.link().read_mem(seg.addr, seg.data.len() as u32) {
            Ok(d) => Ok(d),
            Err(_) => session.dm().read_mem(seg.addr, seg.data.len() as u32),
        };
        match read {
            Ok(readback) => {
                if readback != seg.data {
                    let at = readback
                        .iter()
                        .zip(&seg.data)
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    if cli.json {
                        let env = ResultEnvelope::failure(
                            CMD,
                            ErrorKind::VerifyMismatch,
                            format!("mismatch at {:#010x}", seg.addr as usize + at),
                        );
                        return crate::print_envelope(&env);
                    }
                    eprintln!("verify: MISMATCH at {:#010x}", seg.addr as usize + at);
                    return ErrorKind::VerifyMismatch.exit_code().into();
                }
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("reading the flash back to verify it failed: {e}"),
                    e.link_hint(),
                );
            }
        }
    }
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({ "bytes": image.total_len(), "verified": true }));
        crate::print_envelope(&env)
    } else {
        println!("verify: OK ({} bytes match)", image.total_len());
        ExitCode::SUCCESS
    }
}

pub fn recover(cli: &Cli, args: &RecoverArgs) -> ExitCode {
    // en: power-off / nrst / unbrick are WCH-Link commands (its special erase, its power switch):
    // an OEP probe has neither, and says so rather than looking for a WCH-Link. The diagnosis,
    // auto and unprotect work through the Debug Module on either.
    // ja: power-off / nrst / unbrick は WCH-Link の命令(特殊消去、電源)なので OEP では断る。
    // en: `--image` is written only by an OEP probe's `--method nrst`; anywhere else it is refused.
    // ja: `--image` を書くのは OEP の `--method nrst` だけ。ほかでは断る。
    if args.image.is_some() {
        let oep_nrst = args.method == Some(RecoverMethod::Nrst)
            && match crate::oep::addr(cli, "recover") {
                Ok(a) => a.is_some_and(|a| !matches!(a, crate::oep::OepAddr::Wch(_))),
                Err(c) => return c,
            };
        if !oep_nrst {
            return fail(
                cli,
                "recover",
                ErrorKind::CapabilityUnsupported,
                "--image is written only by `--method nrst` on an OEP probe",
                Some("flash the image after the recovery: `ch32rv flash <FILE>`"),
            );
        }
    }
    if matches!(
        args.method,
        Some(RecoverMethod::PowerOff | RecoverMethod::Nrst | RecoverMethod::Unbrick)
    ) {
        match crate::oep::addr(cli, "recover") {
            Ok(Some(a)) if args.method == Some(RecoverMethod::Nrst) => {
                return recover_nrst_oep(cli, &a, args.image.as_deref());
            }
            Ok(Some(a))
                if args.method == Some(RecoverMethod::Unbrick)
                    && !matches!(a, crate::oep::OepAddr::Wch(_)) =>
            {
                return recover_unbrick_oep(cli, &a);
            }
            Ok(Some(_)) => {
                return fail(
                    cli,
                    "recover",
                    ErrorKind::CapabilityUnsupported,
                    "power-off uses a WCH-Link's own command; an OEP probe has none",
                    Some(
                        "on an OEP probe: `ch32rv recover` (diagnose), `--method unbrick`, `--method nrst`, `--method unprotect`, or `target protect off`",
                    ),
                );
            }
            Ok(None) => {}
            Err(c) => return c,
        }
    }
    match args.method {
        None => crate::cmd_recover::diagnose_only(cli),
        Some(RecoverMethod::Auto) => crate::cmd_recover::auto(cli),
        Some(m @ (RecoverMethod::PowerOff | RecoverMethod::Nrst)) => recover_special_erase(cli, m),
        Some(RecoverMethod::Unprotect) => recover_unprotect(cli),
        Some(RecoverMethod::Unbrick) => recover_unbrick(cli),
    }
}

/// en: `recover --method nrst` through an OEP probe: hold the port's NRST line (its label,
/// oep-spec host guide §5.3) through a halting attach, so the hart stops before the firmware runs
/// (that firmware may have turned the debug pins into GPIOs), then clear what keeps a normal flash
/// out: read protection (writing it off mass-erases), or else the whole code flash by page erases.
/// A stop away from the reset vector is reported: the NRST line may be unwired, or turned into a
/// GPIO by the option bytes (RST_MODE).
/// ja: OEP の probe での `recover --method nrst`。スロットの NRST の線(label)をかけながら止める
/// attach で、firmware が走る前に止め、保護を外す(全消去)か、code flash を page 消去する。
/// リセットベクタ以外で止まったら、NRST が配線されていないか RST_MODE で GPIO にされている可能性を言う。
fn recover_nrst_oep(
    cli: &Cli,
    a: &crate::oep::OepAddr,
    image_path: Option<&std::path::Path>,
) -> ExitCode {
    const CMD: &str = "recover";
    // The image to leave behind, read before anything is touched.
    let image = match image_path {
        Some(path) => match std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|b| {
                parse_image(
                    &b,
                    ch32rv_contract::policy::ImageFormat::Auto,
                    path,
                    None,
                    CODE_FLASH_START,
                )
                .map_err(|e| e.to_string())
            }) {
            Ok(i) => Some(i),
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    format!("--image {}: {e}", path.display()),
                    None,
                );
            }
        },
        None => None,
    };
    if let Err(why) = confirm_destructive(
        cli,
        "ERASE the target's code flash, attaching under its NRST line?",
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    crate::oep::with_attached_reset(cli, CMD, a, true, true, |x| {
        let stopped = x.halted_at;
        let mut warnings = Vec::new();
        if stopped != Some(0) {
            let at = stopped.map_or("(not halted)".to_owned(), |d| format!("0x{d:08x}"));
            warnings.push(format!(
                "the hart stopped at {at}, not at the reset vector: the NRST line may not be wired, or the option bytes may have turned it into a GPIO (RST_MODE)"
            ));
        }
        let family = x.family.clone().unwrap_or_else(|| "unknown".to_owned());
        let flash_bytes = known_flash_bytes(x.chip_id);
        let option_base = match crate::cmd_target::option_base(&family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None),
        };
        let mut t = crate::cmd_target::OnTarget::Oep(x);
        let protected = {
            let mut d = t.dtm();
            let mut dm = ch32rv_dmi::DebugModule::new(&mut d);
            let cur = match dm.read_mem(option_base, 16) {
                Ok(v) if v.len() == 16 => {
                    let mut c = [0u8; 16];
                    c.copy_from_slice(&v);
                    Some(c)
                }
                _ => None,
            };
            let protected = cur.is_none_or(|c| c[0] != 0xA5);
            if protected {
                let image = match cur.filter(crate::cmd_target::option_bytes_plausible) {
                    Some(c) => crate::cmd_target::unprotect_image(&c),
                    None => crate::cmd_target::BLANKET_FACTORY,
                };
                if let Err(e) = dm.flash_program_option_bytes(option_base, &image) {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("clearing read protection failed: {e}"),
                        None,
                    );
                }
            } else {
                let Some(profile) = ch32rv_flash::flash_controller_profile_for(&family) else {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::CapabilityUnsupported,
                        format!(
                            "erasing {family} through the FLASH controller is not supported yet"
                        ),
                        None,
                    );
                };
                if flash_bytes == 0 {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TargetNotInDb,
                        "the code flash size is not known for this chip id",
                        None,
                    );
                }
                // en: The reset vector's page first, so the firmware that kept the debugger out
                // no longer starts whatever happens next (a few tries: the DMI page erase was
                // seen to stop now and then on CH32L103 over OEP).
                // ja: 先にリセットベクタのページを消し、何があっても壊れた firmware が起動しない
                // ようにする(L103 で DMI の page erase が時々止まったので数回試す)。
                let mut first = Err(ch32rv_dmi::DmiError::OperationFailed("not tried".into()));
                for _ in 0..3 {
                    first = dm.flash_page_erase(CODE_FLASH_START, profile.mode);
                    if first.is_ok() {
                        break;
                    }
                }
                if let Err(e) = first {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("erasing the reset vector's page failed: {e}"),
                        None,
                    );
                }
            }
            protected
        };
        // en: The rest through the RAM loader, which erases and writes whole pages and reads
        // them back: the image given, else the erased word over the whole code flash.
        // ja: 残りは RAM loader で(ページを消して書き、読み返す)。イメージか、消去済みの値。
        if !protected
            && let Err(c) = fill_code_flash(cli, &mut t, &family, flash_bytes, image.as_ref())
        {
            return c;
        }
        t.system_reset();
        let how = match (protected, image.is_some()) {
            (true, _) => "read protection cleared (mass erase)",
            (false, true) => "image written",
            (false, false) => "code flash erased",
        };
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.warnings = warnings
                .iter()
                .map(|m| ch32rv_contract::Warning {
                    code: "nrst-not-at-reset-vector".to_owned(),
                    msg: m.clone(),
                })
                .collect();
            env.result = Some(serde_json::json!({
                "method": "nrst",
                "family": family,
                "stopped_at": stopped.map(|d| format!("0x{d:08x}")),
                "unprotected": protected,
                "erased": image.is_none(),
                "image": image.as_ref().map(|i| i.total_len()),
            }));
            crate::print_envelope(&env)
        } else {
            for w in &warnings {
                eprintln!("warning[nrst-not-at-reset-vector]: {w}");
            }
            println!("recover nrst: {how} on {family} (attached under NRST)");
            ExitCode::SUCCESS
        }
    })
}

/// en: The code flash size the DB has for a chip id (parts that share the id and the size count:
/// CH32M007G8R6 / R7), 0 when it does not know.
/// ja: DB にある code flash の大きさ。ID を共有する型番も、大きさが同じならその値。不明なら 0。
pub(crate) fn known_flash_bytes(chip_id: Option<u32>) -> u32 {
    chip_id
        .and_then(|id| {
            ch32rv_target::Db::builtin()
                .resolve_by_chip_id(id)
                .geometry()
        })
        .map_or(0, |(flash, _)| flash)
}

/// en: The last step of an OEP recovery, through the RAM loader (it erases, writes and reads back
/// whole pages): `image`, else the erased word over the whole code flash.
/// ja: OEP の復旧の最後。RAM loader で、イメージか、消去済みの値を code flash 全体に書く。
fn fill_code_flash(
    cli: &Cli,
    t: &mut crate::cmd_target::OnTarget<'_, '_>,
    family: &str,
    flash_bytes: u32,
    image: Option<&Image>,
) -> Result<(), ExitCode> {
    const CMD: &str = "recover";
    let Some(plan) = ch32rv_flash::loader::plan_for_family(family) else {
        return Err(fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!("the device DB has no loader plan for {family}"),
            None,
        ));
    };
    let segments = match image {
        Some(i) => i.segments.clone(),
        None => {
            let word = ch32rv_target::flash_geometry(family)
                .and_then(|g| g.erased_word)
                .unwrap_or(0xFFFF_FFFF);
            vec![ch32rv_flash::Segment {
                addr: CODE_FLASH_START,
                data: word.to_le_bytes().repeat(flash_bytes as usize / 4),
            }]
        }
    };
    let crate::cmd_target::OnTarget::Oep(x) = t else {
        unreachable!("an OEP connection");
    };
    crate::cmd_target::stop_dma(&mut x.t, family);
    ch32rv_flash::loader::program(&mut x.t, plan, &segments, &mut |_, _| {})
        .map(|_| ())
        .map_err(|e| {
            fail(
                cli,
                CMD,
                loader_error_kind(&e),
                format!("writing the code flash failed: {e}"),
                None,
            )
        })
}

/// en: `recover --method unbrick` through an OEP probe: for a chip that attaches but does not stay
/// halted, because what its flash starts with traps and resets it over and over (`cmderr 4`; FLASH
/// keys without effect). It is reset with the halt held throughout ([`HeldHalt`]), read protection
/// is cleared (mass erase) or every page of the code flash erased, all without letting the hart run:
/// neither a loader, nor the boot ROM a blank CH32H417 starts, which takes the FLASH keys itself
/// (`stayed locked after the unlock keys`, 2026-12-24). No NRST wire is needed.
/// ja: OEP の probe での `recover --method unbrick`。attach はできるが、flash の先頭が例外になって reset
/// を繰り返し、止めておけないチップ用。halt の要求を保ったまま reset し、保護を外すか code flash の
/// 全ページを消す。その間 hart は走らせない(loader も、空の H417 が起動して自分で FLASH のキーを使う
/// boot ROM も)。NRST の線は要らない。
///
/// [`HeldHalt`]: crate::cmd_target::HeldHalt
fn recover_unbrick_oep(cli: &Cli, a: &crate::oep::OepAddr) -> ExitCode {
    const CMD: &str = "recover";
    if let Err(why) = confirm_destructive(
        cli,
        "Unbrick this target? This ERASES ALL FLASH (and clears read protection if set).",
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    crate::oep::with_attached(cli, CMD, a, true, |x| {
        let family = x.family.clone().unwrap_or_else(|| "unknown".to_owned());
        let flash_bytes = known_flash_bytes(x.chip_id);
        let option_base = match crate::cmd_target::option_base(&family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None),
        };
        // Everything that can be refused is, before the first write.
        let Some(profile) = ch32rv_flash::flash_controller_profile_for(&family) else {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!("erasing {family} through the FLASH controller is not supported yet"),
                None,
            );
        };
        if flash_bytes == 0 {
            return fail(
                cli,
                CMD,
                ErrorKind::TargetNotInDb,
                "the code flash size is not known for this chip id",
                None,
            );
        }
        let mut t = crate::cmd_target::OnTarget::Oep(x);
        let first = (|| {
            let mut d = t.dtm();
            let mut held = crate::cmd_target::HeldHalt::reset(&mut d)?;
            crate::cmd_target::hold_watchdog(&mut ch32rv_dmi::DmTarget::new(&mut held), &family);
            let mut dm = ch32rv_dmi::DebugModule::new(&mut held);
            let v = dm.read_mem(option_base, 16)?;
            let cur = <[u8; 16]>::try_from(v.as_slice()).map_err(|_| {
                ch32rv_dmi::DmiError::OperationFailed("short read of the option bytes".into())
            })?;
            if cur[0] == 0xA5 {
                // The reset vector's page first: whatever happens next, the chip starts again.
                for page in (0..flash_bytes).step_by(profile.page_size as usize) {
                    dm.flash_page_erase(CODE_FLASH_START + page, profile.mode)?;
                }
                return Ok(false);
            }
            let image = if crate::cmd_target::option_bytes_plausible(&cur) {
                crate::cmd_target::unprotect_image(&cur)
            } else {
                crate::cmd_target::BLANKET_FACTORY
            };
            dm.flash_program_option_bytes(option_base, &image)?;
            Ok::<bool, ch32rv_dmi::DmiError>(true)
        })();
        let protected = match first {
            Ok(p) => p,
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("erasing the flash with the halt held failed: {e}"),
                    Some("with the probe wired to the target's NRST, try `--method nrst`"),
                );
            }
        };
        t.system_reset();
        if protected {
            if let Err((kind, msg)) = unprotected(&mut t, option_base) {
                return fail(
                    cli,
                    CMD,
                    kind,
                    msg,
                    Some("power-cycle the target, then run `ch32rv recover` to see its state"),
                );
            }
        } else {
            std::thread::sleep(Duration::from_millis(50));
            let word = ch32rv_target::flash_geometry(&family)
                .and_then(|g| g.erased_word)
                .unwrap_or(0xFFFF_FFFF)
                .to_le_bytes();
            let read = t
                .halt()
                .map_err(|e| e.to_string())
                .and_then(|()| t.read_mem(CODE_FLASH_START, flash_bytes));
            let _ = t.resume();
            let bad = match read {
                Ok(v) if v.len() == flash_bytes as usize => {
                    v.chunks(4).position(|c| c != word).map(|i| {
                        (
                            ErrorKind::VerifyMismatch,
                            format!(
                                "the flash is not blank after the erase, from 0x{:08x}",
                                CODE_FLASH_START + 4 * i as u32
                            ),
                        )
                    })
                }
                Ok(v) => Some((
                    ErrorKind::TransferFailed,
                    format!(
                        "{} of {flash_bytes} bytes came back to check the erase",
                        v.len()
                    ),
                )),
                Err(e) => Some((
                    ErrorKind::TransferFailed,
                    format!("the flash was erased but could not be read back: {e}"),
                )),
            };
            if let Some((kind, msg)) = bad {
                return fail(cli, CMD, kind, msg, Some("run the same command again"));
            }
        }
        let action = if protected {
            "read protection cleared (RDPR=0xA5, mass erase)"
        } else {
            "whole-chip erase"
        };
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({
                "method": "unbrick", "family": family, "protected": protected, "action": action,
            }));
            crate::print_envelope(&env)
        } else {
            println!("recover unbrick: {action} on {family}");
            println!("note: flash is now blank; re-flash your firmware");
            ExitCode::SUCCESS
        }
    })
}

/// en: `recover --method unprotect`: clear read protection by writing factory-default option bytes
/// (RDPR=0xA5). On a read-protected target this triggers the chip's mass erase, unbricking it. The
/// target must still attach over DMI (a fully-dead target needs power-off/nrst/unbrick instead).
/// ja: `recover --method unprotect`: 工場 option bytes(RDPR=0xA5)を書いて読み出し保護を解除。保護
/// 済み target ではこれが chip の mass erase を誘発して復旧する。attach は要る(完全死は power-off 等)。
pub(crate) fn recover_unprotect(cli: &Cli) -> ExitCode {
    const CMD: &str = "recover";
    if let Err(why) = confirm_destructive(
        cli,
        "Remove read protection? This ERASES ALL FLASH on a protected target.",
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    // On a WCH-Link session or an OEP connection alike (the Debug Module does the work).
    crate::cmd_target::on_target(cli, CMD, |t, family, db_family| {
        // The option block is not at the same address on every part (CH32M030: 0x1FFF_F300), so
        // take it from the device DB rather than assuming - writing factory bytes to the wrong
        // address would program arbitrary memory.
        let option_base = match crate::cmd_target::option_base(db_family) {
            Ok(b) => b,
            Err(msg) => return fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None),
        };
        if let Err(e) = t.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target: {e}"),
                Some(HALT_HINT),
            );
        }
        t.hold_watchdog(db_family);
        // Clear read protection without touching anything else the part carries: read the
        // current bytes and replace only RDPR. A blanket USER=0xff would repartition SRAM on
        // V20x/V307 (`RAM_CODE_MOD`) and change the NRST pin function on V003 (`RST_MODE`) -
        // neither is part of "remove read protection". A protected part may not hand its
        // option bytes back, so fall back to the blanket image and say so.
        let cur = t
            .read_mem(option_base, 16)
            .ok()
            .and_then(|v| <[u8; 16]>::try_from(v.as_slice()).ok())
            .filter(crate::cmd_target::option_bytes_plausible);
        let preserved = cur.is_some();
        let image = match &cur {
            Some(cur) => crate::cmd_target::unprotect_image(cur),
            None => crate::cmd_target::BLANKET_FACTORY,
        };
        if !preserved {
            crate::warn(
                "option-defaults",
                "the target's current option bytes could not be read back, so family-specific USER bits (SRAM split, NRST mode) are set to 0xff rather than preserved",
            );
        }
        if let Err(e) = t.with_flash_dm(|dm| dm.flash_program_option_bytes(option_base, &image)) {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("writing option bytes failed: {e}"),
                None,
            );
        }
        // Apply the option change with a system reset, then see that it took.
        t.system_reset();
        if let Err((kind, msg)) = unprotected(t, option_base) {
            return fail(
                cli,
                CMD,
                kind,
                msg,
                Some("power-cycle the target, then run `ch32rv recover` to see its state"),
            );
        }
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({
                "method": "unprotect", "family": family, "preserved_user_bits": preserved, "verified": true, "note": "read protection cleared (RDPR=0xA5)",
            }));
            crate::print_envelope(&env)
        } else {
            println!("recover unprotect: read protection cleared (RDPR=0xA5) on {family}");
            println!("note: a protected target is mass-erased; re-flash your firmware");
            ExitCode::SUCCESS
        }
    })
}

/// en: After the option write and its reset: RDPR read back as 0xA5, tried for 3 s (the mass erase
/// may still hold the bus). The write itself reports no error when the keys were ignored. The
/// target runs on afterwards.
/// ja: 書いて reset した後、RDPR が 0xA5 と読めるのを確かめる(全消去が残っていることがあるので 3 秒まで
/// 読み直す)。キーが効いていなくても、書き込み自体は誤りを返さないことがある。
fn unprotected(
    t: &mut crate::cmd_target::OnTarget<'_, '_>,
    option_base: u32,
) -> Result<(), (ErrorKind, String)> {
    let until = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let rdpr = match t.halt() {
            Ok(()) => t.read_mem(option_base, 4).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        let done = matches!(&rdpr, Ok(v) if v.first() == Some(&0xA5));
        if done || std::time::Instant::now() >= until {
            let _ = t.resume();
            return match rdpr {
                _ if done => Ok(()),
                Ok(v) => Err((
                    ErrorKind::VerifyMismatch,
                    format!(
                        "the write did not take: RDPR reads 0x{:02x} after it, not 0xa5 - the target is still read-protected",
                        v.first().copied().unwrap_or(0)
                    ),
                )),
                Err(e) => Err((
                    ErrorKind::TransferFailed,
                    format!(
                        "the option bytes were written but could not be read back, so it is not known whether read protection is off: {e}"
                    ),
                )),
            };
        }
    }
}

/// en: `recover --method unbrick`: attach-based escalation. Attaches the target, then clears
/// whatever keeps it from a normal flash - read protection (write factory option bytes, which
/// triggers the chip's mass erase) if set, otherwise a whole-chip erase - and applies it with a
/// reset. A target that cannot attach at all (its app repurposed SWDIO/SWCLK) is beyond this:
/// point the user at the no-attach `--method power-off --chip <family>` instead.
/// ja: `recover --method unbrick`: attach ベースのエスカレーション復旧。attach して、通常 flash を
/// 妨げているもの(保護 ON なら工場 option bytes 書込=mass erase、そうでなければ chip erase)を
/// クリアし reset で反映。全く attach できない target(app が SWD ピンを転用)は対象外で、非 attach の
/// `--method power-off --chip <family>` を案内する。
fn recover_unbrick(cli: &Cli) -> ExitCode {
    const CMD: &str = "recover";
    if let Err(why) = confirm_destructive(
        cli,
        "Unbrick this target? This ERASES ALL FLASH (and clears read protection if set).",
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    // Quiet attach: on failure give the tailored "use power-off" hint rather than a generic error.
    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    if entry.mode != ch32rv_contract::ProbeMode::Riscv {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "probe is in {} mode; this needs RISC-V mode",
                mode_str(entry.mode)
            ),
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
        Err(_) => {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                "unbrick needs the target to attach over DMI, but attach failed",
                Some(
                    "if the app sleeps or repurposed SWDIO/SWCLK: retry with --attach-wait 10 and press the target's RESET while it waits, or use recover --method power-off --chip <family>",
                ),
            );
        }
    };
    let family = session.family();
    // Per-family option-byte block base from the device DB (not universal: CH32M030 uses
    // 0x1FFF_F300), used for both the RDPR probe and the factory write below.
    let db_family = crate::cmd_target::db_family_of(&mut session);
    let option_base = match crate::cmd_target::option_base(&db_family) {
        Ok(b) => b,
        Err(msg) => return fail(cli, CMD, ErrorKind::CapabilityUnsupported, msg, None),
    };

    // Decide and apply under a halted hart: read protection off -> chip erase; on -> factory
    // option bytes (mass erase). Scope the DM borrow so we can reach the probe afterwards.
    let protected;
    {
        let mut dm = session.dm();
        if let Err(e) = dm.halt() {
            return fail(
                cli,
                CMD,
                ErrorKind::AttachFailed,
                format!("could not halt the target: {e}"),
                Some(HALT_HINT),
            );
        }
        // Option byte 0 (RDPR) at the family's option base; 0xA5 = read protection disabled.
        protected = match dm.read_mem(option_base, 1) {
            Ok(b) => b.first().copied() != Some(0xA5),
            Err(_) => false,
        };
        // Same reasoning as `--method unprotect`: keep every USER bit the part carries.
        let image = match dm.read_mem(option_base, 16) {
            Ok(v) if v.len() == 16 => {
                let mut cur = [0u8; 16];
                cur.copy_from_slice(&v);
                if crate::cmd_target::option_bytes_plausible(&cur) {
                    crate::cmd_target::unprotect_image(&cur)
                } else {
                    crate::cmd_target::BLANKET_FACTORY
                }
            }
            _ => crate::cmd_target::BLANKET_FACTORY,
        };
        if protected && let Err(e) = dm.flash_program_option_bytes(option_base, &image) {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("clearing read protection failed: {e}"),
                None,
            );
        }
    }
    let action = if protected {
        "read protection cleared (RDPR=0xA5, mass erase)"
    } else {
        // en: Attach afresh first, as `erase --all` erases straight after its attach. A WCH-Link
        // (CH549) fw 2.12 on a CH32V103 left the chip erase unanswered (timeout, then a stalled
        // endpoint until a replug) after the halt and option-byte reads above (2026-10-30).
        // ja: `erase --all` と同じく attach し直してから消す。上の halt と option byte の読み出しの
        // 後だと、WCH-Link(CH549)fw 2.12 + V103 で chip erase が返らなかった。
        let link = session.link();
        let _ = link.detach_chip();
        if let Err(e) = link.attach_chip() {
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("erasing the chip failed: {e}"),
                None,
            );
        }
        if let Err((kind, msg, _)) = link_chip_erase(&mut session) {
            return fail(cli, CMD, kind, msg, None);
        }
        "whole-chip erase"
    };
    // Apply (a protection change needs a system reset; a plain erase just re-runs blank flash).
    let _ = session.link().soft_reset();
    if protected
        && let Err((kind, msg)) = unprotected(
            &mut crate::cmd_target::OnTarget::Wch(&mut session),
            option_base,
        )
    {
        return fail(
            cli,
            CMD,
            kind,
            msg,
            Some("power-cycle the target, then run `ch32rv recover` to see its state"),
        );
    }

    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "method": "unbrick", "family": family, "protected": protected, "action": action,
        }));
        crate::print_envelope(&env)
    } else {
        println!("recover unbrick: {action} on {family}");
        println!("note: flash is now blank; re-flash your firmware");
        ExitCode::SUCCESS
    }
}

/// en: "Clear All Code Flash - By Power off / RST pin". Does NOT attach the target first
/// (the point is to recover a target you cannot attach). Needs `--chip` to know the family
/// byte, since we cannot read it without attaching.
/// ja: 「Clear All Code Flash」。attach しない(attach できない target の復旧が目的)。
/// family byte を読めないため `--chip` が要る。
pub(crate) fn recover_special_erase(cli: &Cli, method: RecoverMethod) -> ExitCode {
    const CMD: &str = "recover";
    let Some(chip) = cli.chip.as_deref() else {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "special erase needs --chip <family> (the target cannot be probed for it)",
            Some("e.g. --chip CH32V203 or the family name; see `ch32rv db list`"),
        );
    };
    let Some(family_byte) = family_byte_from_name(chip) else {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!("unknown --chip `{chip}` for special erase (family not recognized)"),
            None,
        );
    };
    // en: The special erase is the WCH-Link's own command, keyed by the family byte. It answers
    // `0x0f` when the erase took and `0x00` when it did not, so every family whose byte is known
    // may try it. It used to be gated on wlink's stub table, which was never a measurement (the
    // only one is X035's `0x0f`, wch-protocols pc-to-link §11; pc-to-link §7 found the "power-off" does not
    // cut 3V3 at all) and left CH32H417 and the newer parts out. A family not seen confirming is
    // reported as unconfirmed below.
    // ja: 特殊消去は WCH-Link 自身の命令(family byte で指定)。効けば `0x0f`、効かなければ `0x00`
    // を返すので、family byte の分かるすべての family で試せる。以前は wlink の stub 表で絞っていた
    // が、実測の裏付けは無かった(X035 の `0x0f` だけ。pc-to-link §7 では「電源断」で 3V3 は切れていない)。
    // en: Measured to do harm on a CH32H417 (2026-10-20, WCH-LinkE 2.22): the Link's own erase
    // routine for it left half-erased words in the code flash and rewrote the option bytes (USER
    // 0xff -> 0x3f, dropping USB / USART download; DATA and WRP left at the erased 0xe339). An
    // attach under reset reaches such a chip without it.
    // ja: H417 では実害を確かめた(LinkE の消去が code flash に消え残りを作り、option byte の USER /
    // DATA / WRP を崩した)。reset を押さえた attach で代わりに届く。
    if family_byte == 0xC6 {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "the WCH-Link's special erase damages a {chip}: it leaves half-erased flash and rewrites the option bytes"
            ),
            Some(
                "attach under reset instead (RST wired to NRST) and let ch32rv erase: `--connect-under-reset flash <image>` or `--connect-under-reset erase --range <a>..<b>`",
            ),
        );
    }
    if !params_for_family(family_byte).is_some_and(|p| p.supports_special_erase) {
        crate::warn(
            "special-erase-untried",
            format!(
                "the special erase has not been seen working on {chip} here; the probe's answer tells"
            ),
        );
    }

    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    // Only LinkE/LinkW implement the "power-off" special erase.
    let mut link = match ch32rv_wchlink::WchLink::open(&entry.dev) {
        Ok(l) => l,
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
    };
    link.set_timeout(Duration::from_millis(
        cli.timeout.map(|s| s * 1000).unwrap_or(5000),
    ));

    let variant = link.probe_info().ok().map(|i| i.variant);
    let power_capable = matches!(
        variant,
        Some(ch32rv_wchlink::Variant::LinkE) | Some(ch32rv_wchlink::Variant::LinkW)
    );
    if method == RecoverMethod::PowerOff && !power_capable {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            "only WCH-LinkE / LinkW implement the power-off special erase",
            Some("use --method nrst with the RST pin wired, or a LinkE/LinkW probe"),
        );
    }

    // en: The probe answers `0x0f` when the erase took and `0x00` when it did not: on a CH32X035
    // the first attempt after the target stopped answering has come back `0x00` (~2.1 s) with the
    // flash untouched, and the second `0x0f` (~0.2 s) with it erased (wch-protocols pc-to-link §11;
    // pc-to-link §11 got `0x0f` first time). A `0x00` is an attempt that did not get the halt; in the stopped
    // state a reset without a power loss follows and the next attempt erases (pc-to-link §7) - so repeat
    // on `0x00`. Other families' answers are not recorded, so a run that never sees `0x0f` is
    // reported as unconfirmed rather than failed.
    // ja: probe は消えたら `0x0f`、消えていなければ `0x00` を返す(X035 で 1 回目が `00`、2 回目
    // `0f`。pc-to-link §11)。`00` なら繰り返す。他 family の応答は未記録なので、`0f` が一度も来なくても
    // 失敗ではなく「未確認」として報告する。
    const ATTEMPTS: usize = 3;
    let mut answers: Vec<u8> = Vec::new();
    for _ in 0..ATTEMPTS {
        let res = match method {
            RecoverMethod::PowerOff => link.erase_code_flash_by_power_off(family_byte),
            RecoverMethod::Nrst => link.erase_code_flash_by_rst(family_byte),
            _ => unreachable!(),
        };
        match res {
            Ok(b) => {
                answers.push(b);
                if b != 0x00 {
                    break;
                }
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("special erase failed: {e}"),
                    None,
                );
            }
        }
    }
    let confirmed = answers.last() == Some(&0x0f);
    let answers_hex: Vec<String> = answers.iter().map(|b| format!("0x{b:02x}")).collect();

    // en: The special erase leaves the probe holding a stale (corrupted) readback of the target;
    // clear it so a follow-up attach/read is clean (board-identify's re-detect recovery).
    // ja: 特殊消去の後は probe が壊れ読み値を保持するため、redetect でクリアして次の attach を綺麗にする。
    let _ = link.redetect_chip();
    let _ = link.detach_chip();

    let mut warnings = Vec::new();
    if !confirmed {
        warnings.push(Warning {
            code: "special-erase-unconfirmed".to_owned(),
            msg: format!(
                "the probe did not confirm the erase (answers: {}; 0x0f is the confirmation seen on CH32X035): check with `ch32rv read --blank-check`",
                answers_hex.join(" ")
            ),
        });
    }
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.warnings = warnings;
        env.result = Some(serde_json::json!({
            "method": method.as_str(), "family": chip, "attempts": answers.len(),
            "answers": answers_hex, "confirmed": confirmed,
        }));
        crate::print_envelope(&env)
    } else {
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        println!(
            "special erase ({}) issued for {chip}: {} attempt(s), probe answered {}",
            method.as_str(),
            answers.len(),
            answers_hex.join(" ")
        );
        if confirmed {
            println!("the target code flash is cleared; re-flash normally now");
        } else {
            println!(
                "the erase is not confirmed; check with `ch32rv read --blank-check` before re-flashing"
            );
        }
        ExitCode::SUCCESS
    }
}

/// en: Map a --chip name to its AttachChip family byte (interim; the DB will replace this).
/// ja: --chip 名を AttachChip family byte へ(暫定。将来は DB)。
pub(crate) fn family_byte_from_name(name: &str) -> Option<u8> {
    let n = name.to_ascii_uppercase();
    let n = n.strip_prefix("CH32").unwrap_or(&n);
    Some(match n {
        s if s.starts_with("V103") => 0x01,
        s if s.starts_with("V205") || s.starts_with("V203CC") => 0xCE,
        s if s.starts_with("V20") => 0x05,
        s if s.starts_with("V30") || s.starts_with("V317") => 0x06,
        s if s.starts_with("V003") => 0x09,
        s if s.starts_with("V00") => 0x4E,
        s if s.starts_with("X03") || s.starts_with("X035") => 0x0D,
        s if s.starts_with("X315") || s.starts_with("X305") => 0xE6,
        s if s.starts_with("L103") => 0x0E,
        s if s.starts_with("643") || s.starts_with("CH643") => 0x0C,
        s if s.starts_with("641") || s.starts_with("CH641") => 0x49,
        s if s.starts_with("H4") => 0xC6,
        // Measured 2026-10-10 (WCH-LinkE 2.22 AttachChip on a CH32V407 and a CH32M030).
        s if s.starts_with("V40") => 0xA6,
        s if s.starts_with("M03") => 0x8E,
        _ => return None,
    })
}

/// en: The error kind of a RAM-loader failure: only a page that still differs after rewriting is
/// a verify mismatch; the probe or its transport failing is a transfer failure (a broker that went
/// away is not a corrupted write), a protect error is the target's protection.
/// ja: RAM loader の失敗の種別。書き直しても違う page だけが verify-mismatch。probe や transport の
/// 失敗は transfer の失敗(ブローカーが消えたのは書き込みの破損ではない)、書き込み保護は target の保護。
pub(crate) fn loader_error_kind(e: &ch32rv_flash::loader::LoaderError) -> ErrorKind {
    use ch32rv_flash::loader::LoaderError as L;
    match e {
        L::Verify { .. } => ErrorKind::VerifyMismatch,
        L::WriteProtected { .. } | L::StillLocked(_) => ErrorKind::TargetProtected,
        L::Probe(d) => crate::source::dmi_error_kind(d),
        _ => ErrorKind::TransferFailed,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_flash_size_of_a_chip_id() {
        use super::known_flash_bytes as k;
        // CH32H417QEU6 / QFU6; CH32M007G8R6 and R7 share an ID and the size.
        assert_eq!(k(Some(0x4170_053d)), 960 * 1024);
        assert_eq!(k(Some(0x4170_060d)), 1984 * 1024);
        assert_eq!(k(Some(0x0070_0800)), 62 * 1024);
        assert_eq!(k(Some(0xdead_beef)), 0);
        assert_eq!(k(None), 0);
    }

    #[test]
    fn a_write_after_a_reset_halt_suggests_before_halt() {
        use super::{BEFORE_HALT_HINT, LINK_HINT, with_before_halt_hint as h};
        use ch32rv_contract::ErrorKind as K;
        assert_eq!(
            h(false, K::TransferFailed, Some(LINK_HINT)).as_deref(),
            Some(LINK_HINT)
        );
        assert_eq!(h(false, K::VerifyMismatch, None), None);
        assert_eq!(
            h(true, K::VerifyMismatch, None).as_deref(),
            Some(BEFORE_HALT_HINT)
        );
        assert_eq!(
            h(true, K::TransferFailed, Some(LINK_HINT)),
            Some(format!("{LINK_HINT}; {BEFORE_HALT_HINT}"))
        );
        // A protected target refuses whatever the reset did.
        assert_eq!(h(true, K::TargetProtected, None), None);
    }

    #[test]
    fn a_pc_runs_the_image_where_the_part_puts_it() {
        use super::pc_runs_the_image as runs;
        assert!(super::at_reset_vector(0) && super::at_reset_vector(0x0800_0000));
        assert!(!super::at_reset_vector(4) && !super::at_reset_vector(0x2000_0000));
        // Past 128 KiB on a big part (V307: 288 KiB of zero-wait flash).
        assert!(runs(0x0003_0000, 288 * 1024, false));
        assert!(runs(0x0803_0000, 288 * 1024, false));
        // A CH32H417 runs its code from RAM_CODE; elsewhere in SRAM is a stub or the loader.
        assert!(runs(0x2010_03b0, 960 * 1024, true));
        assert!(runs(0x200a_1840, 960 * 1024, true));
        assert!(!runs(0x200c_0000, 960 * 1024, true));
        assert!(!runs(0x2012_0004, 960 * 1024, true));
        assert!(!runs(0x2010_03b0, 64 * 1024, false));
    }

    #[test]
    fn v205_names_use_the_measured_family_byte() {
        for name in ["CH32V205", "CH32V205RCT6", "ch32v205cct6", "CH32V203CCT6"] {
            assert_eq!(super::family_byte_from_name(name), Some(0xce), "{name}");
        }
        assert_eq!(super::family_byte_from_name("CH32V203C8T6"), Some(0x05));
        assert_eq!(super::family_byte_from_name("CH32V208RBT6"), Some(0x05));
        assert_eq!(super::family_byte_from_name("CH32X315MCU6"), Some(0xe6));
        assert_eq!(super::family_byte_from_name("CH32X305RCT6"), Some(0xe6));
    }
    /// en: What the RAM-loader paths do is accepted (what the Arduino recipes pass, the erase and
    /// verify that match the loader); what they would ignore is listed for refusal.
    /// ja: loader の経路がすることは受け、無視することになるものは断る一覧に入る。
    #[test]
    #[allow(clippy::expect_used, clippy::unreachable)]
    fn loader_paths_refuse_only_what_they_would_ignore() {
        use clap::Parser;
        let parse = |extra: &[&str]| {
            let mut argv = vec!["ch32rv", "flash", "a.elf"];
            argv.extend_from_slice(extra);
            crate::args::Cli::try_parse_from(argv).expect("parses")
        };
        let flash_of = |cli: &crate::args::Cli| match &cli.command {
            crate::args::Command::Flash(a) => (super::loader_refusals(a), {
                crate::oep::flash_refusals(cli, a)
            }),
            _ => unreachable!(),
        };
        // The Arduino recipe's flags, and the values that say what the loader does.
        for ok in [
            &[
                "--format",
                "elf",
                "--reset",
                "run",
                "--confirm-run",
                "--progress",
                "none",
            ][..],
            &[
                "--erase",
                "sector",
                "--verify",
                "readback",
                "--restore-unwritten",
            ][..],
            &["--erase", "keep-store", "--preverify", "--reset", "none"][..],
            // chip: a mass erase over the DM first (a family without one is refused after attach).
            &["--erase", "chip"][..],
        ] {
            let cli = parse(ok);
            let (loader, oep) = flash_of(&cli);
            assert!(loader.is_empty(), "{ok:?}: {loader:?}");
            assert!(oep.is_empty(), "{ok:?}: {oep:?}");
        }
        let cli = parse(&["--erase", "none", "--verify", "none", "--sdi", "on"]);
        assert_eq!(flash_of(&cli).0, ["--erase none", "--verify none", "--sdi"]);
        let cli = parse(&["--erase", "none", "--monitor", "dmdata"]);
        assert_eq!(flash_of(&cli).0, ["--erase none", "--monitor"]);
        let cli = crate::args::Cli::try_parse_from([
            "ch32rv",
            "--connect-under-reset",
            "--attach-wait",
            "5",
            "flash",
            "a.elf",
            "--reset",
            "halt",
            "--repeat",
        ])
        .expect("parses");
        assert_eq!(
            flash_of(&cli).1,
            ["--attach-wait", "--reset halt", "--repeat"]
        );
        // Values no path implements are not accepted at all.
        for gone in [&["--verify", "crc"][..], &["--region", "system"][..]] {
            assert!(
                crate::args::Cli::try_parse_from(["ch32rv", "flash", "a.elf"].iter().chain(gone))
                    .is_err(),
                "{gone:?}"
            );
        }
        assert!(
            crate::args::Cli::try_parse_from(["ch32rv", "verify", "a.elf", "--region", "code"])
                .is_err()
        );
    }

    use super::{
        EraseReport, Segment, covered_pages, loader_erase_report, overlay_page, store_json,
    };
    use ch32rv_contract::policy::EraseMode;

    #[test]
    fn keep_store_reports_the_store() {
        let st = ch32rv_flash::StoreRegion {
            addr: 0x0803_f000,
            len: 4096,
        };
        let v = store_json(Some(st), "restored");
        assert_eq!(v["address"], "0x0803f000");
        assert_eq!(v["bytes"], 4096);
        assert_eq!(v["method"], "restored");
        // A chip erase over an all-erased STORE writes nothing back.
        assert_eq!(store_json(Some(st), "blank")["method"], "blank");
        // No STORE in the image: none-present, whatever the path did.
        assert_eq!(store_json(None, "untouched")["method"], "none-present");
        let r = EraseReport {
            scope: "keep-store",
            store: Some(v),
        };
        assert_eq!(
            r.human(),
            "keep-store (STORE 4096 B at 0x0803f000 restored)"
        );
    }

    #[test]
    fn loader_paths_report_the_requested_scope() {
        // A bin names no STORE: keep-store reports none-present; other modes report no store.
        let (scope, store) = loader_erase_report(EraseMode::KeepStore, &[0xff; 16]);
        assert_eq!(scope, "keep-store");
        assert_eq!(
            store.map(|s| s["method"].clone()),
            Some("none-present".into())
        );
        assert_eq!(
            loader_erase_report(EraseMode::Chip, &[0xff; 16]),
            ("chip", None)
        );
        assert_eq!(
            loader_erase_report(EraseMode::Sector, &[0xff; 16]),
            ("sector", None)
        );
    }

    // en: The pages a sector erase must clear for a given image layout.
    fn pages(segs: &[(u32, u32)], page: u32) -> Vec<u32> {
        covered_pages(segs.iter().copied(), page)
            .into_iter()
            .collect()
    }

    fn seg(addr: u32, data: &[u8]) -> Segment {
        Segment {
            addr,
            data: data.to_vec(),
        }
    }

    #[test]
    fn single_aligned_segment_one_page() {
        // A 256-byte segment exactly on a page boundary touches exactly one 256-byte page.
        assert_eq!(pages(&[(0x0800_ff00, 256)], 256), vec![0x0800_ff00]);
    }

    #[test]
    fn segment_spanning_two_pages() {
        // 260 bytes at a page start spills 4 bytes into the next page -> two pages.
        assert_eq!(
            pages(&[(0x0800_0000, 260)], 256),
            vec![0x0800_0000, 0x0800_0100]
        );
    }

    #[test]
    fn unaligned_start_pulls_in_whole_first_page() {
        // Starting mid-page erases from that page's base, not the segment's address.
        assert_eq!(
            pages(&[(0x0800_0080, 256)], 256),
            vec![0x0800_0000, 0x0800_0100]
        );
    }

    #[test]
    fn segments_sharing_a_page_collapse() {
        // Two segments in the same page must not produce a duplicate erase of that page.
        assert_eq!(
            pages(&[(0x0800_0000, 16), (0x0800_0040, 16)], 256),
            vec![0x0800_0000]
        );
    }

    #[test]
    fn full_image_covers_every_page() {
        // A 1 KiB image at the code base covers four 256-byte pages, contiguous and sorted.
        assert_eq!(
            pages(&[(0x0800_0000, 1024)], 256),
            vec![0x0800_0000, 0x0800_0100, 0x0800_0200, 0x0800_0300]
        );
    }

    #[test]
    fn honours_a_128_byte_page_size() {
        // V103 uses 128-byte pages; a 256-byte segment then spans two pages.
        assert_eq!(
            pages(&[(0x0800_0000, 256)], 128),
            vec![0x0800_0000, 0x0800_0080]
        );
    }

    // --- overlay_page (restore-unwritten merge) ---

    #[test]
    fn overlay_writes_only_the_segment_span() {
        // A page pre-read as all-0xff, image writes 4 bytes at the start -> rest stays 0xff.
        let mut page = vec![0xff_u8; 8];
        overlay_page(0x0800_0000, &mut page, &[seg(0x0800_0000, &[1, 2, 3, 4])]);
        assert_eq!(page, [1, 2, 3, 4, 0xff, 0xff, 0xff, 0xff]);
    }

    #[test]
    fn overlay_preserves_pre_read_bytes_outside_the_image() {
        // The unwritten-byte-preservation case: original content survives where the image is absent.
        let mut page = vec![0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7];
        overlay_page(0x0800_0000, &mut page, &[seg(0x0800_0002, &[0xBB, 0xCC])]);
        assert_eq!(page, [0xA0, 0xA1, 0xBB, 0xCC, 0xA4, 0xA5, 0xA6, 0xA7]);
    }

    #[test]
    fn overlay_clips_a_segment_to_the_page() {
        // A segment that starts before and ends after the page only writes the in-page slice.
        // page covers [0x100, 0x108); segment covers [0x0FE, 0x106) -> writes page[0..6].
        let mut page = vec![0u8; 8];
        overlay_page(
            0x0800_0100,
            &mut page,
            &[seg(0x0800_00fe, &[10, 11, 12, 13, 14, 15, 16, 17])],
        );
        // segment bytes at offsets 2..8 land in the page (0x100-0x0FE = 2).
        assert_eq!(page, [12, 13, 14, 15, 16, 17, 0, 0]);
    }

    #[test]
    fn overlay_ignores_a_segment_in_another_page() {
        // A segment entirely outside the page leaves it untouched.
        let mut page = vec![0x55_u8; 4];
        overlay_page(0x0800_0000, &mut page, &[seg(0x0800_1000, &[1, 2, 3, 4])]);
        assert_eq!(page, [0x55, 0x55, 0x55, 0x55]);
    }
}
