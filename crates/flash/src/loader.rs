//! en: Programming CH32 flash with ch32rv's own RAM loader over any [`TargetAccess`] probe
//! (docs/oep-host.ja.md §5): the probe only writes RAM and runs the loader to its ebreak; what to
//! write and how is decided here from the device DB. Used for OEP probes and for WCH-Link
//! families without a probe stub; also selectable with `flash --programmer loader`.
//!
//! The loader (`loader/ch32_loader.S`, RV32EC, position independent) erases and programs one fast
//! page per run and always stops at offset 4. Pages are read first and the image laid over them, so
//! bytes outside the image survive. Everything is read back; pages that fail or read back wrong
//! are written again (up to two passes, placing the loader again each time, since a garbled
//! loader still reaches its ebreak).
//! ja: ch32rv 自前の RAM loader で、任意の [`TargetAccess`] の probe から CH32 の flash に書く。probe
//! は RAM に書いて loader を ebreak まで走らせるだけで、何をどう書くかは DB からここで決める。

use std::time::Duration;

use ch32rv_dmi::access::regno;
use ch32rv_dmi::{DmiError, ResetMode, TargetAccess};

use crate::Segment;

/// The committed loader binary (`cargo xtask loader-gen` / `loader-check`).
pub const LOADER: &[u8] = include_bytes!("../loader/ch32_loader.bin");
/// Every run ends at this ebreak.
pub const DONE_OFFSET: u32 = 4;

/// SRAM on every family but CH32H417, where the loader and its buffer go.
const SRAM: u32 = 0x2000_0000;
/// en: CH32H417 has no RAM at 0x20000000 (RM 4-2: ITCM 0x200A0000, DTCM 0x200C0000, the shared
/// SRAM from 0x20100000, where the boot copies the first 64 KiB of code). The loader goes in the
/// shared SRAM's data part, clear of that code copy. ja: H417 は 0x20000000 に RAM が無いので、
/// 共有 SRAM のデータ側に置く。
const H417_SRAM: u32 = 0x2012_0000;
/// The page buffer sits this far after the loader (which is well under 512 bytes).
const BUFFER_OFFSET: u32 = 0x300;
const FLASH_BASE: u32 = 0x4002_2000;
const FLASH_KEYR: u32 = FLASH_BASE + 0x04;
const FLASH_CTLR: u32 = FLASH_BASE + 0x10;
const FLASH_MODEKEYR: u32 = FLASH_BASE + 0x24;
const FLASH_CFGR0: u32 = FLASH_BASE + 0x2C;
const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const CTLR_LOCK: u32 = 1 << 7;
const CTLR_FLOCK: u32 = 1 << 15;
/// en: Bounds one run (up to [`MAX_BATCH_PAGES`] pages) and a controller that never clears BSY. A
/// page is not always quick: measured over a WCH-Link (host-side, DMI polling included), a
/// CH32V307 page took about 22 ms and a CH32V103 page about 0.2 s, so 8 V103 pages take about
/// 1.6 s. Kept under the 3 s session lease: the probe answers nothing while a run is in progress.
/// ja: 1 回の run(最大 [`MAX_BATCH_PAGES`] page)の上限。V103 は 1 page 約 0.2 s なので 8 page で
/// 約 1.6 s。run の間 probe は答えないので、3 s の lease より短く。
const RUN_TIMEOUT: Duration = Duration::from_millis(2500);
/// Runs in a row that may time out before the write is given up.
const MAX_TIMEOUTS: u32 = 4;
/// Normal batch budget (SRAM is 2 KiB on the smallest part); larger erase pages run singly.
const BATCH_BYTES: usize = 1024;
const MAX_BATCH_PAGES: usize = 8;

/// The loader's programming mechanism (its `a3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderMode {
    /// BUFRST, per word store + BUFLOAD, then STRT (V003, V00x, X035, L103).
    Buffered = 0,
    /// FTPG, per word store, then PGSTART (V20x, V30x).
    PgStart = 1,
    /// Halfword programming + the V103 commit.
    V103 = 2,
    /// X315: standard 4 KiB page erase, then sixteen 256-byte PG_STRT commits.
    PgStartPageErase = 3,
    /// CH32M030: buffered fast page loaded 64 bits per BUFLOAD, with its commit write.
    M030 = 4,
}

/// How to program one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoaderPlan {
    pub mode: LoaderMode,
    /// The erase page the loader programs; X315 uses sixteen smaller programming pages.
    pub page: u32,
    /// Where the loader runs; its page buffer follows at [`BUFFER_OFFSET`].
    pub ram: u32,
    /// en: The erase page while a mode bit is set, from the DB's `flash_mode_bit` /
    /// `page_erase_bytes_dual` (CH32H417: FLASH_CFGR0.DBMODE, 8 KiB): the bit is read from the
    /// target before anything is erased, and `page` gives way to this one when it reads 1.
    /// ja: モードのビットが立っているときの消去単位(DB の flash_mode_bit / page_erase_bytes_dual)。
    /// 消す前に target から読み、1 ならこちらを使う。
    pub page_dual: Option<PageDual>,
    /// en: The family's IWDG: its timeout is stretched before the first run and it is reloaded
    /// before each. A reset-halt does not stop one that starts by itself (USER IWDG_SW = 0), nor
    /// a halt in place one the sketch started, and it counts while the loader runs.
    /// ja: family の IWDG。最初の run の前に期限を延ばし、run ごとに再装填する。reset しても、自動で
    /// 始まる IWDG(USER の IWDG_SW = 0)は止まらず、loader が走る間も数え続ける。
    pub iwdg: Option<Iwdg>,
}

/// en: Where a family has its independent watchdog, and the RCC_RSTSCKR whose LSIRDY (bit 1) says
/// that its clock runs. ja: IWDG の番地と、そのクロック(LSI)が動いているかを示す RCC_RSTSCKR。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Iwdg {
    pub ctlr: u32,
    pub rstsckr: u32,
}

/// en: The IWDG of a CH32 family: 0x4000_3000 on every CH32 but CH32M030, which has none (EVT
/// `IWDG_BASE`); RCC_RSTSCKR is at 0x4002_1028 on CH32H41x (PLLCFGR before INTR), 0x4002_1024
/// elsewhere. ja: CH32 の IWDG(M030 には無い)。
pub fn iwdg(family: &str) -> Option<Iwdg> {
    let f = family.to_ascii_uppercase();
    (f.starts_with("CH32") && !f.starts_with("CH32M030")).then_some(Iwdg {
        ctlr: 0x4000_3000,
        rstsckr: if f.starts_with("CH32H41") {
            0x4002_1028
        } else {
            0x4002_1024
        },
    })
}

/// en: Give a running IWDG its longest timeout (prescaler 256, reload 0xFFF: 26 s at the 40 kHz
/// LSI, 8 s at 128 kHz) and reload it. It cannot be stopped, and by default one that starts by
/// itself fires after about 0.4 s: less than WCH's stub takes to program an erased flash, which it
/// does without reloading it (its erase loop does), so the part was reset mid-write (CH32V307,
/// 2026-12-23). The next system reset puts the defaults back. Nothing is written when the LSI is
/// off (no IWDG runs then). The hart must be halted. `Ok(true)`: stretched.
/// ja: 動いている IWDG の期限を最長にして再装填する。IWDG は止められず、自動で始まるものは約 0.4 秒で
/// reset する。WCH の stub は消去の待ちでしか再装填しないので、全消去の後の書き込みの途中で reset
/// された。次の system reset で元に戻る。LSI が止まっていれば(IWDG は動いていない)何も書かない。
pub fn stretch_iwdg<T: TargetAccess + ?Sized>(t: &mut T, w: Iwdg) -> Result<bool, DmiError> {
    let word = |t: &mut T, a: u32| -> Result<u32, DmiError> {
        Ok(t.read_words(a, 1)?.first().copied().unwrap_or(0))
    };
    if word(t, w.rstsckr)? & 0x2 == 0 {
        return Ok(false);
    }
    t.write_words(w.ctlr, &[0xAAAA])?;
    // PSCR and RLDR take a write only after the key, and only while STATR (PVU, RVU) is clear.
    let settle = |t: &mut T| -> Result<(), DmiError> {
        for _ in 0..50 {
            if word(t, w.ctlr + 12)? & 0x3 == 0 {
                break;
            }
        }
        Ok(())
    };
    settle(t)?;
    t.write_words(w.ctlr, &[0x5555])?;
    t.write_words(w.ctlr + 4, &[6])?;
    t.write_words(w.ctlr + 8, &[0xFFF])?;
    settle(t)?;
    t.write_words(w.ctlr, &[0xAAAA])?;
    Ok(true)
}

/// The register bit that switches a family's erase page, and the page while it is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageDual {
    pub register: u32,
    pub bit: u32,
    pub page: u32,
}

/// en: `PageDual` from the DB: the mode bit as written there (`FLASH_CFGR0.DBMODE[28]`) mapped to
/// an address ch32rv knows, and the dual erase page. None for a register name ch32rv does not
/// know: the plan is then refused, since a wrong erase size loses data around the image.
/// ja: DB の書き方(`FLASH_CFGR0.DBMODE[28]`)を番地とビットにする。知らないレジスタなら None。
fn page_dual(geo: &ch32rv_target::FlashGeometry) -> Option<Option<PageDual>> {
    let Some(mode) = geo.mode_bit else {
        return Some(None);
    };
    let (reg, rest) = mode.split_once('.')?;
    let bit: u32 = rest.split_once('[')?.1.strip_suffix(']')?.parse().ok()?;
    let register = match reg {
        "FLASH_CFGR0" => FLASH_CFGR0,
        _ => return None,
    };
    (geo.page_erase_dual != 0 && bit < 32).then_some(Some(PageDual {
        register,
        bit,
        page: geo.page_erase_dual,
    }))
}

/// The plan for a DB family (`CH32V20x`, `CH32X035`, ...), from its programming method and
/// geometry. None when the DB does not know enough to program it safely.
pub fn plan_for_family(family: &str) -> Option<LoaderPlan> {
    let geo = ch32rv_target::flash_geometry(family)?;
    let method = ch32rv_target::flash_program_method(family)?;
    if method.confidence == "conflict" {
        return None;
    }
    let dual = page_dual(&geo)?;
    // X315, H417 and V407 (FLASH_ROM_WRITE in their EVT: PAGE_PG, 64 words, PG_STRT; PER a
    // 4 KiB sector), and any family the DB gives this shape.
    if geo.page_erase == 4096
        && geo.fast_erase == 0
        && geo.fast_program == 256
        && method.mode == "direct"
        && method.commit == "PG_STRT"
    {
        return Some(LoaderPlan {
            mode: LoaderMode::PgStartPageErase,
            page: geo.page_erase,
            // CH32H417 has no RAM at 0x20000000 (its RAM layout is not in the DB).
            ram: if family == "CH32H417" {
                H417_SRAM
            } else {
                SRAM
            },
            page_dual: dual,
            iwdg: iwdg(family),
        });
    }
    let page = geo.fast_program;
    if page == 0 || page != geo.fast_erase || page > 256 || !page.is_multiple_of(4) {
        return None;
    }
    let mode = if family.eq_ignore_ascii_case("CH32V103") {
        LoaderMode::V103
    } else if family.eq_ignore_ascii_case("CH32M030") && method.buffer_load_bits == Some(64) {
        // EVT FLASH_ROM_WRITE: BUFRST, 16 x (two words + BUF_LOAD + commit), STRT.
        LoaderMode::M030
    } else {
        match (method.mode.as_str(), method.buffer_load_bits) {
            // The loader feeds the page buffer one 32-bit word per BUFLOAD; a wider buffer load
            // (CH32M030: 64 bit) is not that mechanism and corrupts the page, as on the DMI path.
            ("buffered", Some(32)) => LoaderMode::Buffered,
            ("direct", _) => LoaderMode::PgStart,
            _ => return None,
        }
    };
    Some(LoaderPlan {
        mode,
        page,
        ram: SRAM,
        page_dual: None,
        iwdg: iwdg(family),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum LoaderError {
    #[error(transparent)]
    Probe(#[from] DmiError),
    #[error("the FLASH controller stayed locked after the unlock keys (CTLR 0x{0:08x})")]
    StillLocked(u32),
    #[error(
        "the loader in RAM did not finish {runs} times in a row, last for the page at 0x{addr:08x} (pc 0x{dpc:08x})"
    )]
    Stuck { runs: u32, addr: u32, dpc: u32 },
    #[error(
        "the flash loader written to the target's RAM did not read back as written after 3 tries"
    )]
    LoaderGarbled,
    #[error("{} page(s) still differ from the image after rewriting, first at 0x{first:08x}", .count)]
    Verify { first: u32, count: usize },
    #[error("the controller reported a write-protect error at 0x{addr:08x} (STATR 0x{statr:08x})")]
    WriteProtected { addr: u32, statr: u32 },
}

/// What programming did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoaderReport {
    pub pages: usize,
    /// Pages written again after a failed run or a readback mismatch.
    pub rewritten: usize,
    /// Loader runs that did not start (dpc still at the entry) and were issued again.
    pub restarted_runs: usize,
}

fn words(b: &[u8]) -> Vec<u32> {
    b.chunks(4)
        .map(|c| {
            let mut w = [0xFFu8; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(w)
        })
        .collect()
}

fn bytes(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// en: Unlock the FLASH controller (both key pairs) and read CTLR back. A key write lost on the
/// way (a link drop on rvswd makes a write vanish while the request still succeeds) leaves the
/// controller locked, and a key sequence out of order keeps it locked until a reset: so a CTLR
/// still locked is met with a reset-halt and the keys again, up to 3 times (seen on the L103
/// behind the RP2350, 2026-10-06). The hart is reset-halted on entry anyway (see [`program`]).
/// ja: FLASH controller の鍵を入れて CTLR を読み直す。鍵の書き込みが線の途切れで消えると lock の
/// まま残り、順の崩れた鍵は reset まで lock を保つので、lock のままなら reset-halt して鍵を入れ直す
/// (最大 3 回)。
fn unlock<T: TargetAccess + ?Sized>(t: &mut T) -> Result<(), LoaderError> {
    let mut ctlr = 0;
    for attempt in 0..3 {
        if attempt > 0 {
            t.reset(ResetMode::HaltAtReset)?;
        }
        ctlr = t.read_words(FLASH_CTLR, 1)?.first().copied().unwrap_or(0);
        if ctlr & (CTLR_LOCK | CTLR_FLOCK) != 0 {
            for (reg, key) in [
                (FLASH_KEYR, KEY1),
                (FLASH_KEYR, KEY2),
                (FLASH_MODEKEYR, KEY1),
                (FLASH_MODEKEYR, KEY2),
            ] {
                t.write_words(reg, &[key])?;
            }
        }
        ctlr = t.read_words(FLASH_CTLR, 1)?.first().copied().unwrap_or(0);
        if ctlr & (CTLR_LOCK | CTLR_FLOCK) == 0 {
            return Ok(());
        }
    }
    Err(LoaderError::StillLocked(ctlr))
}

fn lock<T: TargetAccess + ?Sized>(t: &mut T) -> Result<(), LoaderError> {
    let ctlr = t.read_words(FLASH_CTLR, 1)?.first().copied().unwrap_or(0);
    t.write_words(FLASH_CTLR, &[ctlr | CTLR_LOCK | CTLR_FLOCK])?;
    Ok(())
}

/// Write the loader and read it back until it matches (3 tries).
fn place_loader<T: TargetAccess + ?Sized>(t: &mut T, ram: u32) -> Result<(), LoaderError> {
    let w = words(LOADER);
    for _ in 0..3 {
        t.write_words(ram, &w)?;
        if t.read_words(ram, w.len())? == w {
            return Ok(());
        }
    }
    Err(LoaderError::LoaderGarbled)
}

/// The outcome of one run.
enum Run {
    /// It did not stop in time; where it was halted.
    TimedOut(u32),
    Ok,
    /// Did not complete (timeout, stopped elsewhere): write again.
    Retry,
    WriteProtected(u32),
}

/// en: Write `count` consecutive pages starting at `addr` in one loader run: their content goes to
/// the buffer back to back, and the loader erases and programs each in turn (fewer round trips,
/// which is what bounds a slow link such as a 115200 UART bridge).
/// ja: `addr` から連続する `count` page を 1 回の run で書く(往復が減る。115200 の UART bridge の
/// ような遅いリンクの律速はここ)。
fn run_batch<T: TargetAccess + ?Sized>(
    t: &mut T,
    plan: LoaderPlan,
    addr: u32,
    content: &[u8],
    count: u32,
    report: &mut LoaderReport,
) -> Result<Run, LoaderError> {
    let buffer = plan.ram + BUFFER_OFFSET;
    t.write_words(buffer, &words(content))?;
    if let Some(w) = plan.iwdg {
        t.write_words(w.ctlr, &[0xAAAA])?;
    }
    let regs = [
        (regno::A0, addr),
        (regno::A1, buffer),
        (regno::A2, plan.page),
        (regno::A3, plan.mode as u32),
        (regno::A5, count),
        (regno::MSTATUS, 0),
    ];
    // The probe issues a run once and never again: a run that did not start (dpc still at the
    // entry) is safe to issue again, since erase + program of whole pages is idempotent.
    for _ in 0..3 {
        let r = t.run_until_halt(plan.ram, &regs, &[regno::A0], RUN_TIMEOUT)?;
        let a0 = r.outs.first().copied().unwrap_or(u32::MAX);
        if r.stopped && r.dpc == plan.ram + DONE_OFFSET {
            return Ok(match a0 {
                0 => Run::Ok,
                v if v & 0x8000_0000 != 0 => Run::WriteProtected(v & 0x7FFF_FFFF),
                _ => Run::Retry,
            });
        }
        if r.dpc == plan.ram {
            report.restarted_runs += 1;
            continue;
        }
        return Ok(if r.stopped {
            Run::Retry
        } else {
            Run::TimedOut(r.dpc)
        });
    }
    Ok(Run::Retry)
}

/// Runs of consecutive entries of `idx` (indices into `pages`), each at most `max` long.
fn batches(pages: &[(u32, Vec<u8>)], idx: &[usize], page: u32, max: usize) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    for &i in idx {
        match out.last_mut() {
            Some(b)
                if b.len() < max && b.last().is_some_and(|&j| pages[j].0 + page == pages[i].0) =>
            {
                b.push(i)
            }
            _ => out.push(vec![i]),
        }
    }
    out
}

/// en: Program `segments` (flash addresses) with `plan`. The hart must be halted - reset-halt it
/// first, so what the sketch left running cannot touch the RAM; a running IWDG is stretched here. `progress(done, total)` counts
/// pages. The FLASH controller is locked again at the end, on every path.
/// ja: `segments` を `plan` で書く。hart は止めておくこと(走っている IWDG に途中で reset させない
/// よう reset-halt してから)。最後に、どの経路でも FLASH controller を lock し直す。
pub fn program<T: TargetAccess + ?Sized>(
    t: &mut T,
    plan: LoaderPlan,
    segments: &[Segment],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<LoaderReport, LoaderError> {
    let mut plan = plan;
    if let Some(d) = plan.page_dual
        && t.read_words(d.register, 1)?.first().copied().unwrap_or(0) & (1 << d.bit) != 0
    {
        plan.page = d.page;
    }
    unlock(t)?;
    // After `unlock`: it resets the part when a key was lost, which ends the stretch.
    let r = match plan.iwdg.map(|w| stretch_iwdg(t, w)) {
        Some(Err(e)) => Err(e.into()),
        _ => program_unlocked(t, plan, segments, progress),
    };
    let relock = lock(t);
    let report = r?;
    relock?;
    Ok(report)
}

fn program_unlocked<T: TargetAccess + ?Sized>(
    t: &mut T,
    plan: LoaderPlan,
    segments: &[Segment],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<LoaderReport, LoaderError> {
    let page = plan.page;
    let words_per_page = (page / 4) as usize;
    // The pages the image touches, each as its final content. Only a page the image covers in
    // part is read first (to keep the bytes around the image); a whole page is the image's.
    let mut addrs: Vec<u32> = segments
        .iter()
        .flat_map(|s| {
            let end = s.addr + s.data.len() as u32;
            (s.addr / page..end.div_ceil(page)).map(move |p| p * page)
        })
        .collect();
    addrs.sort_unstable();
    addrs.dedup();
    let mut pages: Vec<(u32, Vec<u8>)> = Vec::with_capacity(addrs.len());
    for &a in &addrs {
        let mut covered = vec![false; page as usize];
        for seg in segments {
            let lo = seg.addr.max(a);
            let hi = (seg.addr + seg.data.len() as u32).min(a + page);
            for x in lo..hi {
                covered[(x - a) as usize] = true;
            }
        }
        let mut content = if covered.iter().all(|&c| c) {
            vec![0xFF; page as usize]
        } else {
            bytes(&t.read_words(a, words_per_page)?)
        };
        crate::overlay(a, &mut content, segments);
        pages.push((a, content));
    }

    let mut report = LoaderReport {
        pages: pages.len(),
        ..LoaderReport::default()
    };
    place_loader(t, plan.ram)?;
    let total = pages.len();
    let per_run = (BATCH_BYTES / page as usize).clamp(1, MAX_BATCH_PAGES);
    let mut todo: Vec<usize> = (0..total).collect();
    let mut done = 0;
    let mut timeouts = 0;
    for pass in 0..3 {
        if pass > 0 {
            report.rewritten += todo.len();
            place_loader(t, plan.ram)?;
        }
        let mut again = Vec::new();
        for b in batches(&pages, &todo, page, per_run) {
            let first = pages[b[0]].0;
            let content: Vec<u8> = b.iter().flat_map(|&i| pages[i].1.iter().copied()).collect();
            let run = run_batch(t, plan, first, &content, b.len() as u32, &mut report)?;
            // en: Each takes RUN_TIMEOUT: over a whole CH32H417, three passes of them were more
            // than 20 minutes without a word (2026-12-24). ja: 1 回 2.5 秒。全体では 20 分を超えた。
            timeouts = match run {
                Run::TimedOut(_) => timeouts + 1,
                _ => 0,
            };
            match run {
                Run::Ok => {}
                Run::TimedOut(dpc) if timeouts >= MAX_TIMEOUTS => {
                    return Err(LoaderError::Stuck {
                        runs: timeouts,
                        addr: first,
                        dpc,
                    });
                }
                Run::Retry | Run::TimedOut(_) => again.extend(&b),
                Run::WriteProtected(statr) => {
                    return Err(LoaderError::WriteProtected { addr: first, statr });
                }
            }
            if pass == 0 {
                done += b.len();
                progress(done, total);
            }
        }
        // Read back what this pass wrote, a consecutive run at a time; a page that differs is
        // written again.
        for b in batches(&pages, &todo, page, usize::MAX) {
            let got = bytes(&t.read_words(pages[b[0]].0, words_per_page * b.len())?);
            for (k, &i) in b.iter().enumerate() {
                let off = k * page as usize;
                if !again.contains(&i) && got[off..off + page as usize] != pages[i].1[..] {
                    again.push(i);
                }
            }
        }
        again.sort_unstable();
        again.dedup();
        if again.is_empty() {
            return Ok(report);
        }
        todo = again;
    }
    Err(LoaderError::Verify {
        first: pages[todo[0]].0,
        count: todo.len(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const IWDG: Option<Iwdg> = Some(Iwdg {
        ctlr: 0x4000_3000,
        rstsckr: 0x4002_1024,
    });

    #[test]
    fn plans_come_from_the_db() {
        assert_eq!(
            plan_for_family("CH32V20x"),
            Some(LoaderPlan {
                mode: LoaderMode::PgStart,
                page: 256,
                ram: SRAM,
                page_dual: None,
                iwdg: IWDG
            })
        );
        assert_eq!(
            plan_for_family("CH32X035").unwrap().mode,
            LoaderMode::Buffered
        );
        assert_eq!(plan_for_family("CH32V003").unwrap().page, 64);
        assert_eq!(
            plan_for_family("CH32V205"),
            Some(LoaderPlan {
                mode: LoaderMode::Buffered,
                page: 256,
                ram: SRAM,
                page_dual: None,
                iwdg: IWDG
            })
        );
        assert_eq!(
            plan_for_family("CH32X315"),
            Some(LoaderPlan {
                mode: LoaderMode::PgStartPageErase,
                page: 4096,
                ram: SRAM,
                page_dual: None,
                iwdg: IWDG
            })
        );
        assert_eq!(
            plan_for_family("CH32V103"),
            Some(LoaderPlan {
                mode: LoaderMode::V103,
                page: 128,
                ram: SRAM,
                page_dual: None,
                iwdg: IWDG
            })
        );
        // H417: the X315 mechanism, despite the row's `conflict` (RM text only), with the loader
        // in the shared SRAM (no RAM at 0x20000000).
        assert_eq!(
            plan_for_family("CH32H417"),
            Some(LoaderPlan {
                mode: LoaderMode::PgStartPageErase,
                page: 4096,
                ram: H417_SRAM,
                page_dual: Some(PageDual {
                    register: FLASH_CFGR0,
                    bit: 28,
                    page: 8192
                }),
                iwdg: iwdg("CH32H417")
            })
        );
        // CH32M030 loads its buffer 64 bits at a time: its own mode, 128-byte pages.
        assert_eq!(
            plan_for_family("CH32M030"),
            Some(LoaderPlan {
                mode: LoaderMode::M030,
                page: 128,
                ram: SRAM,
                page_dual: None,
                iwdg: None
            })
        );
        assert_eq!(
            plan_for_family("CH32V407"),
            Some(LoaderPlan {
                mode: LoaderMode::PgStartPageErase,
                page: 4096,
                ram: SRAM,
                page_dual: None,
                iwdg: IWDG
            })
        );
        assert_eq!(plan_for_family("CH32NOPE"), None);
    }

    /// A FLASH controller that loses the first `drop` writes (a link drop: the write vanishes,
    /// the request succeeds) and stays locked after keys out of order until a reset.
    struct Fpec {
        ctlr: u32,
        keyr: Vec<u32>,
        modekeyr: Vec<u32>,
        jammed: bool,
        drop: usize,
        resets: usize,
    }

    impl Fpec {
        fn new(drop: usize) -> Self {
            Fpec {
                ctlr: CTLR_LOCK | CTLR_FLOCK,
                keyr: Vec::new(),
                modekeyr: Vec::new(),
                jammed: false,
                drop,
                resets: 0,
            }
        }

        fn key(seq: &mut Vec<u32>, k: u32, jammed: &mut bool) -> bool {
            seq.push(k);
            match seq.as_slice() {
                [KEY1] => false,
                [KEY1, KEY2] => {
                    seq.clear();
                    !*jammed
                }
                _ => {
                    seq.clear();
                    *jammed = true;
                    false
                }
            }
        }
    }

    impl ch32rv_dmi::DtmAccess for Fpec {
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

    impl TargetAccess for Fpec {
        fn max_block_words(&self) -> usize {
            64
        }
        fn read_words(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
            Ok(vec![if addr == FLASH_CTLR { self.ctlr } else { 0 }; count])
        }
        fn write_words(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
            if self.drop > 0 {
                self.drop -= 1;
                return Ok(());
            }
            let k = words[0];
            if addr == FLASH_KEYR && Self::key(&mut self.keyr, k, &mut self.jammed) {
                self.ctlr &= !CTLR_LOCK;
            }
            if addr == FLASH_MODEKEYR && Self::key(&mut self.modekeyr, k, &mut self.jammed) {
                self.ctlr &= !CTLR_FLOCK;
            }
            Ok(())
        }
        fn run_until_halt(
            &mut self,
            pc: u32,
            _: &[(u16, u32)],
            _: &[u16],
            _: Duration,
        ) -> Result<ch32rv_dmi::RunResult, DmiError> {
            Ok(ch32rv_dmi::RunResult {
                stopped: true,
                dpc: pc,
                elapsed_us: 0,
                outs: Vec::new(),
            })
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume_once(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn reset(&mut self, _: ResetMode) -> Result<ch32rv_dmi::ResetResult, DmiError> {
            *self = Fpec {
                resets: self.resets + 1,
                drop: self.drop,
                ..Fpec::new(0)
            };
            Ok(ch32rv_dmi::ResetResult { pc: 0 })
        }
    }

    #[test]
    fn a_lost_key_write_is_met_with_a_reset_and_the_keys_again() {
        let mut ok = Fpec::new(0);
        unlock(&mut ok).unwrap();
        assert_eq!((ok.ctlr, ok.resets), (0, 0));
        // KEY1 lost: KEY2 alone jams the controller until a reset.
        let mut lost = Fpec::new(1);
        unlock(&mut lost).unwrap();
        assert_eq!((lost.ctlr, lost.resets), (0, 1));
        // Never getting through: StillLocked after 3 tries.
        let mut dead = Fpec::new(usize::MAX);
        assert!(matches!(
            unlock(&mut dead),
            Err(LoaderError::StillLocked(_))
        ));
        assert_eq!(dead.resets, 2);
    }

    #[test]
    fn the_loader_stops_at_its_done_offset() {
        // j main ; ebreak at +4
        assert_eq!(&LOADER[4..8], &0x0010_0073u32.to_le_bytes());
        assert!(LOADER.len() < BUFFER_OFFSET as usize);
    }

    /// Register writes, over a part whose RCC_RSTSCKR reads `rstsckr`.
    struct Regs {
        rstsckr: u32,
        writes: Vec<(u32, u32)>,
    }

    impl ch32rv_dmi::DtmAccess for Regs {
        fn dmi_read(&mut self, _: u8) -> Result<u32, DmiError> {
            unreachable!()
        }
        fn dmi_write(&mut self, _: u8, _: u32) -> Result<(), DmiError> {
            unreachable!()
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            unreachable!()
        }
    }

    impl TargetAccess for Regs {
        fn max_block_words(&self) -> usize {
            64
        }
        fn read_words(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
            let v = if addr == 0x4002_1024 { self.rstsckr } else { 0 };
            Ok(vec![v; count])
        }
        fn write_words(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
            self.writes.push((addr, words[0]));
            Ok(())
        }
        fn run_until_halt(
            &mut self,
            _: u32,
            _: &[(u16, u32)],
            _: &[u16],
            _: Duration,
        ) -> Result<ch32rv_dmi::RunResult, DmiError> {
            unreachable!()
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume_once(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn reset(&mut self, _: ResetMode) -> Result<ch32rv_dmi::ResetResult, DmiError> {
            unreachable!()
        }
    }

    #[test]
    fn a_running_iwdg_is_stretched_and_a_stopped_one_left_alone() {
        let mut t = Regs {
            rstsckr: 0x3000_0002,
            writes: Vec::new(),
        };
        assert!(stretch_iwdg(&mut t, IWDG.unwrap()).unwrap());
        assert_eq!(
            t.writes,
            [
                (0x4000_3000, 0xAAAA),
                (0x4000_3000, 0x5555),
                (0x4000_3004, 6),
                (0x4000_3008, 0xFFF),
                (0x4000_3000, 0xAAAA),
            ]
        );
        let mut t = Regs {
            rstsckr: 0x1000_0000,
            writes: Vec::new(),
        };
        assert!(!stretch_iwdg(&mut t, IWDG.unwrap()).unwrap());
        assert!(t.writes.is_empty());
        assert_eq!(iwdg("CH32M030"), None);
        assert_eq!(iwdg("CH641"), None);
        assert_eq!(iwdg("CH32H417").unwrap().rstsckr, 0x4002_1028);
    }

    /// RAM that keeps what is written, unlocked FLASH, and a hart that never finishes a run.
    #[derive(Default)]
    struct Endless {
        mem: std::collections::HashMap<u32, u32>,
        runs: u32,
    }

    impl ch32rv_dmi::DtmAccess for Endless {
        fn dmi_read(&mut self, _: u8) -> Result<u32, DmiError> {
            unreachable!()
        }
        fn dmi_write(&mut self, _: u8, _: u32) -> Result<(), DmiError> {
            unreachable!()
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            unreachable!()
        }
    }

    impl TargetAccess for Endless {
        fn max_block_words(&self) -> usize {
            64
        }
        fn read_words(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
            Ok((0..count as u32)
                .map(|i| self.mem.get(&(addr + 4 * i)).copied().unwrap_or(0))
                .collect())
        }
        fn write_words(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
            for (i, w) in words.iter().enumerate() {
                self.mem.insert(addr + 4 * i as u32, *w);
            }
            Ok(())
        }
        fn run_until_halt(
            &mut self,
            pc: u32,
            _: &[(u16, u32)],
            _: &[u16],
            _: Duration,
        ) -> Result<ch32rv_dmi::RunResult, DmiError> {
            self.runs += 1;
            Ok(ch32rv_dmi::RunResult {
                stopped: false,
                dpc: pc + 8,
                elapsed_us: 0,
                outs: vec![0],
            })
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume_once(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn reset(&mut self, _: ResetMode) -> Result<ch32rv_dmi::ResetResult, DmiError> {
            unreachable!()
        }
    }

    #[test]
    fn a_loader_that_never_finishes_is_given_up_early() {
        let mut t = Endless::default();
        let mut plan = plan_for_family("CH32H417").unwrap();
        plan.page_dual = None;
        let image = [Segment {
            addr: 0x0800_0000,
            data: vec![0x55; 960 * 1024],
        }];
        let e = program_unlocked(&mut t, plan, &image, &mut |_, _| {}).unwrap_err();
        assert!(
            matches!(e, LoaderError::Stuck { runs, .. } if runs == MAX_TIMEOUTS),
            "{e}"
        );
        assert_eq!(t.runs, MAX_TIMEOUTS);
    }
}
