//! en: `flash` of an image that lies in the BOOT area (system memory): a bootloader of one's own in
//! place of the factory one (rv003usb, the UIAPduino's, WCH's USART_IAP generation A). It goes
//! through the Debug Module's FLASH-controller page erase / program with FLASH_BOOT_MODEKEYR
//! unlocked as well, on a WCH-Link and an OEP probe alike; the bytes of a covered page outside the
//! image are kept. A CH32H417's is only filled where it is erased ([`fill_erased`]). Where the BOOT area is: [`ch32rv_flash::boot_areas`].
//! ja: BOOT 領域(system memory)に入る image の `flash`。工場の bootloader の代わりに自作のものを置く。
//! DM の FLASH controller の page 消去と書き込みを、BOOT_MODEKEYR も外して行う(WCH-Link と OEP の
//! どちらでも)。覆う page の image の外の byte は残す。

use std::process::ExitCode;

use ch32rv_contract::policy::{EraseMode, ResetPolicy, VerifyMode};
use ch32rv_contract::{ErrorKind, ResultEnvelope, Warning};
use ch32rv_flash::{BootArea, Image, Segment};

use crate::args::{Cli, FlashArgs};
use crate::cmd_flash::{covered_pages, overlay_page, refuse_flags};
use crate::cmd_probe::fail;
use crate::cmd_target::OnTarget;

const CMD: &str = "flash";

/// en: Where every BOOT area of the CH32 families lies (0x1FFF0000 .. 0x1FFFF780): an image with a
/// segment here is meant for a BOOT area, whatever the family turns out to be.
/// ja: どの family の BOOT 領域もこの範囲に入る。ここに segment があれば BOOT 領域向けの image。
const SYSTEM_SPAN: std::ops::Range<u32> = 0x1FF0_0000..0x2000_0000;

/// en: Whether the image is for a BOOT area: every segment in the system span. No for one for code
/// flash (the ordinary path) or none at all; an image with both is refused (exit 2) - the two are
/// written by separate commands.
/// ja: BOOT 領域向けの image か。code flash 向けや、読めない image なら違う。両方を持つ image は断る。
pub(crate) fn for_boot_area(cli: &Cli, image: Option<&Image>) -> Result<bool, ExitCode> {
    let Some(image) = image else {
        return Ok(false);
    };
    let n = image
        .segments
        .iter()
        .filter(|s| SYSTEM_SPAN.contains(&s.addr))
        .count();
    if n != 0 && n != image.segments.len() {
        return Err(fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "the image has segments both in the BOOT area (system memory) and elsewhere",
            Some("write the bootloader and the application as two images, one `flash` each"),
        ));
    }
    Ok(n != 0)
}

/// en: The flags this path cannot honour. It always erases the pages it writes and keeps their
/// bytes outside the image (so `--erase sector|keep-store` and `--restore-unwritten` are what it
/// does anyway). `--confirm-run` is not checked but not refused either, as on the WCH-Link loader
/// path (the Arduino recipes always pass it).
/// ja: この道で守れないフラグ。書く page は必ず消し、image の外の byte は残す。
fn refusals(args: &FlashArgs) -> Vec<String> {
    let mut out = Vec::new();
    match args.erase {
        EraseMode::Chip => out.push("--erase chip".to_owned()),
        EraseMode::None => out.push("--erase none".to_owned()),
        EraseMode::Sector | EraseMode::KeepStore => {}
    }
    for (on, name) in [
        (args.unprotect, "--unprotect"),
        (args.preverify, "--preverify"),
        (args.sdi.is_some(), "--sdi"),
        (args.monitor.is_some(), "--monitor"),
        (args.repeat, "--repeat"),
    ] {
        if on {
            out.push(name.to_owned());
        }
    }
    out
}

/// en: Write `image` into the BOOT area of the target the command line names.
/// ja: `image` を BOOT 領域に書く。
pub(crate) fn flash(cli: &Cli, args: &FlashArgs, image: Image) -> ExitCode {
    if let Some(c) = refuse_flags(cli, "writing the BOOT area", &refusals(args)) {
        return c;
    }
    crate::cmd_target::on_target(cli, CMD, |t, family, db_family| {
        let areas = ch32rv_flash::boot_areas(db_family);
        if areas.is_empty() {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!("ch32rv does not write the BOOT area of {family}"),
                Some(
                    "it writes those of CH32V003, CH32V00x, CH32X035, CH32L103, CH32V205 and CH32V103, and an erased one of CH32H417; on CH32V20x / V30x / V407 / X315 the FLASH controller leaves the BOOT area as it is",
                ),
            );
        }
        let inside = |s: &Segment| {
            areas
                .iter()
                .any(|a| s.addr >= a.base && s.addr + s.data.len() as u32 <= a.end())
        };
        if let Some(s) = image.segments.iter().find(|s| !inside(s)) {
            let list: Vec<String> = areas
                .iter()
                .map(|a| format!("0x{:08x}+{}", a.base, a.size))
                .collect();
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!(
                    "0x{:08x}+{} lies outside the BOOT area of {family} ({})",
                    s.addr,
                    s.data.len(),
                    list.join(", ")
                ),
                None,
            );
        }
        let first = image.base_addr().unwrap_or(0);
        let area = areas
            .iter()
            .copied()
            .find(|a| (a.base..a.end()).contains(&first))
            .unwrap_or(areas[0]);
        let Some(profile) = ch32rv_flash::flash_controller_profile_for(db_family) else {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!("no FLASH-controller profile for {family}"),
                None,
            );
        };
        let to = To {
            family,
            db_family,
            area,
            profile,
        };
        write(cli, args, t, &to, &image)
    })
}

/// Where a write goes: the family (shown and looked up), its BOOT area and FLASH controller.
struct To<'a> {
    family: &'a str,
    db_family: &'a str,
    area: BootArea,
    profile: ch32rv_flash::FlashCtrlProfile,
}

fn write(
    cli: &Cli,
    args: &FlashArgs,
    t: &mut OnTarget<'_, '_>,
    to: &To<'_>,
    image: &Image,
) -> ExitCode {
    let (db_family, profile) = (to.db_family, to.profile);
    let started = std::time::Instant::now();
    if let Err(e) = t.halt() {
        return fail(
            cli,
            CMD,
            ErrorKind::AttachFailed,
            format!("could not halt the target: {e}"),
            Some(crate::cmd_flash::HALT_HINT),
        );
    }
    if !ch32rv_flash::boot_area_erases(db_family) {
        return fill_erased(cli, args, t, to, image, started);
    }
    let page = profile.page_size;
    let pages = covered_pages(
        image.segments.iter().map(|s| (s.addr, s.data.len() as u32)),
        page,
    );
    // en: On an OEP probe, the RAM loader with the BOOT area unlocked first: one run writes the
    // pages back to back (about 1 s for a V003's 1,920 B, against 21 s page by page over a slow
    // probe link). Not on a CH32V103, whose loader programs halfwords, which the BOOT area ignores.
    // ja: OEP では、BOOT の鍵を外してから RAM loader で書く(page ごとの DMI より速い)。V103 は除く。
    let loader = match t {
        OnTarget::Oep(_) if profile.mode != ch32rv_dmi::FlashProgMode::V103 => {
            ch32rv_flash::loader::plan_for_family(db_family)
        }
        _ => None,
    };
    if loader.is_some() {
        // Halted without a reset: a running DMA would write over the loader.
        t.stop_dma(db_family);
    }
    if let (Some(plan), OnTarget::Oep(x)) = (loader, &mut *t) {
        use ch32rv_dmi::TargetAccess;
        let keys = [
            (0x4002_2004, 0x4567_0123),
            (0x4002_2004, 0xCDEF_89AB),
            (0x4002_2028, 0x4567_0123),
            (0x4002_2028, 0xCDEF_89AB),
            (0x4002_2024, 0x4567_0123),
            (0x4002_2024, 0xCDEF_89AB),
        ];
        let r = keys
            .iter()
            .try_for_each(|&(reg, key)| x.t.write_words(reg, &[key]).map_err(|e| e.to_string()))
            .and_then(|()| {
                ch32rv_flash::loader::program(&mut x.t, plan, &image.segments, &mut |_, _| {})
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = r {
            if args.reset == ResetPolicy::Run {
                t.system_reset();
            }
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("writing the BOOT area failed: {e}"),
                Some(
                    "the BOOT area may now hold a part of the image: write it again (the debug probe reaches the chip whatever the BOOT area holds)",
                ),
            );
        }
    }
    for &pg in pages.iter().filter(|_| loader.is_none()) {
        // en: The page as it is, with the image laid over it: the bytes outside the image stay.
        // ja: 今の page に image を重ねる(image の外の byte は残す)。
        let mut buf = match t.read_mem(pg, page) {
            Ok(b) => b,
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("reading the BOOT area page at 0x{pg:08x} failed: {e}"),
                    None,
                );
            }
        };
        buf.resize(page as usize, 0xff);
        overlay_page(pg, &mut buf, &image.segments);
        let r = t.with_flash_dm(|dm| {
            dm.set_boot_area(true);
            dm.flash_page_erase(pg, profile.mode)?;
            if profile.mode == ch32rv_dmi::FlashProgMode::V103 {
                dm.flash_program_page_v103_fast(pg, &buf)
            } else {
                dm.flash_program_page(pg, &buf, profile.mode)
            }
        });
        if let Err(e) = r {
            // en: Do not leave the hart halted with a program / erase mode bit set: a system reset
            // puts the FLASH controller back (locked, no mode), when the user asked for a run.
            // ja: 止めたまま FLASH の mode を残さない(run のときは system reset で戻す)。
            if args.reset == ResetPolicy::Run {
                t.system_reset();
            }
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("writing the BOOT area page at 0x{pg:08x} failed: {e}"),
                Some(
                    "the BOOT area may now hold a part of the image: write it again (the debug probe reaches the chip whatever the BOOT area holds)",
                ),
            );
        }
    }
    finish(cli, args, t, to, image, pages.len(), started)
}

/// en: What a page of the BOOT area needs, on a chip where it is only filled.
/// ja: 消さずに書く chip での page の扱い。
#[derive(Debug, PartialEq, Eq)]
enum Fill {
    /// It holds the wanted bytes already.
    Same,
    /// It is erased: write it.
    Write,
    /// It holds something else.
    Other,
}

fn fill_of(now: &[u8], want: &[u8], erased_word: Option<u32>) -> Fill {
    if now == want {
        Fill::Same
    } else if ch32rv_flash::erase_plan::all_erased(now, erased_word) {
        Fill::Write
    } else {
        Fill::Other
    }
}

/// en: The BOOT area of a CH32H417, written without an erase: every page the image covers is
/// looked at first, and one that holds something else stops it before anything is written.
/// ja: H417 の BOOT 領域。消さずに書く。別の中身の page が 1 つでもあれば、何も書かずに断る。
fn fill_erased(
    cli: &Cli,
    args: &FlashArgs,
    t: &mut OnTarget<'_, '_>,
    to: &To<'_>,
    image: &Image,
    started: std::time::Instant,
) -> ExitCode {
    const PAGE: u32 = 256;
    const ERASED: Option<u32> = Some(0xe339_e339);
    let family = to.family;
    // en: What a read gives from a chip that has no bootloader, or is read-protected: writing it
    // would do nothing and look like a repair ([core]).
    // ja: bootloader の無い石や読み出し保護の石から読んだ像。何も書かずに成功と見えてしまう。
    if image.segments.iter().all(|s| {
        s.data.iter().all(|b| *b == 0xff)
            || s.data
                .iter()
                .enumerate()
                .all(|(i, b)| *b == [0x39, 0xe3][(s.addr as usize + i) % 2])
    }) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!(
                "this image is erased flash only, so there is nothing to write to the BOOT area of {family}"
            ),
            Some(
                "it was read from a chip that has no bootloader or is read-protected: read it from another one (its first bytes are not 39 e3 39 e3)",
            ),
        );
    }
    let mut todo: Vec<(u32, [u8; PAGE as usize])> = Vec::new();
    for pg in covered_pages(
        image.segments.iter().map(|s| (s.addr, s.data.len() as u32)),
        PAGE,
    ) {
        let now: [u8; PAGE as usize] = match t.read_mem(pg, PAGE).map(TryInto::try_into) {
            Ok(Ok(b)) => b,
            r => {
                let why = match r {
                    Err(e) => e,
                    _ => "a short read".to_owned(),
                };
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("reading the BOOT area page at 0x{pg:08x} failed: {why}"),
                    None,
                );
            }
        };
        let mut want = now.to_vec();
        overlay_page(pg, &mut want, &image.segments);
        match (fill_of(&now, &want, ERASED), want.try_into()) {
            (Fill::Same, _) => {}
            (Fill::Write, Ok(want)) => todo.push((pg, want)),
            _ => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    format!(
                        "the BOOT area of {family} already holds something else at 0x{pg:08x}; nothing was written"
                    ),
                    Some(
                        "on this chip ch32rv only fills an erased BOOT area (to put a lost factory bootloader back); it does not erase it",
                    ),
                );
            }
        }
    }
    for (pg, want) in &todo {
        // en: Looked at again inside: a run that failed on core 0 is tried again through core 1,
        // and a page must not be programmed twice.
        // ja: core 0 で失敗すると core 1 でやり直すので、書けた page を 2 度書かないように見直す。
        let r = t.with_flash_dm(|dm| {
            let now = dm.read_mem(*pg, PAGE)?;
            match fill_of(&now, want, ERASED) {
                Fill::Same => Ok(()),
                Fill::Write => dm.flash_program_h417_boot_page(*pg, want),
                Fill::Other => Err(ch32rv_dmi::DmiError::OperationFailed(
                    "the page was written only in part".to_owned(),
                )),
            }
        });
        if let Err(e) = r {
            if args.reset == ResetPolicy::Run {
                t.system_reset();
            }
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                format!("writing the BOOT area page at 0x{pg:08x} failed: {e}"),
                Some(
                    "write it again: the pages already written are left as they are (the debug probe reaches the chip whatever the BOOT area holds)",
                ),
            );
        }
    }
    finish(cli, args, t, to, image, todo.len(), started)
}

/// Verify, reset and report.
fn finish(
    cli: &Cli,
    args: &FlashArgs,
    t: &mut OnTarget<'_, '_>,
    to: &To<'_>,
    image: &Image,
    pages: usize,
    started: std::time::Instant,
) -> ExitCode {
    let (family, db_family, area) = (to.family, to.db_family, to.area);
    let verified = args.verify == VerifyMode::Readback;
    if verified {
        for s in &image.segments {
            let got = match t.read_mem(s.addr & !3, (s.addr % 4) + s.data.len() as u32) {
                Ok(b) => b,
                Err(e) => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!(
                            "reading the BOOT area at 0x{:08x} back to verify it failed: {e}",
                            s.addr
                        ),
                        None,
                    );
                }
            };
            let off = (s.addr % 4) as usize;
            if got.get(off..off + s.data.len()) != Some(&s.data[..]) {
                let at = s
                    .data
                    .iter()
                    .enumerate()
                    .position(|(i, b)| got.get(off + i) != Some(b));
                return fail(
                    cli,
                    CMD,
                    ErrorKind::VerifyMismatch,
                    format!(
                        "the BOOT area differs from the image at 0x{:08x}",
                        s.addr + at.unwrap_or(0) as u32
                    ),
                    Some("write it again"),
                );
            }
        }
    }
    let running = match args.reset {
        ResetPolicy::Run => {
            t.clear_reset_flags(db_family);
            t.system_reset();
            true
        }
        ResetPolicy::Halt => {
            t.leave_halted();
            false
        }
        ResetPolicy::None => t.resume().is_ok(),
    };
    let bytes = image.total_len();
    // Where it is only filled, nothing was replaced.
    let replaced = ch32rv_flash::boot_area_erases(db_family).then(|| Warning {
        code: "boot-area-rewritten".to_owned(),
        msg: format!(
            "the BOOT area of {family} was rewritten: unless this image is the factory bootloader, that is gone - keep a copy (`ch32rv read --range 0x{:08x}+{}` before writing) to write back the same way",
            area.base, area.size
        ),
    });
    let warnings: Vec<Warning> = replaced.into_iter().collect();
    let secs = started.elapsed().as_secs_f64();
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "region": "boot",
            "family": family,
            "flash": {
                "bytes": bytes,
                "pages": pages,
                "base": format!("0x{:08x}", area.base),
                "verified": verified,
            },
            "running": running,
        }));
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        println!(
            "flashed {bytes} bytes to the BOOT area of {family} (0x{:08x}, {} bytes) in {secs:.2} s: {} page(s){}",
            area.base,
            area.size,
            pages,
            if verified { ", verified" } else { "" }
        );
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn only_an_erased_page_is_filled() {
        let erased = [0x39u8, 0xe3].repeat(128);
        let want = vec![0x6fu8; 256];
        let w = Some(0xe339_e339);
        assert_eq!(fill_of(&erased, &want, w), Fill::Write);
        assert_eq!(fill_of(&want, &want, w), Fill::Same);
        assert_eq!(fill_of(&erased, &erased, w), Fill::Same);
        let mut other = erased.clone();
        other[255] = 0;
        assert_eq!(fill_of(&other, &want, w), Fill::Other);
        // The H417's area ends below its UID, settings and option bytes.
        let a = ch32rv_flash::boot_areas("CH32H417")[0];
        assert!(a.end() <= 0x1FFF_7000);
        assert!(!ch32rv_flash::boot_area_erases("CH32H417"));
    }

    #[test]
    fn every_boot_area_lies_in_the_system_span() {
        for f in [
            "CH32V003", "CH32V006", "CH32X035", "CH32L103", "CH32V205", "CH32V103", "CH32H417",
        ] {
            let areas = ch32rv_flash::boot_areas(f);
            assert!(!areas.is_empty(), "{f}");
            for a in areas {
                assert!(
                    SYSTEM_SPAN.contains(&a.base) && a.end() <= SYSTEM_SPAN.end,
                    "{f}"
                );
            }
        }
        for f in ["CH32V20x", "CH32V307", "CH32V407", "CH32X315", "CH32M030"] {
            assert!(ch32rv_flash::boot_areas(f).is_empty(), "{f}");
        }
    }
}
