//! en: A gdbstub `Target` for a CH32 RISC-V core reached over a [`DtmAccess`] transport.
//! Supports registers, memory read/write, halt/continue/single-step, and breakpoints. A `break`
//! GDB requests as software (Z0) is placed by the cheapest working mechanism, in order: a RAM
//! `ebreak` memory-patch; else a hardware execute trigger when the core has a free slot (no
//! wear); else a flash software breakpoint that rewrites the containing flash page (works on
//! triggerless cores, at the cost of flash wear). Hardware breakpoints use the RISC-V trigger
//! module (measured: 4 slots on QingKe V4F/CH32V307 and V4C/CH32X035, live-fire confirmed; 0 on
//! V4B/CH32V203, V2A/CH32V003, V3/CH32V103 - detected dynamically). Flash software breakpoints
//! need a verified FLASH-controller page profile; a family without one refuses them. A page is
//! rewritten only when the hart is about to run and its breakpoints changed, and is restored on
//! detach (docs/cli.ja.md §4.6). Attach modifies flash only to take out breakpoints a killed server
//! left.
//! ja: [`DtmAccess`] 上の CH32 RISC-V core 用 gdbstub Target。register・memory R/W・
//! halt/continue/step・breakpoint。GDB が software(Z0)で要求した `break` は、動く中で最も安い
//! 手段の順(RAM `ebreak` patch → 空き HW trigger〔摩耗なし〕→ flash page 書き換えの flash SW
//! breakpoint〔trigger 無し core でも効くが flash 摩耗あり〕)で張る。hardware breakpoint は
//! RISC-V trigger module(実測: V4F/V307・V4C/X035 は 4 slot 実発火、V4B/V203・V2A/V003・V3/V103 は
//! 0。動的検出)。flash SW breakpoint は検証済み FLASH-controller profile が必要(無い family では
//! 断る)。page を書き換えるのは、走らせる直前に、breakpoint が変わっていたときだけ。detach 時に
//! 復元する。attach で flash に書くのは、強制終了されたサーバーの残した breakpoint を外すときだけ。

use ch32rv_dmi::{DebugModule, DmiError, DtmAccess, FlashProgMode, RegName};
use gdbstub::common::Signal;
use gdbstub::target::ext::base::singlethread::{
    SingleThreadBase, SingleThreadResume, SingleThreadResumeOps, SingleThreadSingleStep,
    SingleThreadSingleStepOps,
};
use gdbstub::target::ext::breakpoints::{
    Breakpoints, BreakpointsOps, HwBreakpoint, HwBreakpointOps, HwWatchpoint, HwWatchpointOps,
    SwBreakpoint, SwBreakpointOps, WatchKind,
};
use gdbstub::target::ext::flash::{Flash, FlashOps};
use gdbstub::target::ext::memory_map::{MemoryMap, MemoryMapOps};
use gdbstub::target::ext::monitor_cmd::{ConsoleOutput, MonitorCmd, MonitorCmdOps, outputln};
use gdbstub::target::ext::target_description_xml_override::{
    TargetDescriptionXmlOverride, TargetDescriptionXmlOverrideOps,
};
use gdbstub::target::{Target, TargetError, TargetResult};

use crate::arch::{Rv32, Rv32CoreRegs};

/// A software breakpoint: the address and the original bytes we overwrote with `ebreak`.
struct SwBp {
    addr: u32,
    original: Vec<u8>,
}

/// A hardware breakpoint: the trigger slot it occupies and the address it watches.
struct HwBp {
    slot: u32,
    addr: u32,
}

/// A watchpoint as GDB asked for it, and the trigger slots it takes with the range of each
/// (address, size).
struct Watch {
    addr: u32,
    len: u32,
    kind: WatchKind,
    slots: Vec<(u32, u32, u32)>,
}

/// en: Whether the triggers of `family` stop at loads and stores. The registers do not tell: a
/// CH32V205 (V3B) and a CH32X315 (V3F) keep the load and store bits and never stop, wherever the
/// access goes, while a CH32H417's V3F with the X315's very marchid does. V307, X035 and L103 keep
/// execute alone. So: the parts seen to stop (bench, 2026-12-30).
/// ja: `family` の trigger が読み書きで止まるか。register からは分からない: V205(V3B)と X315(V3F)は
/// load / store の bit が残るのに、どの番地でも止まらない。X315 と同じ marchid の H417 の V3F は止まる。
/// V307・X035・L103 は実行だけ。なので、実機で止まった chip だけ(2026-12-30)。
pub fn data_triggers_fire(family: &str) -> bool {
    matches!(family, "CH32V407" | "CH32H417")
}

/// en: The naturally aligned ranges a watchpoint is made of. With `ranges` a store is watched by
/// whole words: one that begins before the variable or covers a part of it counts too, and GDB goes
/// on by itself when the value is the same. Without, one address per word: accesses that begin there.
/// ja: watchpoint を作る範囲。範囲で見られる chip では、store は語の単位で見る(変数の手前から始まる
/// 書き込みや一部だけの書き込みも拾う。値が同じなら GDB が自分で続ける)。見られなければ語ごとに番地 1 つ。
fn watch_ranges(addr: u32, len: u32, kind: WatchKind, ranges: bool) -> Vec<(u32, u32)> {
    let (mut at, mut end) = (addr, addr.saturating_add(len.max(1)));
    if ranges && kind == WatchKind::Write {
        (at, end) = (at & !3, end.saturating_add(3) & !3);
    }
    let mut out = Vec::new();
    while at < end {
        let mut size = if ranges {
            1 << at.trailing_zeros().min(12)
        } else {
            4
        };
        if ranges {
            while size > end - at {
                size /= 2;
            }
            out.push((at, size));
            at += size;
        } else {
            size -= at & 3;
            out.push((at, 1));
            at += size;
        }
    }
    out
}

/// A flash software breakpoint: an `ebreak` patched into flash-resident code by rewriting its
/// page. `len` is the patched instruction size (2 for RVC, 4 otherwise).
struct FlashBp {
    addr: u32,
    len: usize,
}

/// A flash page we manage: its pristine content (before any breakpoint) and what we last
/// programmed into it, so repeated set/clear that yields identical content skips the rewrite.
struct FlashPage {
    /// The physical address, whichever of its two the breakpoints were set by.
    page_addr: u32,
    pristine: Vec<u8>,
    current: Vec<u8>,
}

/// en: What only the session's owner can do to the target: reset it and write code flash. With
/// one ([`Ch32Target::with_host`]) the server offers `load` (vFlash, with a memory map) and the
/// `monitor` commands GDB front ends send to OpenOCD (`reset halt`, `halt`, `reset`, `resume`,
/// `gdb_sync`).
/// ja: session の持ち主にしかできないこと(target の reset と code flash の書き込み)。これがあると
/// `load`(vFlash と memory map)と、GDB の front end が OpenOCD に送る `monitor` コマンドを受ける。
pub trait Host<T> {
    /// en: Reset the target and hold it at its reset vector. ja: reset して reset vector で止める。
    fn reset_halt(&mut self, dtm: &mut T) -> Result<(), String>;
    /// en: Write `segments` (physical code-flash addresses, sorted, not overlapping) into code
    /// flash, erasing the pages they touch. The hart is halted. ja: code flash へ書く(hart は停止中)。
    fn program(&mut self, dtm: &mut T, segments: &[(u32, Vec<u8>)]) -> Result<(), String>;

    /// en: Where this hart's program starts when that is not the image's entry (a CH32H417's core
    /// 1: the entry, 0, is core 0's code). GDB's `load` ends by setting pc to the entry.
    /// ja: この hart の program の始まりが image の入口と違うときの番地(H417 の core 1。入口の 0 は
    /// core 0 のコード)。GDB の `load` は最後に pc を入口にする。
    fn start(&self) -> Option<u32> {
        None
    }
}

/// en: Code flash as GDB's memory map shows it: `size` bytes at 0x0800_0000 and at its alias
/// 0x0000_0000, erased in `block`-byte pages; everything else is RAM to GDB (SRAM, peripherals).
/// ja: GDB の memory map での code flash。0x0800_0000 と別名の 0x0000_0000 に `size` バイト、消去単位は
/// `block`。ほかは GDB には RAM(SRAM、周辺)。
#[derive(Debug, Clone, Copy)]
pub struct FlashMap {
    pub size: u32,
    pub block: u32,
}

/// en: gdbstub target that OWNS its transport `T` (owning, not borrowing, keeps the type free
/// of a lifetime so it fits `BlockingEventLoop::Target`). Recover the transport with
/// [`Ch32Target::into_inner`] to detach cleanly afterwards.
/// ja: transport `T` を所有する gdbstub target(所有にすることでライフタイムが付かず
/// `BlockingEventLoop::Target` に収まる)。後始末は [`Ch32Target::into_inner`] で回収する。
pub struct Ch32Target<T: DtmAccess> {
    dtm: T,
    breakpoints: Vec<SwBp>,
    hw_breakpoints: Vec<HwBp>,
    watches: Vec<Watch>,
    /// The triggers can watch data: over a range (true) or at one address (false).
    data_triggers: Option<bool>,
    hw_trigger_count: u32,
    /// Hardware breakpoints an earlier debugger had left, taken out at the attach.
    left_triggers: u32,
    /// The 1 KiB blocks GDB has read: see [`Self::read_asked`].
    readable: std::collections::BTreeSet<u32>,
    /// Number of integer GPRs the core exposes: 16 on RV32E (misa.E, e.g. CH32V003), else 32.
    /// Reading a non-existent GPR via an abstract command raises cmderr, so we must not touch
    /// x16..x31 on an RV32E hart.
    gpr_count: u8,
    /// Fast-page size for flash software breakpoints, or None when this family's FLASH-controller
    /// profile is not verified (so a flash breakpoint is refused rather than risked).
    flash_page_size: Option<u32>,
    /// The family's fast-program mechanism (meaningful only when `flash_page_size` is Some).
    flash_prog_mode: FlashProgMode,
    flash_bps: Vec<FlashBp>,
    flash_pages: Vec<FlashPage>,
    /// Flash pages (physical) a breakpoint was seen to land in: they take a write.
    flash_takes: std::collections::BTreeSet<u32>,
    /// The pc of a stop at such a breakpoint as [`Self::at_other_address_breakpoint`] tells GDB of.
    told_other: Option<u32>,
    /// The hart was last let go for one step.
    stepped: bool,
    /// See [`Self::with_flash_record`].
    flash_record: Option<std::path::PathBuf>,
    /// en: DATA0 / DATA1 as the hart left them when it stopped. Register and memory access go
    /// through DATA0, which is also a DM console's mailbox (dmdata / dmseq): a value left there
    /// with bit 7 set reads to a dmseq target as its own frame still posted and to the host as an
    /// invalid word, and the console stops for good (measured on a CH32X035 behind an OEP probe).
    /// Put back just before the hart runs again.
    /// ja: hart が止まった時の DATA0 / DATA1。register と memory は DATA0 を通すが、DATA0 は DM の
    /// console の mailbox でもあり、bit 7 の立った値が残ると dmseq の target は自分のフレームがまだ
    /// あると読み、host は無効な語と読んで、console が止まったままになる(OEP の probe の X035 で実測)。
    /// 走らせる直前に戻す。
    mailbox: Option<(u32, u32)>,
    host: Option<(Box<dyn Host<T>>, FlashMap)>,
    /// vFlashWrite data waiting for vFlashDone (physical addresses).
    pending_flash: Vec<(u32, Vec<u8>)>,
    /// `monitor gdb_sync`: the next step reports a stop without stepping (as OpenOCD does).
    sync: bool,
    /// en: A `monitor reset` / `resume` let the hart run while GDB takes it for stopped
    /// ([`Ch32Target::hold`]). ja: GDB が止まっていると思っている間に `monitor` で走らせた。
    let_go: bool,
    /// en: Flash was rewritten on a CH32V103, whose prefetch may still hold what was there
    /// ([`Ch32Target::refetch_flash`]). Looked after when the hart next runs, not in the answer to
    /// the breakpoint: GDB waits 2 s for that one, which the page rewrite nearly takes by itself.
    /// ja: V103 の flash を書き換えた。先読みに前の内容が残りうる。次に走らせる時に片付ける。breakpoint
    /// への返事の中ではしない(GDB が待つのは 2 秒で、page の書き換えだけでほぼ使う)。
    stale_fetch: bool,
    /// en: The part's code runs from RAM that its startup copies out of flash (CH32H417): an
    /// `ebreak` written there while the core is held at its reset vector is copied over, so a
    /// plain breakpoint takes a free hardware trigger first ([`Ch32Target::code_in_ram`]).
    /// ja: 起動時に flash から RAM へ写したコードで動く chip(H417)。reset vector で止めた間に RAM へ
    /// 書いた `ebreak` は写しで消えるので、普通の breakpoint も空いた trigger を先に使う。
    code_in_ram: bool,
    /// `monitor shutdown`: the server ends after answering (as OpenOCD does).
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<T: DtmAccess> Ch32Target<T> {
    /// en: Set by `monitor shutdown`: the connection reads it and ends the session once the
    /// answer is out. ja: `monitor shutdown` で立つ。接続は答えを出した後にこれを見て終わる。
    pub fn shutdown_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.shutdown.clone()
    }

    /// en: Find a free hardware trigger slot (none used twice). Returns None when the core has
    /// no trigger module or all slots are taken.
    /// ja: 空いている HW trigger slot を探す。trigger 無し/全 slot 使用中なら None。
    fn alloc_hw_slot(&self) -> Option<u32> {
        (0..self.hw_trigger_count).find(|s| {
            !self.hw_breakpoints.iter().any(|b| b.slot == *s)
                && !self
                    .watches
                    .iter()
                    .any(|w| w.slots.iter().any(|(slot, ..)| slot == s))
        })
    }

    /// en: Wrap a transport and halt the core so GDB attaches to a stopped target. `flash` is the
    /// FLASH-controller profile for this family (fast-page size + program mode, from
    /// `ch32rv_flash::flash_controller_profile`), or None to refuse flash software breakpoints.
    /// ja: transport を包んで halt。`flash` はこの family の FLASH-controller profile(fast page
    /// サイズ + program mode。None なら flash SW breakpoint を拒否)。
    pub fn new(dtm: T, flash: Option<(u32, FlashProgMode)>) -> Result<Self, DmiError> {
        let mut t = Self {
            dtm,
            breakpoints: Vec::new(),
            hw_breakpoints: Vec::new(),
            watches: Vec::new(),
            data_triggers: None,
            hw_trigger_count: 0,
            left_triggers: 0,
            readable: Default::default(),
            gpr_count: 32,
            flash_page_size: flash.map(|(p, _)| p),
            flash_prog_mode: flash.map(|(_, m)| m).unwrap_or(FlashProgMode::PgStart),
            flash_bps: Vec::new(),
            flash_pages: Vec::new(),
            flash_takes: Default::default(),
            told_other: None,
            stepped: false,
            flash_record: None,
            mailbox: None,
            host: None,
            pending_flash: Vec::new(),
            sync: false,
            let_go: false,
            stale_fetch: false,
            code_in_ram: false,
            shutdown: Default::default(),
        };
        t.dm().halt()?;
        t.save_mailbox();
        // Make `ebreak` halt into debug mode so software breakpoints stop the core.
        let _ = t.dm().enable_ebreak_debug();
        let triggers = t.dm().hw_trigger_count();
        t.hw_trigger_count = triggers;
        // What a debugger before this one left (killed without a detach): it would stop the program
        // at an address this GDB knows nothing of.
        t.left_triggers = if triggers > 0 {
            t.dm().clear_left_triggers()
        } else {
            0
        };
        // misa.E (bit 4) marks RV32E: only x0..x15 exist. Reading x16.. would raise cmderr.
        const MISA: u16 = 0x301;
        const MISA_E: u32 = 1 << 4;
        let misa = t.dm().read_reg(RegName::Csr(MISA));
        if let Ok(misa) = misa
            && misa & MISA_E != 0
        {
            t.gpr_count = 16;
        }
        Ok(t)
    }

    /// en: Give the server its owner's reset and flash write, and the code flash's map: `load`
    /// (vFlash) and the `monitor` commands are then offered. ja: reset と flash の書き込みと map を渡す。
    pub fn with_host(mut self, host: Box<dyn Host<T>>, map: FlashMap) -> Self {
        self.host = Some((host, map));
        self
    }

    /// en: Keep in the file `at` which flash pages hold breakpoints and what they held before, and
    /// first put back what a server that was killed left there: such a breakpoint stops the program
    /// for good, after a reset too. A page is put back only while it is byte for byte what that
    /// server had written. Returns how many were.
    /// ja: breakpoint の入っている flash の page と元の中身を `at` に控え、その前に、強制終了された
    /// サーバーが残したものを元に戻す(残った breakpoint は reset の後もプログラムを止める)。戻すのは、
    /// 中身がそのサーバーの書いたとおりの page だけ。戻した数を返す。
    pub fn with_flash_record(mut self, at: std::path::PathBuf) -> (Self, usize) {
        let mut back = 0;
        if let (Some(size), Ok(text)) = (self.flash_page_size, std::fs::read_to_string(&at)) {
            for (phys, own, left) in text.lines().filter_map(record_line) {
                let whole = own.len() == size as usize && left.len() == own.len();
                if whole
                    && Self::in_code_flash(phys)
                    && phys.is_multiple_of(size)
                    && self.dm().read_mem(phys, size).is_ok_and(|now| now == left)
                {
                    self.flash_pages.push(FlashPage {
                        page_addr: phys,
                        pristine: own,
                        current: left,
                    });
                    back += usize::from(self.reprogram_flash_page(size, phys).is_ok());
                }
            }
            self.flash_pages.clear();
        }
        let _ = std::fs::remove_file(&at);
        self.flash_record = Some(at);
        (self, back)
    }

    /// Bring the record up to date; `next`: the page about to be written and with what.
    fn record_flash(&self, next: Option<(usize, &Vec<u8>)>) {
        let Some(at) = &self.flash_record else {
            return;
        };
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let text: String = self
            .flash_pages
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let holds = match next {
                    Some((n, desired)) if n == i && *desired != p.pristine => desired,
                    _ => &p.current,
                };
                (*holds != p.pristine)
                    .then(|| format!("{:08x} {} {}\n", p.page_addr, hex(&p.pristine), hex(holds)))
            })
            .collect();
        let _ = if text.is_empty() {
            std::fs::remove_file(at)
        } else {
            std::fs::write(at, text)
        };
    }

    /// en: Offer GDB's `watch`, over the hardware triggers; `on` when the part's stop at data
    /// accesses ([`data_triggers_fire`]). ja: `watch` を受ける。データの読み書きで止まる chip だけ。
    pub fn watchpoints(mut self, on: bool) -> Self {
        self.data_triggers = match self.alloc_hw_slot() {
            Some(slot) if on => self.dm().data_triggers(slot).unwrap_or(None),
            _ => None,
        };
        self
    }

    /// en: The part copies its code to RAM as it starts: plain breakpoints use the hardware
    /// triggers while one is free. ja: 起動時にコードを RAM へ写す chip。trigger を先に使う。
    pub fn code_in_ram(mut self, on: bool) -> Self {
        self.code_in_ram = on;
        self
    }

    /// en: After a reset or a flash write the core lost what we set in it (dcsr.ebreakm, the
    /// triggers) and DATA0 holds no console word worth putting back: set them again, and leave the
    /// mailbox silent (0 is silence to every framing). ja: reset や書き込みの後に、設定し直す。
    fn after_reset(&mut self) {
        let _ = self.dm().enable_ebreak_debug();
        let hw: Vec<(u32, u32)> = self
            .hw_breakpoints
            .iter()
            .map(|b| (b.slot, b.addr))
            .collect();
        for (slot, addr) in hw {
            let _ = self.dm().set_hw_breakpoint(slot, addr);
        }
        let watches = std::mem::take(&mut self.watches);
        for w in &watches {
            let _ = self.set_watch(w);
        }
        self.watches = watches;
        self.mailbox = Some((0, 0));
    }

    /// en: Reset through the host; `halt` holds the core at its reset vector.
    /// ja: host で reset。`halt` なら reset vector で止める。
    fn host_reset(&mut self, halt: bool) -> Result<(), String> {
        let Some((mut host, map)) = self.host.take() else {
            return Err("this session cannot reset the target".to_owned());
        };
        // Breakpoints stay: those in flash are still there, and GDB still counts them all.
        // en: Always held at the reset vector first: what the reset cleared (dcsr.ebreakm, the
        // triggers) can only be set on a halted hart. Set on one just let go, it was refused, and
        // on a CH32V103 the debug port then held SWDIO low through every reset: the chip answered
        // nothing until its power was cut (OEP probe, every time, 2026-12-26).
        // ja: いつもまず reset vector で止める。reset で消えたもの(dcsr.ebreakm、trigger)は、止まった
        // hart にしか設定できない。走らせた直後に書いていて、V103 ではその後 SWDIO が low のままになり、
        // 電源を切るまで何にも答えなかった。
        let r = host.reset_halt(&mut self.dtm);
        self.host = Some((host, map));
        r?;
        self.after_reset();
        self.let_go = !halt;
        if !halt {
            self.restore_mailbox();
            self.resume_hart().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// True if this core's triggers can watch data (GDB's `watch`).
    pub fn watchpoints_supported(&self) -> bool {
        self.data_triggers.is_some()
    }

    /// Program the triggers of `w`; false when one did not take.
    fn set_watch(&mut self, w: &Watch) -> Result<bool, DmiError> {
        let (store, load) = (w.kind != WatchKind::Read, w.kind != WatchKind::Write);
        for &(slot, addr, size) in &w.slots {
            if !self.dm().set_data_trigger(slot, addr, size, store, load)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// en: The hart just stopped: at a watchpoint? The kind and the address GDB set it with. The
    /// hart stands right before the access (GDB steps over it by itself, then compares). A trigger
    /// does not say that it was the one (no `hit` bit), so the instruction at pc is asked.
    /// ja: 止まった所は watchpoint か。GDB が置いたときの種類と番地を返す。hart はアクセスの直前に居る
    /// (GDB が自分で 1 命令進めて値を比べる)。どの trigger かは印が無いので、pc の命令から決める。
    pub fn at_watchpoint(&mut self) -> Result<Option<(WatchKind, u32)>, DmiError> {
        const CAUSE_TRIGGER: u32 = 2;
        if self.watches.is_empty()
            || (self.dm().read_reg(RegName::Csr(0x7b0))? >> 6) & 7 != CAUSE_TRIGGER
        {
            return Ok(None);
        }
        let pc = self.dm().read_reg(RegName::Pc)?;
        if self.hw_breakpoints.iter().any(|b| b.addr == pc) {
            return Ok(None);
        }
        let mut hit = 0;
        if self.watches.len() > 1 {
            let mut code = [0; 4];
            let n = self.read_addrs(pc, &mut code).unwrap_or(0);
            if let Some(a) = crate::access::access(&code[..n]) {
                let base = self.dm().read_reg(RegName::Gpr(a.base))?;
                let from = u64::from(base.wrapping_add_signed(a.offset));
                let to = from + u64::from(a.size);
                let meets = |w: &Watch, (at, len): (u32, u32)| {
                    let kind = match w.kind {
                        WatchKind::Write => a.store,
                        WatchKind::Read => a.load,
                        WatchKind::ReadWrite => true,
                    };
                    kind && from < u64::from(at) + u64::from(len) && u64::from(at) < to
                };
                // What GDB watches first; a neighbour in the same word only when nothing else.
                hit = self
                    .watches
                    .iter()
                    .position(|w| meets(w, (w.addr, w.len)))
                    .or_else(|| {
                        self.watches
                            .iter()
                            .position(|w| w.slots.iter().any(|&(_, at, len)| meets(w, (at, len))))
                    })
                    .unwrap_or(0);
            }
        }
        Ok(Some((self.watches[hit].kind, self.watches[hit].addr)))
    }

    /// Number of hardware trigger slots the core exposes (0 on V003/V2A).
    pub fn hw_trigger_count(&self) -> u32 {
        self.hw_trigger_count
    }

    /// Hardware breakpoints an earlier debugger had left, taken out at the attach.
    pub fn left_triggers(&self) -> u32 {
        self.left_triggers
    }

    fn dm(&mut self) -> DebugModule<'_, T> {
        DebugModule::new(&mut self.dtm)
    }

    /// en: Memory GDB asked for. An address that does not exist raises an exception, which costs
    /// the program its a0 on some parts ([`DebugModule::keep_trap_regs`]: three more registers to
    /// read each time), so that is done until the 1 KiB block has been read once.
    /// ja: GDB が求めた memory。例外は program の a0 を壊すので控えてから読む。1 度読めた 1 KiB は省く。
    fn read_asked(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
        let blocks = (addr >> 10)..=(addr.saturating_add(len.max(1) - 1) >> 10);
        if blocks.clone().all(|b| self.readable.contains(&b)) {
            return self.dm().read_mem(addr, len);
        }
        let r = self.dm().keep_trap_regs().read_mem(addr, len)?;
        self.readable.extend(blocks);
        Ok(r)
    }

    /// True if the core is halted right now.
    pub fn is_halted(&mut self) -> Result<bool, DmiError> {
        let halted = self.dm().is_halted()?;
        if halted {
            self.save_mailbox();
        }
        Ok(halted)
    }

    /// Request a halt (used for Ctrl-C).
    pub fn halt(&mut self) -> Result<(), DmiError> {
        self.dm().halt()?;
        self.let_go = false;
        self.save_mailbox();
        Ok(())
    }

    /// en: Before GDB's own access to registers, memory or breakpoints: halt a hart that a
    /// `monitor` command let go, which GDB still takes for stopped. An abstract command on a
    /// running hart fails, and a CH32V103 behind an OEP probe then answered nothing until its
    /// power was cut (`monitor reset`, `continue`, 2026-12-26).
    /// ja: GDB が register・memory・breakpoint に触る前に、`monitor` で走らせた hart を止める(GDB は
    /// 止まっていると思っている)。走る hart への abstract command は失敗し、V103 はその後、電源を
    /// 切るまで答えなくなった。
    fn hold(&mut self) -> Result<(), DmiError> {
        if self.let_go { self.halt() } else { Ok(()) }
    }

    /// en: Keep DATA0 / DATA1 the first time the hart is seen stopped (before any register
    /// access overwrites them). Best-effort: a failed read keeps nothing to put back.
    /// ja: 止まった hart を最初に見た時(register に触れる前)に DATA0 / DATA1 を覚える。
    fn save_mailbox(&mut self) {
        const DATA0: u8 = 0x04;
        const DATA1: u8 = 0x05;
        if self.mailbox.is_none()
            && let (Ok(d0), Ok(d1)) = (self.dtm.dmi_read(DATA0), self.dtm.dmi_read(DATA1))
        {
            self.mailbox = Some((d0, d1));
        }
    }

    /// Resume through the probe's run control when it has one ([`DtmAccess::resume_hart`]).
    fn resume_hart(&mut self) -> Result<(), DmiError> {
        match self.dtm.resume_hart() {
            Some(r) => r,
            None => self.dm().resume(),
        }
    }

    /// en: Resume the hart if it is halted, with the console mailbox put back first: the end of a
    /// session whose transport does not resume on detach.
    /// ja: 止まっていれば(mailbox を戻してから)走らせる。detach で走らない transport の session の最後。
    pub fn resume_if_halted(&mut self) -> Result<(), DmiError> {
        if self.dm().is_halted()? {
            self.restore_mailbox();
            self.resume_hart()?;
        }
        Ok(())
    }

    /// Right before the hart runs again: the flash gets the breakpoints that are set, rewritten
    /// flash is fetched anew where that needs help, and DATA0 / DATA1 are put back as the hart left
    /// them.
    fn restore_mailbox(&mut self) {
        let _ = self.write_flash_breakpoints();
        let _ = self.refetch_flash();
        if let Some((d0, d1)) = self.mailbox.take() {
            let _ = self.dtm.dmi_write(0x05, d1);
            let _ = self.dtm.dmi_write(0x04, d0);
        }
    }

    /// en: Recover the owned transport (to detach after the session). The console mailbox is put
    /// back first, since the caller's detach resumes the hart.
    /// ja: transport を返す(後で detach するため)。detach で hart が走るので、先に mailbox を戻す。
    pub fn into_inner(mut self) -> T {
        self.restore_mailbox();
        self.dtm
    }

    /// True if this core supports flash software breakpoints (verified FLASH-controller profile).
    pub fn flash_breakpoints_supported(&self) -> bool {
        self.flash_page_size.is_some()
    }

    /// en: Take out every breakpoint still set: clear the hardware triggers, put RAM back, and
    /// restore every managed flash page to its pristine content. GDB removes its breakpoints
    /// before it detaches; one that was killed or that just closed the connection does not, and a
    /// breakpoint left behind stops the program for good at its next pass (nobody is there to
    /// resume it) - one in flash even after a reset. The session can end with the hart running
    /// (GDB gone mid-`continue`, a fatal error), and all of this needs it halted, so it is halted
    /// and resumed after. Returns the flash pages it could not restore (they may still hold an
    /// `ebreak`).
    /// ja: 残っている breakpoint をすべて外す: hardware trigger を消し、RAM を戻し、管理中の flash page を
    /// pristine に戻す。GDB は detach の前に自分で外すが、kill された GDB や接続を閉じただけの GDB は
    /// 外さない。残すと、次に通ったところでプログラムが止まったままになる(走らせる相手が居ない)。flash のものは
    /// reset の後も残る。session は hart が走ったまま終わることがあり(continue 中に GDB が消えた、
    /// 致命的な error)、外すには止まった hart が要るので、止めて外し、走らせ直す。戻せなかった flash page を
    /// 返す(`ebreak` が残っているかもしれない)。
    pub fn take_out_breakpoints(&mut self) -> Vec<u32> {
        self.flash_bps.clear();
        let hw = std::mem::take(&mut self.hw_breakpoints);
        let ram = std::mem::take(&mut self.breakpoints);
        let watches = std::mem::take(&mut self.watches);
        if hw.is_empty() && watches.is_empty() && ram.is_empty() && self.flash_pages.is_empty() {
            return Vec::new();
        }
        let running = !self.is_halted().unwrap_or(true);
        if running && self.halt().is_err() {
            let left = self.flash_pages.iter().map(|p| p.page_addr).collect();
            self.flash_pages.clear();
            return left;
        }
        let slots = hw.iter().map(|b| b.slot);
        let slots = slots.chain(watches.iter().flat_map(|w| w.slots.iter().map(|s| s.0)));
        for slot in slots.collect::<Vec<_>>() {
            let _ = self.dm().clear_hw_breakpoint(slot);
        }
        for bp in ram {
            let _ = self.dm().write_mem(bp.addr, &bp.original);
        }
        let mut left = Vec::new();
        if let Some(page) = self.flash_page_size {
            let addrs: Vec<u32> = self.flash_pages.iter().map(|p| p.page_addr).collect();
            for page_addr in addrs {
                if self.reprogram_flash_page(page, page_addr).is_err() {
                    left.push(page_addr);
                }
            }
        }
        self.flash_pages.clear();
        if running {
            self.restore_mailbox();
            let _ = self.resume_hart();
        }
        left
    }

    /// en: Map a code address into the physical code-flash window. Programs run from the low
    /// alias (0x0000_0000 mirrors flash), but the FLASH controller must be given the real flash
    /// address (0x0800_0000+off). Reads work through either mirror; writes must use the physical.
    /// ja: コード番地を物理 code-flash 窓へ写す。実行は低位 alias(0x0000_0000=flash の鏡)だが、
    /// FLASH controller には実 flash 番地(0x0800_0000+off)を渡す必要がある。
    fn flash_phys(addr: u32) -> u32 {
        const FLASH_BASE: u32 = 0x0800_0000;
        if addr < FLASH_BASE {
            FLASH_BASE + addr
        } else {
            addr
        }
    }

    /// The `ebreak` patch bytes for an instruction of size `len` (2 = RVC c.ebreak, else ebreak).
    fn ebreak_patch(len: usize) -> &'static [u8] {
        if len == 2 {
            &[0x02, 0x90] // c.ebreak (0x9002, little-endian)
        } else {
            &[0x73, 0x00, 0x10, 0x00] // ebreak (0x00100073)
        }
    }

    /// en: Rewrite `page_addr` to hold its pristine content plus every currently-active flash
    /// breakpoint in that page. Skips the erase/program when the page already matches (so a
    /// redundant set/clear round-trip costs no flash wear). Returns Ok(true) if it wrote.
    /// ja: `page_addr` を「pristine + その page の全 flash breakpoint」の内容に書き直す。既に一致
    /// なら erase/program を省く(無駄な書き換え=摩耗を避ける)。書いたら Ok(true)。
    fn reprogram_flash_page(&mut self, page: u32, page_addr: u32) -> Result<bool, DmiError> {
        let Some(idx) = self
            .flash_pages
            .iter()
            .position(|p| p.page_addr == page_addr)
        else {
            return Ok(false);
        };
        let mut desired = self.flash_pages[idx].pristine.clone();
        for bp in &self.flash_bps {
            let at = Self::flash_phys(bp.addr);
            if at & !(page - 1) == page_addr {
                let off = (at - page_addr) as usize;
                let patch = Self::ebreak_patch(bp.len);
                if off + bp.len <= desired.len() {
                    desired[off..off + bp.len].copy_from_slice(patch);
                }
            }
        }
        if self.flash_pages[idx].current == desired {
            return Ok(false); // no net change: skip the flash write
        }
        // en: The page has been kept since it was read, and the program may have written it (its
        // own settings beside its code): what it changed is the page's content from now on.
        // ja: 読んだ後にプログラムがこの page に書いたかもしれない(コードの隣の設定など)。変わった所は
        // 今の中身を元とする。
        let now = self.dm().read_mem(page_addr, page)?;
        let p = &mut self.flash_pages[idx];
        for (i, b) in now.iter().enumerate() {
            if p.current.get(i) == Some(b) || i >= desired.len() {
                continue;
            }
            p.pristine[i] = *b;
            let at = page_addr + i as u32;
            if !self
                .flash_bps
                .iter()
                .any(|bp| at.wrapping_sub(Self::flash_phys(bp.addr)) < bp.len as u32)
            {
                desired[i] = *b;
            }
        }
        let mode = self.flash_prog_mode;
        self.record_flash(Some((idx, &desired)));
        // The program being debugged runs on after this: its registers stay its own.
        self.dm().keeping_scratch(|dm| {
            dm.flash_page_erase(page_addr, mode)?;
            dm.flash_program_page(page_addr, &desired, mode)
        })??;
        self.flash_pages[idx].current = desired;
        self.record_flash(None);
        self.stale_fetch |= mode == FlashProgMode::V103;
        Ok(true)
    }

    /// en: Make a CH32V103 fetch its flash anew after a page was rewritten under it. Its flash
    /// prefetch keeps the lines around the last fetch, and neither the rewrite, `fence.i`,
    /// ACTLR.PRFTBE off and on, nor an instruction run from RAM drops them (measured 2026-12-26):
    /// a step from a breakpoint taken out still met its `c.ebreak`, and went on 2 bytes into the
    /// 4-byte instruction there. Fetching elsewhere in flash does drop them, so an instruction that
    /// only writes a register is stepped at two places away from there, and pc and that register
    /// are put back. Without such places nothing is done.
    /// ja: page を書き換えた後、CH32V103 に flash を読み直させる。flash の先読みは最後の fetch の辺りを
    /// 持ち続け、書き換えでも `fence.i` でも PRFTBE の入れ直しでも RAM の命令の実行でも消えない(実測)。
    /// 外した breakpoint からの step が残った `c.ebreak` に当たり、4 byte の命令の途中へ 2 byte だけ進んだ。
    /// flash の別の所を fetch すると消えるので、離れた 2 か所で register に書くだけの命令を 1 つずつ
    /// 進め、pc とその register を戻す。そういう所が無ければ何もしない。
    fn refetch_flash(&mut self) -> Result<(), DmiError> {
        /// Further apart than what the prefetch holds.
        const APART: u32 = 64;
        if !std::mem::take(&mut self.stale_fetch) {
            return Ok(());
        }
        let page = self.flash_page_size.unwrap_or(APART);
        let gprs = self.gpr_count;
        let pc = self.dm().read_reg(RegName::Pc)?;
        // Past the vector table, in the alias the program runs from.
        let base = (pc & 0x0800_0000) + 0x100;
        let mut left = 2;
        for at in (base..base + 0x1000).step_by(APART as usize) {
            let managed = |p: &FlashPage| (p.page_addr ^ at) & 0x07ff_ffff & !(page - 1) == 0;
            if at.abs_diff(pc) < 2 * APART || self.flash_pages.iter().any(managed) {
                continue;
            }
            let code = self.dm().read_mem(at, 16)?;
            let Some((off, rd)) = register_only(&code, gprs) else {
                continue;
            };
            let mut dm = self.dm();
            let kept = dm.read_reg(RegName::Gpr(rd))?;
            dm.write_reg(RegName::Pc, at + off)?;
            let stepped = dm.step();
            dm.write_reg(RegName::Gpr(rd), kept)?;
            dm.write_reg(RegName::Pc, pc)?;
            stepped?;
            left -= 1;
            if left == 0 {
                break;
            }
        }
        Ok(())
    }

    /// en: Write the pages whose breakpoints changed, right before the hart runs. GDB takes every
    /// breakpoint out at a stop and puts them all back before it goes on; written at once, each of
    /// them was a page rewrite (32 for a short session on a CH32V006, all of the same page).
    /// ja: breakpoint の変わった page を、hart を走らせる直前に書く。GDB は止まるたびに全部外し、走る前に
    /// 全部戻す。その都度書くと、1 つごとに page の書き直しになった(V006 の短い session で 32 回、
    /// すべて同じ page)。
    fn write_flash_breakpoints(&mut self) -> Result<(), DmiError> {
        self.write_flash_pages()?;
        // A page that is as it was, with no breakpoint, is not looked after any more.
        self.flash_pages.retain(|p| p.current != p.pristine);
        Ok(())
    }

    fn write_flash_pages(&mut self) -> Result<(), DmiError> {
        let Some(page) = self.flash_page_size else {
            return Ok(());
        };
        let at: Vec<u32> = self.flash_pages.iter().map(|p| p.page_addr).collect();
        for page_addr in at {
            let Err(e) = self.reprogram_flash_page(page, page_addr) else {
                continue;
            };
            // A page that took nothing (write-protected) and is whole: the program goes on without
            // its breakpoints. Anything else is the session's error.
            let now = self.dm().read_mem(page_addr, page)?;
            let whole = |p: &FlashPage| p.page_addr == page_addr && p.current == now;
            if now.is_empty() || !self.flash_pages.iter().any(whole) {
                return Err(e);
            }
            eprintln!(
                "gdb: warning: the flash page at 0x{page_addr:08x} takes no breakpoint ({e}); the program runs on without those in it"
            );
            self.flash_bps
                .retain(|b| Self::flash_phys(b.addr) & !(page - 1) != page_addr);
        }
        Ok(())
    }

    /// en: Whether the hart stands at a flash breakpoint GDB set by the flash's other address
    /// (0x080000c0 while the program runs at 0xc0). GDB knows of none at this pc: told of a
    /// breakpoint it takes the stop for a late one and goes on, into the same `ebreak` again.
    /// ja: GDB が flash のもう一方の番地で置いた breakpoint に止まっているか(プログラムは 0xc0 で走り、
    /// breakpoint は 0x080000c0)。GDB はこの pc に breakpoint があると思っていないので、breakpoint の
    /// 停止と伝えると、遅れて届いたものとみなして走らせ、同じ `ebreak` にまた当たる。
    pub fn at_other_address_breakpoint(&mut self) -> Result<bool, DmiError> {
        self.told_other = None;
        if self.flash_bps.is_empty() {
            return Ok(false);
        }
        let pc = self.dm().read_reg(RegName::Pc)?;
        let mut here = self
            .flash_bps
            .iter()
            .filter(|b| Self::flash_phys(b.addr) == Self::flash_phys(pc))
            .peekable();
        let other = here.peek().is_some() && here.all(|b| b.addr != pc);
        self.told_other = (other && !self.stepped).then_some(pc);
        Ok(other)
    }

    /// en: Before a step: the instruction at pc must be the program's own. One that lies under a
    /// breakpoint still in the flash and only writes a register is run from the program buffer
    /// (true: that was the step); for any other the pages are written.
    /// ja: step の前に、pc の命令を program のものにする。flash に残っている breakpoint の下の命令が
    /// register に書くだけなら program buffer から実行する(true。これが step)。ほかは page を書く。
    fn step_over_flash_breakpoint(&mut self) -> Result<bool, DmiError> {
        if self.flash_pages.is_empty() {
            return Ok(false);
        }
        let pc = self.dm().read_reg(RegName::Pc)?;
        let at = |addr: u32| {
            let addr = Self::flash_phys(addr);
            self.flash_pages.iter().find_map(|p| {
                let i = addr.wrapping_sub(p.page_addr) as usize;
                Some((*p.pristine.get(i)?, *p.current.get(i)?))
            })
        };
        let code: Vec<(u8, u8)> = (0..4).map_while(|i| at(pc.wrapping_add(i))).collect();
        if code.iter().all(|(own, now)| own == now) {
            return Ok(false);
        }
        let own: Vec<u8> = code.iter().map(|(own, _)| *own).collect();
        let len = if own[0] & 3 == 3 { 4 } else { 2 };
        // Not auipc, which takes the pc it runs at.
        if own.len() >= len
            && own[0] & 0x7f != 0x17
            && matches!(register_only(&own[..len], self.gpr_count), Some((0, _)))
            && self.dm().run_instruction(&own[..len]).is_ok()
        {
            self.dm().write_reg(RegName::Pc, pc + len as u32)?;
            return Ok(true);
        }
        // GDB takes a breakpoint at pc out before it steps, but not one it set by the flash's other
        // address: that one stays out for the step.
        let here = Self::flash_phys(pc);
        let (under, others) =
            std::mem::take(&mut self.flash_bps)
                .into_iter()
                .partition(|b: &FlashBp| {
                    let at = Self::flash_phys(b.addr);
                    at < here + len as u32 && here < at + b.len as u32
                });
        self.flash_bps = others;
        let written = self.write_flash_pages();
        self.flash_bps.extend::<Vec<FlashBp>>(under);
        written?;
        Ok(false)
    }

    /// One instruction of the program's own.
    fn step_own(&mut self) -> Result<(), DmiError> {
        if self.step_over_flash_breakpoint()? {
            return Ok(());
        }
        self.refetch_flash()?;
        self.dm().step()
    }

    /// en: What GDB reads of a managed page is the program's own code, not the breakpoints in it.
    /// ja: 管理中の page の読みには、breakpoint でなく元のコードを返す。
    fn hide_flash_breakpoints(&self, start: u32, data: &mut [u8]) {
        let start = Self::flash_phys(start);
        for p in &self.flash_pages {
            for (i, b) in data.iter_mut().enumerate() {
                let at = start.wrapping_add(i as u32).wrapping_sub(p.page_addr) as usize;
                if let (Some(own), Some(now)) = (p.pristine.get(at), p.current.get(at))
                    && b == now
                {
                    *b = *own;
                }
            }
        }
    }

    fn in_code_flash(addr: u32) -> bool {
        (0x0800_0000..0x1000_0000).contains(&Self::flash_phys(addr))
    }

    /// en: Set a flash software breakpoint. The page is written right before the hart runs
    /// ([`Self::write_flash_breakpoints`]), but for the first breakpoint in it, which shows whether
    /// the page takes a write at all (pages up to 256 bytes). Returns Ok(false) if it does not, or if this family has no
    /// verified flash profile. The hart must be halted.
    /// ja: flash の SW breakpoint を張る。page は走らせる直前に書くが、その page の最初の 1 つは
    /// すぐ書き、書き込めるかを確かめる(256 バイトまでの page)。書けない page と未対応 family は Ok(false)。
    fn add_flash_breakpoint(&mut self, addr: u32, len: usize) -> TargetResult<bool, Self> {
        let Some(page) = self.flash_page_size else {
            return Ok(false);
        };
        // Only code flash is rewritten: never the option bytes or a boot ROM, which do not take the
        // RAM patch either.
        if !Self::in_code_flash(addr) {
            return Ok(false);
        }
        let page_addr = Self::flash_phys(addr) & !(page - 1);
        // Load the pristine page the first time we touch it (it has no breakpoint yet).
        if !self.flash_pages.iter().any(|p| p.page_addr == page_addr) {
            let content = self.dm().read_mem(page_addr, page).map_err(memory_error)?;
            self.flash_pages.push(FlashPage {
                page_addr,
                pristine: content.clone(),
                current: content,
            });
        }
        self.flash_bps.push(FlashBp { addr, len });
        // A 4 KiB page (CH32V407, X315) takes longer than gdb waits for this answer over a
        // WCH-LinkE: it is written, and found to take a write or not, when the hart runs.
        if page > 256 || self.flash_takes.contains(&page_addr) {
            return Ok(true);
        }
        self.reprogram_flash_page(page, page_addr)
            .map_err(TargetError::Fatal)?;
        // Verify the ebreak actually landed (flash programming can silently fail on protect).
        let back = self.dm().read_mem(addr, len as u32).map_err(memory_error)?;
        if back != Self::ebreak_patch(len) {
            // Roll back: drop this bp and restore the page.
            self.flash_bps.pop();
            let _ = self.reprogram_flash_page(page, page_addr);
            return Ok(false);
        }
        self.flash_takes.insert(page_addr);
        Ok(true)
    }

    /// en: Remove a flash software breakpoint; the page is written before the hart runs. False if
    /// `addr` was not a flash breakpoint.
    /// ja: flash SW breakpoint を外す(page は走らせる前に書く)。flash の breakpoint でなければ false。
    fn remove_flash_breakpoint(&mut self, addr: u32) -> bool {
        let Some(pos) = self.flash_bps.iter().position(|b| b.addr == addr) else {
            return false;
        };
        self.flash_bps.remove(pos);
        true
    }
}

/// A line of the record of patched pages: address, own content, patched content.
fn record_line(line: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let bytes = |h: &str| {
        h.as_bytes()
            .chunks(2)
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()
    };
    let mut w = line.split_ascii_whitespace();
    let addr = u32::from_str_radix(w.next()?, 16).ok()?;
    Some((addr, bytes(w.next()?)?, bytes(w.next()?)?))
}

/// en: The first instruction in `code` that does nothing but write one register below `gprs`:
/// its offset and that register. ja: `code` の中で、register を 1 つ書くだけの最初の命令。
fn register_only(code: &[u8], gprs: u8) -> Option<(u32, u8)> {
    (0..code.len().saturating_sub(1)).step_by(2).find_map(|i| {
        let half = u16::from_le_bytes([code[i], code[i + 1]]);
        let rd = ((half >> 7) & 0x1f) as u8;
        let plain = match half & 3 {
            // c.addi / c.li
            1 => matches!(half >> 13, 0 | 2),
            // lui / auipc / addi, whole within `code`
            3 if i + 4 <= code.len() => match half & 0x7f {
                0x37 | 0x17 => true,
                0x13 => (half >> 12) & 7 == 0,
                _ => false,
            },
            _ => false,
        };
        (plain && rd != 0 && rd < gprs).then_some((i as u32, rd))
    })
}

/// en: A memory access that failed on the target (no memory at that address) is an answer for GDB
/// (EFAULT), not the end of the session; a probe that is lost is. ja: target 側で失敗した
/// memory access は GDB への返事(EFAULT)にする。session を終わらせるのは probe を失ったときだけ。
fn memory_error(e: DmiError) -> TargetError<DmiError> {
    match e {
        DmiError::OperationFailed(_) => TargetError::Errno(14),
        e => TargetError::Fatal(e),
    }
}

impl<T: DtmAccess> Target for Ch32Target<T> {
    type Arch = Rv32;
    type Error = DmiError;

    #[inline(always)]
    fn base_ops(&mut self) -> gdbstub::target::ext::base::BaseOps<'_, Self::Arch, Self::Error> {
        gdbstub::target::ext::base::BaseOps::SingleThread(self)
    }

    #[inline(always)]
    fn support_breakpoints(&mut self) -> Option<BreakpointsOps<'_, Self>> {
        Some(self)
    }

    fn support_target_description_xml_override(
        &mut self,
    ) -> Option<TargetDescriptionXmlOverrideOps<'_, Self>> {
        // Only an RV32E hart differs from the Arch's default (x0..x31 and pc).
        (self.gpr_count == 16).then_some(self)
    }

    fn support_monitor_cmd(&mut self) -> Option<MonitorCmdOps<'_, Self>> {
        Some(self)
    }

    fn support_memory_map(&mut self) -> Option<MemoryMapOps<'_, Self>> {
        self.host.is_some().then_some(self)
    }

    fn support_flash_operations(&mut self) -> Option<FlashOps<'_, Self>> {
        self.host.is_some().then_some(self)
    }
}

/// en: The memory map GDB gets: code flash at its alias and at 0x0800_0000, RAM elsewhere (GDB
/// refuses access outside the map, so the gaps are RAM too).
/// ja: GDB に渡す memory map。code flash は別名と 0x0800_0000、間と残りは RAM(map の外は GDB が読まない)。
fn memory_map_xml(map: FlashMap) -> String {
    const FLASH: u64 = 0x0800_0000;
    let size = u64::from(map.size);
    let mut x = String::from(
        "<?xml version=\"1.0\"?>\n<!DOCTYPE memory-map PUBLIC \"+//IDN gnu.org//DTD GDB Memory Map V1.0//EN\" \"http://sourceware.org/gdb/gdb-memory-map.dtd\">\n<memory-map>\n",
    );
    let flash = |x: &mut String, at: u64| {
        x.push_str(&format!(
            "<memory type=\"flash\" start=\"0x{at:x}\" length=\"0x{size:x}\"><property name=\"blocksize\">0x{:x}</property></memory>\n",
            map.block
        ));
    };
    let ram = |x: &mut String, from: u64, to: u64| {
        if to > from {
            x.push_str(&format!(
                "<memory type=\"ram\" start=\"0x{from:x}\" length=\"0x{:x}\"/>\n",
                to - from
            ));
        }
    };
    flash(&mut x, 0);
    ram(&mut x, size, FLASH);
    flash(&mut x, FLASH);
    ram(&mut x, FLASH + size, 0x1_0000_0000);
    x.push_str("</memory-map>\n");
    x
}

impl<T: DtmAccess> MemoryMap for Ch32Target<T> {
    fn memory_map_xml(
        &self,
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        let Some((_, map)) = &self.host else {
            return Ok(0);
        };
        let xml = memory_map_xml(*map);
        let xml = xml.as_bytes();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(xml.len());
        let n = (xml.len() - start).min(length).min(buf.len());
        buf[..n].copy_from_slice(&xml[start..start + n]);
        Ok(n)
    }
}

impl<T: DtmAccess> Flash for Ch32Target<T> {
    /// en: The erase is the write's: `flash_done` erases the pages the data touches.
    /// ja: 消去は書き込みの側(`flash_done` が書く page を消す)。
    fn flash_erase(&mut self, _start_addr: u32, _length: u32) -> TargetResult<(), Self> {
        Ok(())
    }

    fn flash_write(&mut self, start_addr: u32, data: &[u8]) -> TargetResult<(), Self> {
        let at = Self::flash_phys(start_addr);
        match self.pending_flash.last_mut() {
            Some((a, d)) if *a + d.len() as u32 == at => d.extend_from_slice(data),
            _ => self.pending_flash.push((at, data.to_vec())),
        }
        Ok(())
    }

    fn flash_done(&mut self) -> TargetResult<(), Self> {
        let mut segs = std::mem::take(&mut self.pending_flash);
        if segs.is_empty() {
            return Ok(());
        }
        segs.sort_by_key(|(a, _)| *a);
        // Joined where one ends where the next starts (GDB writes a section in several packets).
        let mut joined: Vec<(u32, Vec<u8>)> = Vec::new();
        for (a, d) in segs {
            match joined.last_mut() {
                Some((b, e)) if *b + e.len() as u32 == a => e.extend_from_slice(&d),
                _ => joined.push((a, d)),
            }
        }
        let Some((mut host, map)) = self.host.take() else {
            return Err(TargetError::NonFatal);
        };
        // Breakpoints patched into flash are part of the old image: taken out first, since a page
        // the new image does not fill keeps the rest of its content; GDB inserts its breakpoints
        // again before it runs the target.
        self.flash_bps.clear();
        let _ = self.write_flash_breakpoints();
        self.flash_pages.clear();
        let total: usize = joined.iter().map(|(_, d)| d.len()).sum();
        eprintln!("gdb: load: writing {total} bytes to code flash");
        let r = host.program(&mut self.dtm, &joined);
        self.let_go = false;
        self.host = Some((host, map));
        self.after_reset();
        match r {
            Ok(()) => {
                eprintln!("gdb: load: written and verified");
                Ok(())
            }
            Err(e) => {
                eprintln!("gdb: load failed: {e}");
                Err(TargetError::NonFatal)
            }
        }
    }
}

impl<T: DtmAccess> MonitorCmd for Ch32Target<T> {
    /// en: The `monitor` commands GDB front ends send to OpenOCD (cortex-debug, Arduino IDE 2):
    /// `reset halt` / `reset init`, `reset` / `reset run`, `halt`, `resume`, `gdb_sync`. An
    /// unknown one is answered with the list (GDB shows it), not an error.
    /// ja: GDB の front end が OpenOCD に送る `monitor` コマンド。知らないものには一覧を返す。
    fn handle_monitor_cmd(
        &mut self,
        cmd: &[u8],
        mut out: ConsoleOutput<'_>,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(cmd);
        let words: Vec<&str> = cmd.split_whitespace().collect();
        let said = |r: Result<(), String>, out: &mut ConsoleOutput<'_>, done: &str| match r {
            Ok(()) => outputln!(out, "{done}"),
            Err(e) => outputln!(out, "error: {e}"),
        };
        match words.as_slice() {
            ["reset", "halt"] | ["reset", "init"] => {
                let r = self.host_reset(true);
                said(r, &mut out, "target halted at its reset vector");
            }
            ["reset"] | ["reset", "run"] => {
                let r = self.host_reset(false);
                said(r, &mut out, "target reset and running");
            }
            ["halt"] => {
                let r = self.halt().map_err(|e| e.to_string());
                said(r, &mut out, "target halted");
            }
            ["resume"] => {
                self.let_go = true;
                self.restore_mailbox();
                let r = self.resume_hart().map_err(|e| e.to_string());
                said(r, &mut out, "target running");
            }
            ["gdb_sync"] => self.sync = true,
            ["shutdown"] => {
                // en: OpenOCD's words; the server ends after this answer (an IDE that cannot stop
                // the server's process, such as a Windows one started from WSL, ends it so).
                // ja: OpenOCD と同じ文。この答えの後にサーバーは終わる。
                self.shutdown
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                outputln!(out, "shutdown command invoked");
            }
            [] => {}
            _ => outputln!(
                out,
                "ch32rv: monitor commands: reset halt | reset init | reset [run] | halt | resume | gdb_sync | shutdown"
            ),
        }
        Ok(())
    }
}

impl<T: DtmAccess> TargetDescriptionXmlOverride for Ch32Target<T> {
    fn target_description_xml(
        &self,
        _annex: &[u8],
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        let xml = crate::arch::RV32E_TARGET_XML.as_bytes();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(xml.len());
        let n = (xml.len() - start).min(length).min(buf.len());
        buf[..n].copy_from_slice(&xml[start..start + n]);
        Ok(n)
    }
}

impl<T: DtmAccess> SingleThreadBase for Ch32Target<T> {
    fn read_registers(&mut self, regs: &mut Rv32CoreRegs) -> TargetResult<(), Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let gpr_count = self.gpr_count;
        let mut dm = self.dm();
        regs.x = [0; 32];
        regs.rv32e = gpr_count == 16;
        // On RV32E only x0..x15 exist; leave x16..x31 as zero (touching them raises cmderr).
        for i in 1..gpr_count {
            regs.x[i as usize] = dm.read_reg(RegName::Gpr(i)).map_err(TargetError::Fatal)?;
        }
        regs.pc = dm.read_reg(RegName::Pc).map_err(TargetError::Fatal)?;
        Ok(())
    }

    fn write_registers(&mut self, regs: &Rv32CoreRegs) -> TargetResult<(), Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let gpr_count = self.gpr_count;
        let start = self.host.as_ref().and_then(|(h, _)| h.start());
        let pc = start.filter(|_| regs.pc == 0).unwrap_or(regs.pc);
        let mut dm = self.dm();
        for i in 1..gpr_count {
            dm.write_reg(RegName::Gpr(i), regs.x[i as usize])
                .map_err(TargetError::Fatal)?;
        }
        dm.write_reg(RegName::Pc, pc).map_err(TargetError::Fatal)?;
        Ok(())
    }

    fn read_addrs(&mut self, start: u32, data: &mut [u8]) -> TargetResult<usize, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let bytes = self
            .read_asked(start, data.len() as u32)
            .map_err(memory_error)?;
        let n = bytes.len().min(data.len());
        data[..n].copy_from_slice(&bytes[..n]);
        self.hide_flash_breakpoints(start, &mut data[..n]);
        Ok(n)
    }

    fn write_addrs(&mut self, start: u32, data: &[u8]) -> TargetResult<(), Self> {
        self.hold().map_err(TargetError::Fatal)?;
        self.dm()
            .keep_trap_regs()
            .write_mem(start, data)
            .map_err(memory_error)?;
        Ok(())
    }

    #[inline(always)]
    fn support_resume(&mut self) -> Option<SingleThreadResumeOps<'_, Self>> {
        Some(self)
    }
}

impl<T: DtmAccess> SingleThreadResume for Ch32Target<T> {
    fn resume(&mut self, _signal: Option<Signal>) -> Result<(), Self::Error> {
        // Let go by a `monitor` command: it runs already, unless it stopped since.
        if std::mem::take(&mut self.let_go) && !self.is_halted()? {
            return Ok(());
        }
        // en: GDB steps off a breakpoint of its own before it goes on, not off one it set by the
        // other address. Only one it was told of: the step GDB makes off its own breakpoint may end
        // at one, which is then still to be hit.
        // ja: GDB は自分の breakpoint なら越えてから走らせるが、もう一方の番地のものは越えない。伝え済みの
        // 停止に限る(GDB が自分の breakpoint を越える step の先にあれば、それにはこれから当たる)。
        if let Some(at) = self.told_other.take()
            && self.dm().read_reg(RegName::Pc)? == at
        {
            self.step_own()?;
        }
        self.stepped = false;
        self.write_flash_breakpoints()?;
        self.restore_mailbox();
        self.resume_hart()
    }

    #[inline(always)]
    fn support_single_step(&mut self) -> Option<SingleThreadSingleStepOps<'_, Self>> {
        Some(self)
    }
}

impl<T: DtmAccess> SingleThreadSingleStep for Ch32Target<T> {
    fn step(&mut self, _signal: Option<Signal>) -> Result<(), Self::Error> {
        // `monitor gdb_sync`: report the stop GDB has not seen (after a `monitor reset halt`)
        // without stepping; the halted core reads as stopped at once.
        if std::mem::take(&mut self.sync) {
            return Ok(());
        }
        self.hold()?;
        self.told_other = None;
        self.stepped = true;
        self.step_own()
    }
}

impl<T: DtmAccess> Breakpoints for Ch32Target<T> {
    #[inline(always)]
    fn support_sw_breakpoint(&mut self) -> Option<SwBreakpointOps<'_, Self>> {
        Some(self)
    }

    #[inline(always)]
    fn support_hw_breakpoint(&mut self) -> Option<HwBreakpointOps<'_, Self>> {
        // en: With a memory map GDB asks for a hardware breakpoint (Z1) at every flash address by
        // itself ("automatically using hardware breakpoints for read-only addresses"), so a core
        // without triggers takes them too, as flash software breakpoints. Without a map, only a
        // core with trigger slots advertises them.
        // ja: memory map があると GDB は flash の番地に自分で Z1 を使うので、trigger の無い core も
        // 受けて flash の SW breakpoint で張る。map が無ければ trigger のある core だけ。
        if self.hw_trigger_count > 0 || self.host.is_some() {
            Some(self)
        } else {
            None
        }
    }

    #[inline(always)]
    fn support_hw_watchpoint(&mut self) -> Option<HwWatchpointOps<'_, Self>> {
        if self.data_triggers.is_some() {
            Some(self)
        } else {
            None
        }
    }
}

impl<T: DtmAccess> HwWatchpoint for Ch32Target<T> {
    fn add_hw_watchpoint(
        &mut self,
        addr: u32,
        len: u32,
        kind: WatchKind,
    ) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let ranges = self.data_triggers.unwrap_or(false);
        let mut w = Watch {
            addr,
            len,
            kind,
            slots: Vec::new(),
        };
        let used = self.hw_breakpoints.iter().map(|b| b.slot);
        let used: Vec<u32> = used
            .chain(
                self.watches
                    .iter()
                    .flat_map(|w| w.slots.iter().map(|s| s.0)),
            )
            .collect();
        let mut free = (0..self.hw_trigger_count).filter(|s| !used.contains(s));
        // More bytes than the free triggers cover: GDB tells the user.
        for (at, size) in watch_ranges(addr, len.min(1 << 14), kind, ranges) {
            let Some(slot) = free.next() else {
                return Ok(false);
            };
            w.slots.push((slot, at, size));
        }
        let set = len <= 1 << 14 && self.set_watch(&w).map_err(TargetError::Fatal)?;
        if set {
            self.watches.push(w);
        } else {
            for (slot, ..) in w.slots {
                let _ = self.dm().clear_hw_breakpoint(slot);
            }
        }
        Ok(set)
    }

    fn remove_hw_watchpoint(
        &mut self,
        addr: u32,
        len: u32,
        kind: WatchKind,
    ) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let at = |w: &Watch| w.addr == addr && w.len == len && w.kind == kind;
        let Some(pos) = self.watches.iter().position(at) else {
            return Ok(false);
        };
        for (slot, ..) in self.watches.remove(pos).slots {
            self.dm()
                .clear_hw_breakpoint(slot)
                .map_err(TargetError::Fatal)?;
        }
        Ok(true)
    }
}

impl<T: DtmAccess> HwBreakpoint for Ch32Target<T> {
    fn add_hw_breakpoint(&mut self, addr: u32, kind: usize) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        let Some(slot) = self.alloc_hw_slot() else {
            // Out of trigger slots (or none): a flash breakpoint, when the address is in flash.
            if self.host.is_some() {
                return self.add_flash_breakpoint(addr, if kind == 2 { 2 } else { 4 });
            }
            return Ok(false);
        };
        self.dm()
            .set_hw_breakpoint(slot, addr)
            .map_err(TargetError::Fatal)?;
        self.hw_breakpoints.push(HwBp { slot, addr });
        Ok(true)
    }

    fn remove_hw_breakpoint(&mut self, addr: u32, _kind: usize) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        if let Some(pos) = self.hw_breakpoints.iter().position(|b| b.addr == addr) {
            let bp = self.hw_breakpoints.remove(pos);
            self.dm()
                .clear_hw_breakpoint(bp.slot)
                .map_err(TargetError::Fatal)?;
            Ok(true)
        } else {
            Ok(self.remove_flash_breakpoint(addr))
        }
    }
}

impl<T: DtmAccess> SwBreakpoint for Ch32Target<T> {
    /// en: Set a breakpoint GDB asked for as "software" (Z0). We first try a RAM memory-patch
    /// (`ebreak`); if the write does not stick - the classic case being a flash address, where
    /// the DM `sw` silently no-ops - we transparently fall back to a hardware execute trigger
    /// when the core has a free slot. That makes plain `break` work on flash-resident code for
    /// V4-class cores (which expose triggers) without the risk of rewriting flash. Cores with no
    /// trigger module (V003/V103) can still set RAM breakpoints; a flash breakpoint there returns
    /// unsupported (a flash-patch approach is a follow-up).
    /// ja: GDB が Z0(software)で要求した breakpoint。まず RAM の memory patch(`ebreak`)を
    /// 試し、書き込みが定着しない(典型は flash 番地。DM の `sw` が無反応)場合は、空き HW slot が
    /// あれば HW execute trigger へ透過的にフォールバックし(flash 書き換えの危険なし)、trigger が
    /// 無ければ page 書き換えの flash software breakpoint へフォールバックする。これで trigger を
    /// 持たない core(V203 等)でも flash 上のコードに通常 `break` が効く(flash 書き換えの摩耗あり)。
    /// 順序は RAM → HW trigger → flash-patch。どれも不可なら未対応を返す。
    fn add_sw_breakpoint(&mut self, addr: u32, kind: usize) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        if self.code_in_ram
            && let Some(slot) = self.alloc_hw_slot()
        {
            self.dm()
                .set_hw_breakpoint(slot, addr)
                .map_err(TargetError::Fatal)?;
            self.hw_breakpoints.push(HwBp { slot, addr });
            return Ok(true);
        }
        // kind is the instruction size GDB expects (2 for RVC, 4 otherwise).
        let (patch, len): (&[u8], usize) = if kind == 2 {
            (&[0x02, 0x90], 2) // c.ebreak (0x9002, little-endian)
        } else {
            (&[0x73, 0x00, 0x10, 0x00], 4) // ebreak (0x00100073)
        };
        // Try a RAM memory-patch first. Scope the DM borrow so we can touch other fields after. Not
        // in code flash: it does not take one, and an `ebreak` still there from a breakpoint GDB
        // took out would look as if it had.
        let (stuck, original) = if Self::in_code_flash(addr) {
            (false, Vec::new())
        } else {
            let mut dm = self.dm().keep_trap_regs();
            let original = dm.read_mem(addr, len as u32).map_err(memory_error)?;
            dm.write_mem(addr, patch).map_err(memory_error)?;
            // The patch lands only in writable memory; a flash `sw` silently no-ops.
            let back = dm.read_mem(addr, len as u32).map_err(memory_error)?;
            let stuck = back == patch;
            if !stuck {
                let _ = dm.write_mem(addr, &original); // restore best-effort
            }
            (stuck, original)
        };
        if stuck {
            self.breakpoints.push(SwBp { addr, original });
            return Ok(true);
        }
        // Flash (or otherwise unwritable): prefer a free hardware trigger (no wear)...
        if let Some(slot) = self.alloc_hw_slot() {
            self.dm()
                .set_hw_breakpoint(slot, addr)
                .map_err(TargetError::Fatal)?;
            self.hw_breakpoints.push(HwBp { slot, addr });
            return Ok(true);
        }
        // ...otherwise fall back to a flash software breakpoint (page rewrite) when supported.
        self.add_flash_breakpoint(addr, len)
    }

    fn remove_sw_breakpoint(&mut self, addr: u32, _kind: usize) -> TargetResult<bool, Self> {
        self.hold().map_err(TargetError::Fatal)?;
        if let Some(pos) = self.breakpoints.iter().position(|b| b.addr == addr) {
            let bp = self.breakpoints.remove(pos);
            self.dm()
                .write_mem(addr, &bp.original)
                .map_err(memory_error)?;
            return Ok(true);
        }
        // It may have been satisfied by a hardware-trigger fallback (flash address).
        if let Some(pos) = self.hw_breakpoints.iter().position(|b| b.addr == addr) {
            let bp = self.hw_breakpoints.remove(pos);
            self.dm()
                .clear_hw_breakpoint(bp.slot)
                .map_err(TargetError::Fatal)?;
            return Ok(true);
        }
        // Or by a flash software breakpoint (page rewrite).
        Ok(self.remove_flash_breakpoint(addr))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A hart with four triggers behind a debug module: halt / resume, and CSRs over abstract
    /// commands, which fail while it runs.
    #[derive(Default)]
    struct Core {
        running: bool,
        data: [u32; 2],
        cmderr: u32,
        /// Memory accesses (commands that run the program buffer) raise an exception.
        no_memory: bool,
        /// Abstract commands that met a running hart.
        refused: u32,
        tselect: u32,
        tdata: [[u32; 2]; 4],
        dpc: u32,
        dcsr: u32,
        /// The triggers keep execute alone (a CH32X035's).
        execute_only: bool,
        /// a0, mcause, mtval: what an exception in the program buffer overwrites.
        trap: [u32; 3],
    }

    impl Core {
        fn csr(&mut self, n: u32) -> Option<&mut u32> {
            let slot = self.tselect as usize;
            match n {
                0x7a0 => Some(&mut self.tselect),
                0x7a1 => Some(&mut self.tdata[slot][0]),
                0x7a2 => Some(&mut self.tdata[slot][1]),
                0x7b0 => Some(&mut self.dcsr),
                0x7b1 => Some(&mut self.dpc),
                0x100a => Some(&mut self.trap[0]),
                0x342 => Some(&mut self.trap[1]),
                0x343 => Some(&mut self.trap[2]),
                _ => None,
            }
        }
    }

    impl DtmAccess for Core {
        fn hart_count(&self) -> Option<u32> {
            Some(1)
        }
        fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
            Ok(match addr {
                0x04 | 0x05 => self.data[usize::from(addr - 4)],
                0x11 if self.running => 0x0003_0c00,
                0x11 => 0x0000_0300,
                0x16 => self.cmderr << 8,
                _ => 0,
            })
        }
        fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
            match addr {
                0x04 | 0x05 => self.data[usize::from(addr - 4)] = value,
                0x10 if value & (1 << 31) != 0 => self.running = false,
                0x10 if value & (1 << 30) != 0 => self.running = true,
                0x16 => self.cmderr &= !(value >> 8),
                0x17 if self.running => {
                    self.cmderr = 4;
                    self.refused += 1;
                }
                0x17 if self.no_memory && value & (1 << 18) != 0 => {
                    self.cmderr = 3;
                    self.trap = [0, 5, 0x2000_0000];
                }
                0x17 => {
                    let (n, write, v) = (value & 0xffff, value & (1 << 16) != 0, self.data[0]);
                    let v = match n {
                        0x7a1 if self.execute_only => v & !0b1000_0011,
                        _ => v,
                    };
                    let got = match self.csr(n) {
                        // tselect takes only a slot that exists.
                        Some(_) if write && n == 0x7a0 && v > 3 => return Ok(()),
                        Some(r) if write => {
                            *r = v;
                            return Ok(());
                        }
                        // A trigger that is off still says what it is (mcontrol).
                        Some(r) if n == 0x7a1 => *r | 0x2000_0000,
                        Some(r) => *r,
                        None => 0,
                    };
                    if !write {
                        self.data[0] = got;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
    }

    /// A watched address that does not exist: the program keeps the registers the exception took.
    #[test]
    fn a_read_that_raises_an_exception_costs_the_program_nothing() {
        let mut core = Core {
            no_memory: true,
            trap: [0x1234, 11, 0x5678],
            ..Default::default()
        };
        let mut t = Ch32Target::new(&mut core, None).unwrap();
        assert!(t.read_addrs(0x2000_0000, &mut [0; 4]).is_err());
        assert_eq!(t.dtm.trap, [0x1234, 11, 0x5678]);
        assert!(t.write_addrs(0x2000_0000, &[1; 4]).is_err());
        assert_eq!(t.dtm.trap, [0x1234, 11, 0x5678]);
        assert!(t.readable.is_empty());
        t.dtm.no_memory = false;
        assert!(t.read_addrs(0x2000_03fe, &mut [0; 4]).is_ok());
        assert_eq!(t.readable.len(), 2);
    }

    /// A server that ended with its GDB (both killed) cleared nothing: the next one does, and keeps
    /// what the program set for itself.
    #[test]
    fn breakpoints_left_by_a_killed_server_go_at_the_next_attach() {
        let mut core = Core {
            tdata: [
                [0x2010_104c, 0],
                [0x2000_004c, 0x300],
                [0, 0],
                [0x2800_105a, 0x400],
            ],
            ..Default::default()
        };
        let t = Ch32Target::new(&mut core, None).unwrap();
        assert_eq!(t.left_triggers(), 2);
        assert_eq!(t.dtm.tdata[0][0], 0);
        assert_eq!(t.dtm.tdata[1][0], 0x2000_004c);
        assert_eq!(t.dtm.tdata[3][0], 0);
        assert_eq!(t.dtm.tselect, 0);
    }

    /// GDB gone without removing its breakpoints (killed), with the program
    /// stopped or running: no trigger stays set, and the program is left as it was.
    #[test]
    fn a_vanished_gdb_leaves_no_hardware_breakpoint() {
        for running in [false, true] {
            let mut core = Core::default();
            let mut t = Ch32Target::new(&mut core, None).unwrap();
            assert_eq!(t.hw_trigger_count(), 4);
            for addr in [0x100, 0x200] {
                assert!(t.add_hw_breakpoint(addr, 2).unwrap_or(false));
            }
            assert_eq!(t.dtm.tdata[1], [0x2800_105c, 0x200]);
            if running {
                t.resume(None).unwrap();
            }
            assert_eq!(t.dtm.running, running);
            assert!(t.take_out_breakpoints().is_empty());
            assert!(t.hw_breakpoints.is_empty());
            for slot in t.dtm.tdata {
                assert_eq!(slot[0], 0);
            }
            assert_eq!(t.dtm.running, running);
        }
    }

    /// `watch` on a variable, and a stop there; what a GDB that went away leaves set is cleared.
    #[test]
    fn a_watchpoint_takes_a_data_trigger_and_tells_its_stop() {
        let mut core = Core::default();
        let t = Ch32Target::new(&mut core, None).unwrap();
        // A part not known to stop at data accesses is not asked: its registers would say yes.
        assert!(!t.watchpoints_supported());
        let mut t = t.watchpoints(true);
        assert!(t.watchpoints_supported());
        assert_eq!(t.dtm.tdata[0][0], 0);
        // Four bytes stored to; one byte of a word stored to (the whole word is watched).
        let watch = |t: &mut Ch32Target<&mut Core>, at, len, kind| {
            t.add_hw_watchpoint(at, len, kind).unwrap_or(false)
        };
        assert!(watch(&mut t, 0x2000_0010, 4, WatchKind::Write));
        assert!(watch(&mut t, 0x2000_0021, 1, WatchKind::Write));
        assert!(watch(&mut t, 0x2000_0033, 1, WatchKind::Read));
        assert_eq!(t.dtm.tdata[0], [0x2800_10da, 0x2000_0011]);
        assert_eq!(t.dtm.tdata[1], [0x2800_10da, 0x2000_0021]);
        assert_eq!(t.dtm.tdata[2], [0x2800_1059, 0x2000_0033]);
        // Two words not in one aligned range need two triggers: one is free.
        assert!(!watch(&mut t, 0x2000_0044, 8, WatchKind::ReadWrite));
        assert_eq!(t.dtm.tdata[3][0], 0);
        t.dtm.dcsr = 2 << 6;
        assert_eq!(
            t.at_watchpoint().unwrap(),
            Some((WatchKind::Write, 0x2000_0010))
        );
        // Stopped by something else.
        t.dtm.dcsr = 1 << 6;
        assert_eq!(t.at_watchpoint().unwrap(), None);
        assert!(
            t.remove_hw_watchpoint(0x2000_0010, 4, WatchKind::Write)
                .unwrap_or(false)
        );
        assert!(watch(&mut t, 0x2000_0044, 8, WatchKind::ReadWrite));
        assert_eq!(t.dtm.tdata[0], [0x2800_10db, 0x2000_0045]);
        t.resume(None).unwrap();
        assert!(t.take_out_breakpoints().is_empty());
        assert!(t.dtm.running && t.dtm.tdata.iter().all(|s| s[0] == 0));
    }

    #[test]
    fn a_core_whose_triggers_only_execute_refuses_watchpoints() {
        let mut core = Core {
            execute_only: true,
            ..Default::default()
        };
        let mut t = Ch32Target::new(&mut core, None).unwrap().watchpoints(true);
        assert_eq!(t.hw_trigger_count(), 4);
        assert!(!t.watchpoints_supported() && t.support_hw_watchpoint().is_none());
    }

    #[test]
    fn a_watchpoint_is_made_of_aligned_ranges() {
        let store = WatchKind::Write;
        assert_eq!(watch_ranges(0x102, 2, store, true), [(0x100, 4)]);
        assert_eq!(
            watch_ranges(0x104, 12, store, true),
            [(0x104, 4), (0x108, 8)]
        );
        assert_eq!(watch_ranges(0x102, 2, WatchKind::Read, true), [(0x102, 2)]);
        assert_eq!(watch_ranges(0x102, 2, store, false), [(0x102, 1)]);
        assert_eq!(
            watch_ranges(0x100, 8, store, false),
            [(0x100, 1), (0x104, 1)]
        );
    }

    /// An address with no memory behind it is an error for GDB; the session goes on.
    #[test]
    fn a_failed_memory_access_does_not_end_the_session() {
        let mut core = Core {
            no_memory: true,
            ..Default::default()
        };
        let mut t = Ch32Target::new(&mut core, None).unwrap();
        let mut buf = [0; 16];
        assert!(matches!(
            t.read_addrs(0x2000_0000, &mut buf),
            Err(TargetError::Errno(14))
        ));
        assert!(matches!(
            t.write_addrs(0x2000_0000, &buf),
            Err(TargetError::Errno(14))
        ));
        assert!(matches!(
            t.add_sw_breakpoint(0x2000_0000, 2),
            Err(TargetError::Errno(14))
        ));
        assert!(t.add_hw_breakpoint(0x100, 2).unwrap_or(false));
    }

    /// The page rewrite is for code flash only: a breakpoint asked for at the option bytes or in a
    /// boot ROM is refused, whichever kind GDB asks for.
    #[test]
    fn a_breakpoint_outside_code_flash_rewrites_nothing() {
        let mut core = Core::default();
        let map = FlashMap {
            size: 0x1_0000,
            block: 128,
        };
        let mut t = Ch32Target::new(&mut core, Some((128, FlashProgMode::V103)))
            .unwrap()
            .with_host(Box::new(Resets), map);
        t.hw_trigger_count = 0;
        for addr in [0x1fff_f800, 0x1fff_f000, 0x4002_2000] {
            assert!(matches!(t.add_sw_breakpoint(addr, 2), Ok(false)));
            assert!(matches!(t.add_hw_breakpoint(addr, 2), Ok(false)));
        }
        assert!(t.flash_pages.is_empty() && t.flash_bps.is_empty());
    }

    /// A session on a part without triggers, with a real flash controller behind it, is a bench
    /// case (`gdb`, `killed-debugger`); here, what the server decides, with the pages given.
    fn with_page<'a>(core: &'a mut Core, own: &[u8], now: &[u8]) -> Ch32Target<&'a mut Core> {
        let mut t = Ch32Target::new(core, Some((8, FlashProgMode::Buffered))).unwrap();
        t.hw_trigger_count = 0;
        t.flash_pages.push(FlashPage {
            page_addr: 0x0800_0100,
            pristine: own.to_vec(),
            current: now.to_vec(),
        });
        t
    }

    // c.addi s0, -1 / lw a0, -4(s6) / c.nop, and c.ebreak over the first.
    const OWN: [u8; 8] = [0x7d, 0x14, 0x03, 0x25, 0xcb, 0xff, 0x01, 0x00];
    const PATCHED: [u8; 8] = [0x02, 0x90, 0x03, 0x25, 0xcb, 0xff, 0x01, 0x00];

    #[test]
    fn gdb_reads_its_own_code_under_a_flash_breakpoint() {
        let mut core = Core::default();
        let t = with_page(&mut core, &OWN, &PATCHED);
        for start in [0x0fe, 0x0800_00fe] {
            let mut read = [[0xaa, 0xbb].as_slice(), &PATCHED].concat();
            t.hide_flash_breakpoints(start, &mut read);
            assert_eq!(read, [[0xaa, 0xbb].as_slice(), &OWN].concat());
        }
    }

    /// Taken out and put back between two runs, the usual round of GDB, a breakpoint costs no write.
    #[test]
    fn a_breakpoint_put_back_before_the_hart_runs_writes_nothing() {
        let mut core = Core::default();
        let mut t = with_page(&mut core, &OWN, &PATCHED);
        t.flash_takes.insert(0x0800_0100);
        t.flash_bps.push(FlashBp {
            addr: 0x100,
            len: 2,
        });
        assert!(t.remove_sw_breakpoint(0x100, 2).unwrap_or(false));
        assert!(t.add_sw_breakpoint(0x100, 2).unwrap_or(false));
        assert!(matches!(t.reprogram_flash_page(8, 0x0800_0100), Ok(false)));
    }

    /// The step off a breakpoint: an instruction that only writes a register needs no page write.
    #[test]
    fn a_step_from_a_flash_breakpoint_runs_the_covered_instruction() {
        let mut core = Core::default();
        let mut t = with_page(&mut core, &OWN, &PATCHED);
        t.dtm.dpc = 0x100;
        assert!(t.step_over_flash_breakpoint().unwrap());
        assert_eq!(t.dtm.dpc, 0x102);
        // The next one is the program's own already: an ordinary step.
        assert!(!t.step_over_flash_breakpoint().unwrap());
        assert_eq!(t.flash_pages.len(), 1);
    }

    /// One page, whichever of its two addresses a breakpoint is set by; a stop at one GDB knows by
    /// the other address only is told apart, and stays set after the step off it.
    #[test]
    fn a_flash_breakpoint_by_the_other_address_is_the_same_page() {
        let mut core = Core::default();
        let mut t = with_page(&mut core, &OWN, &PATCHED);
        t.flash_takes.insert(0x0800_0100);
        assert!(t.add_sw_breakpoint(0x0800_0100, 2).unwrap_or(false));
        assert_eq!(t.flash_pages.len(), 1);
        assert!(matches!(t.reprogram_flash_page(8, 0x0800_0100), Ok(false)));
        t.dtm.dpc = 0x100;
        assert!(t.at_other_address_breakpoint().unwrap());
        assert!(t.step_over_flash_breakpoint().unwrap());
        assert_eq!((t.dtm.dpc, t.flash_bps.len()), (0x102, 1));
        assert!(!t.at_other_address_breakpoint().unwrap());
        // Both set: GDB knows this one.
        t.dtm.dpc = 0x100;
        assert!(t.add_sw_breakpoint(0x100, 2).unwrap_or(false));
        assert_eq!(t.flash_pages.len(), 1);
        assert!(!t.at_other_address_breakpoint().unwrap());
    }

    #[test]
    fn a_record_names_the_patched_pages_only() {
        let at = std::env::temp_dir().join(format!("ch32rv-flashbp-{}", std::process::id()));
        let mut core = Core::default();
        let mut t = with_page(&mut core, &OWN, &PATCHED);
        t.flash_record = Some(at.clone());
        t.record_flash(None);
        let text = std::fs::read_to_string(&at).unwrap();
        let kept: Vec<_> = text.lines().filter_map(record_line).collect();
        assert_eq!(kept, [(0x0800_0100, OWN.to_vec(), PATCHED.to_vec())]);
        // About to be restored: still named until it is.
        t.record_flash(Some((0, &OWN.to_vec())));
        assert!(at.exists());
        t.flash_pages[0].current = OWN.to_vec();
        t.record_flash(None);
        assert!(!at.exists());
        assert_eq!(record_line("zz 00 00"), None);
        assert_eq!(record_line("08000000 00"), None);
    }

    /// Only an instruction that writes one register and nothing else is stepped for a refetch.
    #[test]
    fn a_refetch_steps_only_an_instruction_that_writes_a_register() {
        // lui s9 / addi s9, s9, 0x34 / c.addi s0, -1 / c.li a5, 1
        assert_eq!(register_only(&[0xb7, 0x2c, 0x00, 0x20], 32), Some((0, 25)));
        assert_eq!(register_only(&[0x93, 0x8c, 0x4c, 0x03], 32), Some((0, 25)));
        assert_eq!(register_only(&[0x7d, 0x14], 32), Some((0, 8)));
        assert_eq!(register_only(&[0x85, 0x47], 32), Some((0, 15)));
        // x25 does not exist on RV32E; a 4-byte instruction cut off at the end is not taken.
        assert_eq!(register_only(&[0xb7, 0x2c, 0x00, 0x20], 16), None);
        assert_eq!(register_only(&[0xb7, 0x2c], 32), None);
        // jal, lw, sb, c.beqz, c.ebreak, c.nop
        for code in [
            &[0xef, 0xf0, 0xcf, 0xf1][..],
            &[0x03, 0x25, 0xcb, 0xff],
            &[0xa3, 0x8b, 0x0b, 0x00],
            &[0x0d, 0xcd],
            &[0x02, 0x90],
            &[0x01, 0x00],
        ] {
            assert_eq!(register_only(code, 32), None, "{code:x?}");
        }
    }

    /// A host whose reset stops the hart at its reset vector.
    struct Resets;

    impl Host<&mut Core> for Resets {
        fn reset_halt(&mut self, dtm: &mut &mut Core) -> Result<(), String> {
            dtm.running = false;
            Ok(())
        }
        fn program(&mut self, _: &mut &mut Core, _: &[(u32, Vec<u8>)]) -> Result<(), String> {
            Ok(())
        }
    }

    /// `monitor reset` lets the hart run while GDB takes it for stopped: whatever GDB does next, no
    /// abstract command meets a running hart (a CH32V103 is lost by one).
    #[test]
    fn after_a_monitor_reset_no_command_meets_a_running_hart() {
        let mut core = Core::default();
        let map = FlashMap {
            size: 0x1_0000,
            block: 128,
        };
        let mut t = Ch32Target::new(&mut core, None)
            .unwrap()
            .with_host(Box::new(Resets), map);
        t.host_reset(false).unwrap();
        assert!(t.dtm.running);
        // `continue`: it runs already, and goes on.
        t.resume(None).unwrap();
        assert!(t.dtm.running);
        // A breakpoint (or registers) in between stops it, and `continue` lets it run again.
        t.host_reset(false).unwrap();
        assert!(t.add_hw_breakpoint(0x100, 2).unwrap_or(false));
        assert!(!t.dtm.running);
        t.resume(None).unwrap();
        assert!(t.dtm.running);
        // Stopped by the breakpoint after a reset, before GDB says `continue`: it is let go.
        t.host_reset(false).unwrap();
        t.dtm.running = false;
        t.resume(None).unwrap();
        assert!(t.dtm.running);
        assert_eq!(t.dtm.refused, 0);
        assert_eq!(t.dtm.tdata[0], [0x2800_105c, 0x100]);
    }

    /// A host of a hart that starts elsewhere than at the image's entry.
    struct StartsAt(u32);

    impl Host<&mut Core> for StartsAt {
        fn reset_halt(&mut self, dtm: &mut &mut Core) -> Result<(), String> {
            dtm.running = false;
            Ok(())
        }
        fn program(&mut self, _: &mut &mut Core, _: &[(u32, Vec<u8>)]) -> Result<(), String> {
            Ok(())
        }
        fn start(&self) -> Option<u32> {
            Some(self.0)
        }
    }

    /// GDB's `load` ends by setting pc to the image's entry: on a hart that does not start there,
    /// 0 becomes the hart's own start, and any other address is taken as it is.
    #[test]
    fn the_entry_becomes_the_harts_own_start() {
        let map = FlashMap {
            size: 0x1_0000,
            block: 256,
        };
        let mut core = Core::default();
        let mut t = Ch32Target::new(&mut core, None)
            .unwrap()
            .with_host(Box::new(StartsAt(0x0800_0400)), map);
        let mut regs = Rv32CoreRegs::default();
        t.write_registers(&regs).ok().unwrap();
        assert_eq!(t.dtm.dpc, 0x0800_0400);
        regs.pc = 0x200a_0260;
        t.write_registers(&regs).ok().unwrap();
        assert_eq!(t.dtm.dpc, 0x200a_0260);
    }

    /// Code copied to RAM at startup: a plain breakpoint takes a trigger while one is free.
    #[test]
    fn a_breakpoint_in_copied_code_takes_a_trigger_first() {
        let mut core = Core::default();
        let mut t = Ch32Target::new(&mut core, None).unwrap().code_in_ram(true);
        for n in 0..4 {
            let at = 0x2010_0000 + 2 * n;
            assert!(t.add_sw_breakpoint(at, 2).ok().unwrap());
        }
        assert_eq!(t.hw_breakpoints.len(), 4);
        assert!(t.breakpoints.is_empty());
        assert!(t.remove_sw_breakpoint(0x2010_0002, 2).ok().unwrap());
        assert_eq!(t.hw_breakpoints.len(), 3);
    }
}
