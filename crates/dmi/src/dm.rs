//! en: RISC-V Debug Module operations over a [`DtmAccess`] transport. Implemented against the
//! RISC-V External Debug Support spec and cross-checked with the QingKe debug manual; the
//! abstract-command encodings are transcribed from wlink (MIT/Apache-2.0) and verified on
//! live targets. Memory access uses program-buffer instructions (`lw`/`sw` + `ebreak`) the
//! same way wlink and minichlink do.
//!
//! ja: [`DtmAccess`] 上の RISC-V Debug Module 操作。RISC-V External Debug Support 仕様に
//! 沿い、QingKe debug manual と突き合わせた。abstract command の符号は wlink から転記し
//! 実機で裏を取る。memory access は program buffer 命令(`lw`/`sw` + `ebreak`)を使う。

use crate::{DmiError, DmiOp, DtmAccess};

/// en: Encode up to 3 host->target bytes into a data0 word with bit7 clear (the target's
/// poll() takes them). The count is biased by 4 like the target->host direction (minichlink
/// `appendword |= i + 4`; ch32fun/SerialDMDATA read `count > 4`). Empty input encodes to 0 (a
/// bare ACK).
/// ja: host→target の最大 3 byte を bit7 クリアの data0 word に符号化。count は target→host と
/// 同じく 4 バイアス(minichlink `i + 4`、target 側は `count > 4` で判定)。空なら 0=ただの ACK。
fn encode_host_input(input: &[u8]) -> u32 {
    let n = input.len().min(3);
    if n == 0 {
        return 0;
    }
    let mut word = 0u32;
    for (i, &b) in input.iter().take(3).enumerate() {
        word |= u32::from(b) << (8 * (i + 1));
    }
    // Low byte carries count + 4 (no bit7: this is a host->target frame).
    word | (n as u32 + 4)
}

/// Result of one [`DebugModule::dmdata_poll`] cycle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DmdataPoll {
    /// Target->host payload (empty when no frame was pending).
    pub received: Vec<u8>,
    /// How many leading bytes of `host_input` were handed to the target (0..=3).
    pub sent: usize,
}

/// en: What one [`DebugModule::sdi_poll`] found in the mailbox.
/// ja: [`DebugModule::sdi_poll`] 1 回で郵便受けに見たもの。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SdiPoll {
    /// The characters of an SDI frame (empty when the mailbox held none).
    pub received: Vec<u8>,
    /// A word of another framing sat in the mailbox (dmdata / dmseq: bit 7 set), left untouched.
    pub other: bool,
}

/// en: Which console's framing a mailbox (DATA0 / DATA1) holds, judged by the word's shape alone:
/// WCH SDI_Printf (bit 7 clear, count 1..=7), dmseq (bit 7 set and its CRC holds), dmdata (bit 7
/// set, `0x80 | (count + 4)` with count 0..=7, no dmseq CRC). Nothing is written.
/// ja: 郵便受け(DATA0 / DATA1)の語の形だけで、どの console の framing かを決める。何も書かない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxShape {
    Empty,
    Sdi,
    Dmseq,
    Dmdata,
    /// Something else (what attach / flash left: 0xffffffff, 0xe339e339).
    Other,
}

#[must_use]
pub fn mailbox_shape(d0: u32, d1: u32) -> MailboxShape {
    if d0 == 0 {
        MailboxShape::Empty
    } else if is_sdi_frame(d0) {
        MailboxShape::Sdi
    } else if crate::dmseq::is_frame(d0, d1) {
        MailboxShape::Dmseq
    } else if d0 & 0x80 != 0 && (4..=11).contains(&(d0 & 0x3f)) {
        MailboxShape::Dmdata
    } else {
        MailboxShape::Other
    }
}

/// en: Whether `word` (DATA0) is a WCH SDI_Printf frame: bit 7 clear and a count of 1..=7 in the
/// low byte. dmdata / dmseq target words have bit 7 set, so the two never read as each other.
/// ja: `word`(DATA0)が WCH の SDI_Printf の frame か: bit 7 が 0 で、低 byte の文字数が 1..=7。
pub fn is_sdi_frame(word: u32) -> bool {
    (1..=7).contains(&(word & 0xff))
}

// Debug Module register addresses (DMI address space).
pub(crate) const DMDATA0: u8 = 0x04;
pub(crate) const DMDATA1: u8 = 0x05;
const DMCONTROL: u8 = 0x10;
/// mcontrol `match` = 1: a naturally aligned power-of-two range.
const MATCH_NAPOT: u32 = 1 << 7;
const DMSTATUS: u8 = 0x11;
const DMABSTRACTCS: u8 = 0x16;
const DMCOMMAND: u8 = 0x17;
const DMABSTRACTAUTO: u8 = 0x18;
const DMPROGBUF0: u8 = 0x20;
const DMPROGBUF1: u8 = 0x21;
const DMPROGBUF2: u8 = 0x22;

// DMSTATUS bit masks.
const DMSTATUS_ALLRUNNING: u32 = 1 << 11;
const DMSTATUS_ANYRUNNING: u32 = 1 << 10;
const DMSTATUS_ALLHALTED: u32 = 1 << 9;
const DMSTATUS_ALLRESUMEACK: u32 = 1 << 17;
const DMSTATUS_ANYHALTED: u32 = 1 << 8;
const DMSTATUS_ANYNONEXISTENT: u32 = 1 << 14;
const DMSTATUS_ALLNONEXISTENT: u32 = 1 << 15;
/// The most harts looked for past hart 0 (a CH32H417 has 2).
const MAX_OTHER_HARTS: u32 = 4;

// ABSTRACTCS fields.
const ABSTRACTCS_BUSY: u32 = 1 << 12;
const ABSTRACTCS_CMDERR_SHIFT: u32 = 8;
const ABSTRACTCS_CMDERR_MASK: u32 = 0x7 << ABSTRACTCS_CMDERR_SHIFT;

/// en: A named register for `dbg reg` (docs/cli.ja.md §4.4).
/// ja: `dbg reg` 用の名前付きレジスタ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegName {
    /// General-purpose register x0..x31 (abstract regno 0x1000 + n).
    Gpr(u8),
    /// Program counter, read as CSR dpc (0x7b1).
    Pc,
    /// Control/status register by number.
    Csr(u16),
}

impl RegName {
    /// The abstract-command register number.
    fn abstract_regno(self) -> u16 {
        match self {
            RegName::Gpr(n) => 0x1000 + u16::from(n),
            // dpc holds the PC while halted.
            RegName::Pc => 0x7b1,
            RegName::Csr(c) => c,
        }
    }
}

/// en: Debug Module driver. Borrows a [`DtmAccess`] transport for the duration of a session.
/// ja: Debug Module ドライバ。セッション中 [`DtmAccess`] transport を借用する。
pub struct DebugModule<'a, T: DtmAccess> {
    dtm: &'a mut T,
    /// en: The DM's harts, counted the first time an abstract command is issued (None: not yet).
    /// ja: DM の hart の数(最初の抽象コマンドで数える)。
    harts: Option<u32>,
    /// en: Other harts this module halted while it used DATA0 / DATA1, to run again.
    /// ja: DATA0 / DATA1 を使う間にこの module が止めたほかの hart(後で走らせ直す)。
    parked: Vec<u32>,
    /// en: The hart selected when the others were looked at, selected again after: a transport
    /// may follow DMCONTROL writes to know its selection (a WCH-Link does), so it cannot be asked
    /// again once another hart was selected. ja: ほかの hart を見る前に選んでいた hart(後で戻す)。
    /// DMCONTROL の書き込みで選択を覚える transport(WCH-Link)には、後から聞き直せない。
    home: u32,
    /// en: Unlock the BOOT area too (FLASH_BOOT_MODEKEYR) on every FLASH-controller unlock, so
    /// the page erase / program reach it. ja: FLASH の鍵を外すたびに BOOT 領域の鍵も外す。
    boot_area: bool,
    /// See [`Self::keep_trap_regs`].
    keep_trap: bool,
    /// An abstract command since [`Self::keeping_scratch`] began ended in an exception (cmderr 3).
    raised: bool,
    /// The debug module turned out to have no `abstractauto` ([`Self::autoexec_taken`]).
    no_auto: bool,
}

impl<'a, T: DtmAccess> DebugModule<'a, T> {
    pub fn new(dtm: &'a mut T) -> Self {
        Self {
            dtm,
            harts: None,
            parked: Vec::new(),
            home: 0,
            boot_area: false,
            keep_trap: false,
            raised: false,
            no_auto: false,
        }
    }

    /// en: For memory at an address nobody has tried yet, of a program that is to run on: a0, mcause
    /// and mtval are read before each [`Self::read_mem`] / [`Self::write_mem`] and put back if the
    /// access raised an exception. The chip writes them then (a0 = 0, the cause, the address),
    /// though the hart stays in debug mode; mepc, mstatus and the other registers stay ([core],
    /// raw DMI on a CH32H417; CH32V407 and X315 alike, 2026-12-29).
    /// ja: まだ確かめていない番地の読み書き用。program buffer の中で例外が起きると、石が a0・mcause・
    /// mtval を書き換えるので、先に控えて、例外のときに戻す(H417・V407・X315)。
    pub fn keep_trap_regs(mut self) -> Self {
        self.keep_trap = true;
        self
    }

    /// en: Make the FLASH-controller operations reach the BOOT area (system memory): every unlock
    /// then also writes the keys to FLASH_BOOT_MODEKEYR, in the order KEYR, BOOT_MODEKEYR,
    /// MODEKEYR (the V003 updater ch32_user_bootloader_flasher; wch-protocols
    /// custom-bootloader.ja.md §2a). Each operation locks again at its end, so each unlocks anew.
    /// ja: FLASH の操作を BOOT 領域に届かせる。鍵を外すたびに BOOT_MODEKEYR にも書く。
    pub fn set_boot_area(&mut self, on: bool) {
        self.boot_area = on;
    }

    /// en: DMCONTROL with hart `k` selected (hartsello / hartselhi) and dmactive.
    /// ja: hart `k` を選んだ DMCONTROL。
    fn select(&mut self, k: u32, bits: u32) -> Result<(), DmiError> {
        let selection = ((k & 0x3ff) << 16) | (((k >> 10) & 0x3ff) << 6);
        self.write(DMCONTROL, bits | 1 | selection)
    }

    /// en: How many harts the DM has. Hart k exists when hartsel = k is kept (read back) and
    /// DMSTATUS does not say allnonexistent. The count is trusted only when the hart after the
    /// last one is reported nonexistent (a CH32H417: k = 1 exists, k = 2 sets bits 14/15); a DM
    /// that keeps any hartsel and never says nonexistent (CH32V103) and one that drops it back to
    /// 0 (the other CH32) count as one hart.
    /// ja: DM の hart の数。hartsel = k が残り allnonexistent が立たなければ有る。最後の次で
    /// nonexistent と言う DM のときだけ数を信じ、それ以外(V103、ほかの CH32)は 1 とする。
    fn hart_count(&mut self) -> Result<u32, DmiError> {
        if let Some(n) = self.harts {
            return Ok(n);
        }
        let mut n = 1;
        for k in 1..=MAX_OTHER_HARTS + 1 {
            self.select(k, 0)?;
            let kept = (self.read(DMCONTROL)? >> 16) & 0x3ff == k & 0x3ff;
            let s = self.read(DMSTATUS)?;
            if !kept {
                break;
            }
            if s & DMSTATUS_ALLNONEXISTENT != 0 {
                n = k;
                break;
            }
            if k == MAX_OTHER_HARTS + 1 {
                // Never said nonexistent: not countable.
                n = 1;
            }
        }
        self.select(self.home, 0)?;
        self.harts = Some(n);
        Ok(n)
    }

    /// en: Halt the other harts that run before DATA0 / DATA1 are used: a program on one of them
    /// (a CH32H417's V5F with a dmseq console) puts its frame back into the shared DATA0 in the
    /// middle of an abstract command on the selected hart, and the command's result comes back
    /// as that frame. Each running one is halted and noted; one already halted is left alone
    /// (someone else stopped it). hartsel is written again before each hart's state is read (a
    /// CH32 link may drop it back to 0). Done once; [`Self::resume`] and drop run them again.
    /// ja: DATA0 / DATA1 を使う前に、走っているほかの hart を止める。止めたものだけ覚え、
    /// 止まっていたものには触らない。
    fn park_others(&mut self) -> Result<(), DmiError> {
        if self.harts.is_some() {
            return Ok(());
        }
        self.home = self.dtm.selected_hart();
        let n = match self.dtm.hart_count() {
            Some(n) => {
                self.harts = Some(n);
                n
            }
            None => self.hart_count()?,
        };
        if n <= 1 {
            return Ok(());
        }
        let home = self.home;
        for k in (0..n).filter(|&k| k != home) {
            self.select(k, 0)?;
            let s = self.read(DMSTATUS)?;
            // en: Only a hart that runs: one halted (by someone else), nonexistent, or unavailable
            // (a CH32H417's V5F asleep after a reset until core 0 wakes it: a halt request to it
            // left the debug pins unanswered until a power cycle) is left alone.
            // ja: 走っている hart だけ止める。止まっている、無い、unavailable(reset の後、core 0 が
            // 起こすまで眠っている H417 の V5F。haltreq を送ると電源を切るまでデバッグの端子が応えなく
            // なった)ものには触らない。
            if s & DMSTATUS_ANYNONEXISTENT != 0 || s & DMSTATUS_ALLRUNNING == 0 {
                continue;
            }
            let mut halted = false;
            for _ in 0..64 {
                self.select(k, 0x8000_0000)?;
                self.select(k, 0x8000_0000)?;
                if self.read(DMSTATUS)? & DMSTATUS_ALLHALTED != 0 {
                    halted = true;
                    break;
                }
            }
            self.select(k, 0)?;
            if halted {
                self.parked.push(k);
            }
        }
        self.select(home, 0)
    }

    /// en: Run again the harts [`Self::park_others`] halted (one resumereq each, then the ack).
    /// ja: 止めた hart を走らせ直す。
    fn unpark_others(&mut self) -> Result<(), DmiError> {
        let parked = std::mem::take(&mut self.parked);
        self.harts = None;
        if parked.is_empty() {
            return Ok(());
        }
        for k in parked {
            self.select(k, 0)?;
            if self.read(DMSTATUS)? & DMSTATUS_ALLHALTED == 0 {
                continue;
            }
            for _ in 0..16 {
                self.select(k, 0x4000_0000)?;
                self.select(k, 0x4000_0000)?;
                if self.read(DMSTATUS)? & (DMSTATUS_ALLRESUMEACK | DMSTATUS_ALLRUNNING) != 0 {
                    break;
                }
            }
            self.select(k, 0)?;
        }
        self.select(self.home, 0)
    }

    /// An abstract-command sequence (it uses DATA0 / DATA1): the other harts are halted first.
    fn command_sequence(&mut self, ops: &[DmiOp]) -> Result<Vec<u32>, DmiError> {
        self.park_others()?;
        self.dtm.dmi_sequence(ops)
    }

    fn write_control(&mut self, value: u32) -> Result<(), DmiError> {
        let hart = self.dtm.selected_hart();
        let selection = ((hart & 0x3ff) << 16) | (((hart >> 10) & 0x3ff) << 6);
        self.write(DMCONTROL, value | selection)
    }

    pub(crate) fn write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
        self.dtm.dmi_write(addr, value)
    }

    pub(crate) fn read(&mut self, addr: u8) -> Result<u32, DmiError> {
        self.dtm.dmi_read(addr)
    }

    /// Raw DMI read for diagnostics (`dbg dmi read`).
    pub fn raw_dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
        self.read(addr)
    }

    /// Clear a sticky abstract-command error (cmderr) by writing 1s to the field.
    fn clear_cmderr(&mut self) -> Result<(), DmiError> {
        self.write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK)
    }

    /// en: True if the hart is halted (DMSTATUS all/any-halted).
    /// ja: hart が halt 状態か(DMSTATUS all/any-halted)。
    pub fn is_halted(&mut self) -> Result<bool, DmiError> {
        let s = self.read(DMSTATUS)?;
        Ok(s & DMSTATUS_ALLHALTED != 0 && s & DMSTATUS_ANYHALTED != 0)
    }

    /// en: True if the hart is running (DMSTATUS all/any-running). Used by `--confirm-run`.
    /// ja: hart が実行中か(DMSTATUS all/any-running)。`--confirm-run` で使う。
    /// en: Acknowledge a hart reset (DMCONTROL `ackhavereset`, bit 28, with `dmactive`). The
    /// Debug Module latches `havereset` in DMSTATUS after a reset and, on some implementations,
    /// keeps reporting the pre-reset halt state until the reset is acknowledged. Clears any
    /// pending halt/resume request as a side effect (they are written as 0 here).
    /// ja: hart のリセットを ack する(DMCONTROL の `ackhavereset` bit28 + `dmactive`)。DM はリセット後
    /// に DMSTATUS の `havereset` を立て、実装によっては ack まで halt 状態の表示が更新されない。
    /// haltreq/resumereq は 0 で書くので、保留中の要求は同時に消える。
    pub fn ack_have_reset(&mut self) -> Result<(), DmiError> {
        self.write_control(0x1000_0001)
    }

    /// en: Raw DMSTATUS (`0x11`), for diagnostics and for callers that need to interpret the
    /// per-hart state bits themselves. ja: 生の DMSTATUS(`0x11`)。診断と、状態 bit を自前で
    /// 解釈したい呼び出し側向け。
    pub fn dmstatus(&mut self) -> Result<u32, DmiError> {
        self.read(DMSTATUS)
    }

    pub fn is_running(&mut self) -> Result<bool, DmiError> {
        let s = self.read(DMSTATUS)?;
        Ok(s & DMSTATUS_ALLRUNNING != 0 && s & DMSTATUS_ANYRUNNING != 0)
    }

    /// en: Resume a halted hart (DMCONTROL `resumereq`) and wait for it to run, the mirror image
    /// of [`Self::halt`]. The request has to be re-asserted until DMSTATUS reports the hart
    /// running: on the CH32V00x line a single `resumereq` write is simply not taken (measured on a
    /// CH32V006K8U6 + WCH-LinkE - the hart stayed `allhalted` forever, so `monitor --source dmdata`
    /// polled a mailbox that nobody was filling and printed nothing; the second write resumes it).
    /// A latched hart reset is acknowledged first, because DMSTATUS keeps reporting the pre-reset
    /// state until it is. The request bit is cleared once the hart runs, so a later halt request is
    /// not racing a still-asserted resume.
    /// ja: halt 中の hart を resume し、走り出すまで待つ([`Self::halt`] の対)。DMSTATUS が running を
    /// 返すまで resumereq を打ち直す: CH32V00x では 1 回の書込が通らない(CH32V006K8U6 + WCH-LinkE で
    /// 実測。hart は `allhalted` のまま = `monitor --source dmdata` が誰も書かない mailbox を polling
    /// して無出力。2 回目で resume する)。先に havereset を ack するのは、ack まで DMSTATUS が
    /// reset 前の状態を返し続けるため。running 後は要求 bit を落とす。
    pub fn resume(&mut self) -> Result<(), DmiError> {
        self.unpark_others()?;
        self.ack_have_reset()?;
        for _ in 0..16 {
            self.write_control(0x4000_0001)?;
            // en: `resumeack` and not just `allrunning`: a hart that resumes into an immediate
            // breakpoint is halted again by the time this read lands, but it did take the request.
            // The DM clears the ack when the hart halts on a request, so it cannot be stale here.
            // ja: `allrunning` だけでなく `resumeack` も見る(resume 直後に breakpoint で止まる
            // hart はこの read の時点で既に halt しているが、要求は通っている)。
            let s = self.read(DMSTATUS)?;
            if s & (DMSTATUS_ALLRUNNING | DMSTATUS_ALLRESUMEACK) != 0 {
                // Drop resumereq; leaving it asserted would race the next halt request.
                self.write_control(0x0000_0001)?;
                return Ok(());
            }
        }
        Err(DmiError::OperationFailed("hart did not resume".to_owned()))
    }

    /// en: Reset the hart and catch it *at its reset vector*, over DMI: assert `ndmreset` together
    /// with `haltreq`, then release the reset with `haltreq` still asserted, so the hart enters
    /// debug mode out of reset before it can execute anything.
    ///
    /// The probe's own soft reset (`0x0b 0x01`) is no substitute, and what it does depends on the
    /// probe firmware. On a CH549 WCH-Link (fw 2.12) + CH32V103 the image started right after it,
    /// so a halt sent afterwards is a race the host loses on a slow link: the hart was already at
    /// `dpc = 0x2e`, ~11 instructions in and past its first semihosting call - which is why `run
    /// --exit-on semihosting` sat until its cap there - and re-attaching did not help (the hart
    /// stayed where the flash stub left it, `dpc = 0x200002ea` in SRAM). A WCH-LinkE (fw 2.22)
    /// raises `haltreq` and then issues a PFIC system reset, so its hart comes up halted (wire
    /// capture, 2026-09-25; wch-protocols `protocols/pc-to-link.ja.md#cmd-soft-reset`) - the reason the same image ran
    /// fine through a LinkE. This DMI reset-halt is correct on both.
    /// ja: hart を reset し、**reset vector で捕まえる**(DMI 経由): `ndmreset` と `haltreq` を同時に
    /// 立て、`haltreq` を保持したまま reset を解除する。hart は何も実行する前に debug mode へ入る。
    ///
    /// probe 自身の soft reset(`0x0b 0x01`)は代わりにならず、動きも probe の firmware で違う。
    /// CH549 の WCH-Link(fw 2.12)+ CH32V103 では reset 直後に image が走り出し、後から送る halt は
    /// 遅いリンクでは負ける: hart は既に `dpc = 0x2e`(11 命令ほど進み、最初の semihosting 呼出の後)で、
    /// `run --exit-on semihosting` が cap まで待った原因。再 attach も効かなかった(hart は flash stub が
    /// 残した `dpc = 0x200002ea` = SRAM に居座る)。WCH-LinkE(fw 2.22)は `haltreq` を立ててから PFIC の
    /// system reset を出すので hart は止まって出てくる(2026-09-25 の線 capture、
    /// wch-protocols `protocols/pc-to-link.ja.md#cmd-soft-reset`)— 同じ image が LinkE では通っていた理由。この DMI の
    /// reset-halt はどちらでも正しい。
    pub fn reset_halt(&mut self) -> Result<(), DmiError> {
        // ndmreset + haltreq, then release the reset with haltreq still asserted.
        self.write_control(0x8000_0003)?;
        self.write_control(0x8000_0001)?;
        for _ in 0..64 {
            if self.is_halted()? {
                break;
            }
            self.write_control(0x8000_0001)?;
        }
        // Drop the halt request and acknowledge the reset (the CH32V00x DM keeps reporting the
        // pre-reset halt/running bits until it is acknowledged).
        self.write_control(0x0000_0001)?;
        self.ack_have_reset()?;
        if self.is_halted()? {
            Ok(())
        } else {
            Err(DmiError::OperationFailed(
                "hart did not halt out of reset".to_owned(),
            ))
        }
    }

    /// en: Request a halt and wait for it (wlink `ensure_mcu_halt`). Idempotent.
    /// ja: halt を要求して待つ(wlink `ensure_mcu_halt`)。冪等。
    pub fn halt(&mut self) -> Result<(), DmiError> {
        if !self.is_halted()? {
            for _ in 0..64 {
                self.write_control(0x8000_0001)?;
                if self.is_halted()? {
                    break;
                }
            }
        }
        // Clear the halt-request bit.
        self.write_control(0x0000_0001)?;
        if self.is_halted()? {
            Ok(())
        } else {
            Err(DmiError::OperationFailed("hart did not halt".to_owned()))
        }
    }

    /// en: Read an abstract register (GPR/CSR/PC). The hart must be halted.
    /// ja: abstract register(GPR/CSR/PC)を読む。hart は halt 済みであること。
    pub fn read_reg(&mut self, reg: RegName) -> Result<u32, DmiError> {
        // One sequence: clear cmderr, access register / transfer / read (0x0022_0000 | regno),
        // wait for not-busy, read DATA0 (see `DtmAccess::dmi_sequence` for why it stays whole).
        let v = self.command_sequence(&[
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, 0),
            DmiOp::Write(DMCOMMAND, 0x0022_0000 | u32::from(reg.abstract_regno())),
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Read(DMDATA0),
        ])?;
        self.abstract_done(v.first().copied())?;
        v.get(1).copied().ok_or(DmiError::Timeout)
    }

    /// cmderr of an abstract command whose final ABSTRACTCS read is `cs` (cleared if set).
    fn abstract_done(&mut self, cs: Option<u32>) -> Result<(), DmiError> {
        let cs = cs.ok_or(DmiError::Timeout)?;
        let cmderr = (cs & ABSTRACTCS_CMDERR_MASK) >> ABSTRACTCS_CMDERR_SHIFT;
        if cmderr != 0 {
            self.raised |= cmderr == 3;
            self.clear_cmderr()?;
            return Err(DmiError::OperationFailed(format!(
                "{} (cmderr {cmderr})",
                cmderr_meaning(cmderr)
            )));
        }
        Ok(())
    }

    /// en: Write an abstract register (GPR/CSR/PC). The hart must be halted.
    /// ja: abstract register(GPR/CSR/PC)へ書く。hart は halt 済みであること。
    pub fn write_reg(&mut self, reg: RegName, value: u32) -> Result<(), DmiError> {
        // One sequence: clear cmderr, DATA0, access register / transfer / write
        // (0x0023_0000 | regno), wait for not-busy.
        let v = self.command_sequence(&[
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, value),
            DmiOp::Write(DMCOMMAND, 0x0023_0000 | u32::from(reg.abstract_regno())),
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
        ])?;
        self.abstract_done(v.first().copied())
    }

    /// en: Make `ebreak` enter Debug Mode (halt) instead of trapping, by setting dcsr
    /// ebreakm/ebreaks/ebreaku. Required for `ebreak`-based software breakpoints to stop the
    /// core. The hart must be halted.
    /// ja: `ebreak` を例外 trap でなく Debug Mode 突入(halt)にする(dcsr の
    /// ebreakm/ebreaks/ebreaku を立てる)。ebreak ベースの SW breakpoint に必須。halt 済みで。
    pub fn enable_ebreak_debug(&mut self) -> Result<(), DmiError> {
        const DCSR: u16 = 0x7b0;
        const EBREAK_BITS: u32 = (1 << 15) | (1 << 13) | (1 << 12); // ebreakm | ebreaks | ebreaku
        let dcsr = self.read_reg(RegName::Csr(DCSR))?;
        self.write_reg(RegName::Csr(DCSR), dcsr | EBREAK_BITS)
    }

    // ---- Hardware breakpoints (RISC-V trigger module; QingKe V3/V4, not V2A/V003) ----

    /// en: Number of usable hardware triggers, probed by writing `tselect` and reading it back
    /// (the CSR saturates at the highest index). Returns 0 when there is no trigger module
    /// (e.g. CH32V003) or it is inaccessible. The hart must be halted.
    /// ja: 使える HW trigger 数を `tselect` の書き戻しで調べる(最大 index で飽和する)。
    /// trigger module が無い(V003 等)場合は 0。hart は halt 済みであること。
    pub fn hw_trigger_count(&mut self) -> u32 {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        // A slot is usable only if tselect accepts the index AND tdata1 reports a non-zero
        // trigger type (type field [31:28]). On cores without a real trigger module the CSRs
        // read back 0, so this avoids advertising breakpoints that never fire.
        let mut count = 0u32;
        for i in 0..16u32 {
            if self.write_reg(RegName::Csr(TSELECT), i).is_err() {
                break;
            }
            let sel_ok = matches!(self.read_reg(RegName::Csr(TSELECT)), Ok(v) if v == i);
            if !sel_ok {
                break;
            }
            let type_field = self
                .read_reg(RegName::Csr(TDATA1))
                .map(|t| t >> 28)
                .unwrap_or(0);
            if type_field == 0 || type_field == 0xf {
                // type 0 = none, 0xf = disabled/unavailable.
                break;
            }
            count = i + 1;
        }
        let _ = self.write_reg(RegName::Csr(TSELECT), 0);
        count
    }

    /// en: Take out the hardware breakpoints a debugger left: every trigger set to enter debug mode.
    /// They outlast a system reset and a flash write, and only a power cycle clears them; one at
    /// the reset vector held a CH32V305 at address 0 until then (a GDB that ended without detaching,
    /// its server with it; Windows bench, 2026-12-29). A program's own triggers (action 0, an
    /// exception) are left. Returns how many. The hart must be halted; 0 with no trigger module.
    /// ja: デバッガが残した hardware breakpoint(debug mode に入る trigger)を消す。system reset でも
    /// flash の書き込みでも消えず、リセットの番地のものは電源を切るまで起動を止めた。プログラム自身の
    /// trigger(例外)は残す。hart は halt 済みで。
    pub fn clear_left_triggers(&mut self) -> u32 {
        const TDATA1: u16 = 0x7a1;
        let mut cleared = 0;
        for slot in 0..self.hw_trigger_count() {
            let Ok((t1, _)) = self.read_trigger(slot) else {
                break;
            };
            // mcontrol, action 1 (debug mode), and any of execute / store / load.
            let set = t1 >> 28 == 2 && (t1 >> 12) & 0xf == 1 && t1 & 0b111 != 0;
            if set && self.write_reg(RegName::Csr(TDATA1), 0).is_ok() {
                cleared += 1;
            }
        }
        if cleared > 0 {
            let _ = self.write_reg(RegName::Csr(0x7a0), 0);
        }
        cleared
    }

    /// en: Program hardware trigger `slot` as an execute breakpoint at `addr` (mcontrol type 2:
    /// action=enter-debug, match=exact, execute, m/s/u). The hart must be halted.
    /// ja: HW trigger `slot` を `addr` の実行 breakpoint に設定(mcontrol type2)。halt 済みで。
    pub fn set_hw_breakpoint(&mut self, slot: u32, addr: u32) -> Result<(), DmiError> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;
        // mcontrol: type=2, dmode=1, action=1 (enter debug), match=0 (exact),
        // m/s/u = 1, execute = 1.
        const MCONTROL: u32 = 0x2800_0000 // type(2)<<28 | dmode<<27
            | 0x0000_1000 // action=1
            | 0x0000_0040 // m
            | 0x0000_0010 // s
            | 0x0000_0008 // u
            | 0x0000_0004; // execute
        self.write_reg(RegName::Csr(TSELECT), slot)?;
        // Clear before reprogramming.
        self.write_reg(RegName::Csr(TDATA1), 0)?;
        self.write_reg(RegName::Csr(TDATA2), addr)?;
        self.write_reg(RegName::Csr(TDATA1), MCONTROL)?;
        Ok(())
    }

    /// en: Trigger `slot` stops the hart at a store to `addr`; false when the part does not keep
    /// the store bit. The hart must be halted. ja: `addr` への store で止める。使えなければ false。
    pub fn set_store_trigger(&mut self, slot: u32, addr: u32) -> Result<bool, DmiError> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;
        // As an execute breakpoint's, with store (bit 1) for execute (bit 2).
        const MCONTROL: u32 = 0x2800_105a;
        self.write_reg(RegName::Csr(TSELECT), slot)?;
        self.write_reg(RegName::Csr(TDATA1), 0)?;
        self.write_reg(RegName::Csr(TDATA2), addr)?;
        self.write_reg(RegName::Csr(TDATA1), MCONTROL)?;
        let kept = self.read_reg(RegName::Csr(TDATA1))?;
        Ok(kept & 0b10 != 0)
    }

    /// en: Whether trigger `slot` keeps the store and load bits, and watches a whole range (NAPOT)
    /// or one address. None: execute only (V4C, V4F). Bits that are kept do not mean that it stops
    /// there (CH32V205, X315: never). The slot is left off. The hart must be halted.
    /// ja: trigger に store / load の bit が残るか、範囲(NAPOT)で見られるか。None は実行だけ。残っても
    /// 止まるとは限らない(V205・X315 は止まらない)。
    pub fn data_triggers(&mut self, slot: u32) -> Result<Option<bool>, DmiError> {
        let sticks = self.set_data_trigger(slot, 0, 4, true, true)?;
        let ranges = self.read_trigger(slot)?.0 & MATCH_NAPOT != 0;
        self.clear_hw_breakpoint(slot)?;
        Ok(sticks.then_some(ranges))
    }

    /// en: Trigger `slot` stops the hart right before a store to / a load from `size` bytes at
    /// `addr` (a power of two, aligned; 1 = accesses that start at `addr`). False when the part
    /// does not keep the bits. The hart must be halted.
    /// ja: `addr` から `size` バイト(2 の冪、整列。1 はその番地から始まるアクセス)の store / load の
    /// 直前で止める。bit が残らなければ false。
    pub fn set_data_trigger(
        &mut self,
        slot: u32,
        addr: u32,
        size: u32,
        store: bool,
        load: bool,
    ) -> Result<bool, DmiError> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;
        let kinds = u32::from(store) << 1 | u32::from(load);
        // As an execute breakpoint's (type 2, dmode, action 1, m / s / u).
        let ranged = if size > 1 { MATCH_NAPOT } else { 0 };
        self.write_reg(RegName::Csr(TSELECT), slot)?;
        self.write_reg(RegName::Csr(TDATA1), 0)?;
        self.write_reg(RegName::Csr(TDATA2), addr | (size / 2).saturating_sub(1))?;
        self.write_reg(RegName::Csr(TDATA1), 0x2800_1058 | ranged | kinds)?;
        Ok(self.read_reg(RegName::Csr(TDATA1))? & 0b11 == kinds)
    }

    /// Read back a trigger slot's tdata1/tdata2 (for diagnostics). The hart must be halted.
    pub fn read_trigger(&mut self, slot: u32) -> Result<(u32, u32), DmiError> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;
        self.write_reg(RegName::Csr(TSELECT), slot)?;
        let t1 = self.read_reg(RegName::Csr(TDATA1))?;
        let t2 = self.read_reg(RegName::Csr(TDATA2))?;
        Ok((t1, t2))
    }

    /// Clear hardware trigger `slot`. The hart must be halted.
    pub fn clear_hw_breakpoint(&mut self, slot: u32) -> Result<(), DmiError> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        self.write_reg(RegName::Csr(TSELECT), slot)?;
        self.write_reg(RegName::Csr(TDATA1), 0)?;
        Ok(())
    }

    /// en: Single-step one instruction (dcsr.step). The hart must be halted; it stays halted
    /// afterwards. dcsr is CSR 0x7b0, step is bit 2.
    /// ja: 1 命令 single-step(dcsr.step)。hart は halt 済みで、実行後も halt のまま。
    pub fn step(&mut self) -> Result<(), DmiError> {
        const DCSR: u16 = 0x7b0;
        const STEP_BIT: u32 = 1 << 2;
        let dcsr = self.read_reg(RegName::Csr(DCSR))?;
        self.write_reg(RegName::Csr(DCSR), dcsr | STEP_BIT)?;
        // Resume: the core executes exactly one instruction, then re-halts.
        self.resume()?;
        let mut halted = false;
        for _ in 0..64 {
            if self.is_halted()? {
                halted = true;
                break;
            }
        }
        // en: An instruction that traps, with a vector that traps again, never ends the step (V307,
        // V203: a blank or broken image), nor does one that sleeps. The hart is stopped where it
        // is; an error here ended the whole gdb session.
        // ja: trap 先でも trap する命令(空や壊れた image)や眠る命令では step が終わらない。居る所で
        // 止める。ここでエラーにすると gdb の session ごと終わっていた。
        if !halted {
            halted = self.halt().is_ok();
        }
        // Clear the step bit regardless, so a later resume runs normally.
        let _ = self.write_reg(RegName::Csr(DCSR), dcsr & !STEP_BIT);
        if halted {
            Ok(())
        } else {
            Err(DmiError::OperationFailed(
                "did not re-halt after step".to_owned(),
            ))
        }
    }

    /// en: Read one 32-bit word from target memory via program buffer (`lw x6,0(x5)`).
    /// The hart must be halted. Transcribed from wlink `read_mem32`.
    /// ja: program buffer 経由で target メモリの 32bit を 1 word 読む(`lw x6,0(x5)`)。
    /// hart は halt 済みであること。wlink `read_mem32` から転記。
    pub fn read_mem32(&mut self, addr: u32) -> Result<u32, DmiError> {
        // en: One sequence (one request on a probe that takes a whole list, instead of ten round
        // trips). A command that fails leaves cmderr set, which stops the next one too; both
        // final ABSTRACTCS reads are checked.
        // ja: 1 つの並び(一括で受ける probe では 10 往復が 1 要求)。失敗した command は cmderr を
        // 残し次の command も走らないので、両方の最後の ABSTRACTCS を確かめる。
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0002_a303), // lw x6, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0010_0073), // ebreak
            DmiOp::Write(DMDATA0, addr),           // data0 <- address
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMCOMMAND, 0x0027_1005), // x5 <- data0, then execute progbuf
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Write(DMCOMMAND, 0x0022_1006), // data0 <- x6
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Read(DMDATA0),
        ])?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.get(1).copied())?;
        v.get(2).copied().ok_or(DmiError::Timeout)
    }

    /// en: One exchange cycle of the ch32fun/minichlink DMDATA terminal (SerialDMDATA).
    /// The core keeps RUNNING - this only reads the DM data registers. Frame layout
    /// (target->host): data0 low byte = `0x80 | (count+4)`, upper 3 bytes = payload[0..3];
    /// data1 = payload[3..7]. Returns the payload and ACKs by writing data0 with bit7 clear.
    /// Host->target bytes (up to 3) ride on that ACK word only: the target invites the next
    /// word by leaving an empty pending frame (`0x84`) once it has taken the previous one, so
    /// writing at any other time could clobber input it has not read yet (minichlink does the
    /// same). A sketch that never prints still polls, so input flows even without output.
    /// ja: SerialDMDATA(minichlink -T)の交換 1 周期。core は running のまま DM data レジスタ
    /// のみ読む。frame は target→host: data0 下位 byte=`0x80|(count+4)`、上位 3B=payload、
    /// data1=残り。ACK は bit7 クリアの data0 書込。host→target(最大 3 byte)は ACK word に
    /// のみ同載する: target は前の入力を取り込むと空の pending frame(`0x84`)を置いて次を招く
    /// ので、それ以外の時に書くと未読の入力を潰しうる(minichlink と同じ挙動)。
    /// en: Clear the DMDATA mailbox before the target starts using it. Whatever attach, flash or
    /// verify last left in data0 is still there when the core is resumed, and the target reads any
    /// word with bit7 clear and a `4 + n` low byte as host input: after a flash the erase pattern
    /// `0xe339e339` (low byte `0x39`) is exactly that, so a sketch's first reads return bytes
    /// nobody typed (seen as `got \xff` / `got 9` before the real input on a CH32V307). Writing 0
    /// is the "bare ACK, no input" word, so it cannot be mistaken for a frame in either direction.
    /// ja: target が使い始める前に DMDATA mailbox を空にする。attach/flash/verify が data0 に残した
    /// 値は resume 後もそのままで、target は bit7 クリア + 下位 byte `4 + n` の word を host 入力と
    /// して読む。flash 直後の消去パターン `0xe339e339`(下位 `0x39`)がまさにそれで、sketch の最初の
    /// 読み出しが誰も打っていない byte を返す。0 は「入力なしの ACK」なのでどちらの向きの frame とも
    /// 取り違えられない。
    pub fn dmdata_clear(&mut self) -> Result<(), DmiError> {
        self.write(DMDATA0, 0)
    }

    /// en: One read of WCH's SDI_Printf mailbox, as a WCH-LinkE does when its SDI print
    /// forwarding is on (wch-protocols link-to-target §sdi-monitor, measured on the wire): DATA0's
    /// low byte is the count (1..=7) with the first three characters above it, DATA1 the next
    /// four; the host takes them and writes DATA0 = 0, which lets the target post the next frame
    /// (it waits while DATA0 is not 0). The core keeps running. A word of another framing (bit 7
    /// set: dmdata / dmseq) is not ours and is left alone. Target to host only.
    /// ja: WCH の SDI_Printf の郵便受けを 1 回読む(LinkE の SDI 転送と同じ。線上で実測)。DATA0 の
    /// 低 byte が文字数(1..=7)、上位 3 byte が先頭 3 文字、DATA1 が次の 4 文字。読んだら DATA0 = 0 を
    /// 書く(target は DATA0 が 0 でない間待つ)。core は走ったまま。bit 7 の立った別の framing の
    /// 語には触らない。target から host への向きだけ。
    pub fn sdi_poll(&mut self) -> Result<SdiPoll, DmiError> {
        let d0 = self.read(DMDATA0)?;
        if d0 == 0 {
            return Ok(SdiPoll::default());
        }
        if !is_sdi_frame(d0) {
            return Ok(SdiPoll {
                received: Vec::new(),
                other: d0 & 0x80 != 0,
            });
        }
        let count = (d0 & 0xff) as usize;
        let d1 = if count > 3 { self.read(DMDATA1)? } else { 0 };
        let bytes = [
            (d0 >> 8) as u8,
            (d0 >> 16) as u8,
            (d0 >> 24) as u8,
            d1 as u8,
            (d1 >> 8) as u8,
            (d1 >> 16) as u8,
            (d1 >> 24) as u8,
        ];
        self.write(DMDATA0, 0)?;
        Ok(SdiPoll {
            received: bytes[..count].to_vec(),
            other: false,
        })
    }

    /// en: Make the SDI mailbox usable before reading it: a word attach or flash left in DATA0
    /// (0xffffffff, the erase pattern 0xe339e339) would keep the target waiting forever, so it is
    /// cleared. A pending SDI frame and a word of another framing (a dmdata / dmseq frame: bit 7
    /// set with a frame's count) are left as they are.
    /// ja: SDI の郵便受けを読む前の準備。attach や flash が DATA0 に残した語は target を待たせ続ける
    /// ので消す。SDI の frame と、別の framing の frame(bit 7 が立ち、frame の文字数)は残す。
    /// en: Read DATA0 and DATA1 without writing anything (to tell the framing apart).
    /// ja: DATA0 と DATA1 を読むだけ(framing を見分けるため)。
    pub fn mailbox_words(&mut self) -> Result<(u32, u32), DmiError> {
        Ok((self.read(DMDATA0)?, self.read(DMDATA1)?))
    }

    /// en: Put DATA0 and DATA1 back (after a memory access through the Debug Module, which uses
    /// DATA0 / DATA1 and so overwrites a console's mailbox). The hart must be halted.
    /// ja: DATA0 と DATA1 を戻す(DM 越しのメモリの読み書きは DATA0 / DATA1 を使うので、console の
    /// 郵便受けを上書きする)。hart は止まっていること。
    pub fn set_mailbox_words(&mut self, d0: u32, d1: u32) -> Result<(), DmiError> {
        self.write(DMDATA1, d1)?;
        self.write(DMDATA0, d0)
    }

    pub fn sdi_prepare(&mut self) -> Result<(), DmiError> {
        let d0 = self.read(DMDATA0)?;
        let other_frame = d0 & 0x80 != 0 && (4..=11).contains(&(d0 & 0x3f));
        if d0 != 0 && !is_sdi_frame(d0) && !other_frame {
            self.write(DMDATA0, 0)?;
        }
        Ok(())
    }

    pub fn dmdata_poll(&mut self, host_input: &[u8]) -> Result<DmdataPoll, DmiError> {
        let d0 = self.read(DMDATA0)?;
        if d0 & 0x80 == 0 {
            // Nothing pending from the target (and our previous word may still be unread).
            return Ok(DmdataPoll::default());
        }
        // count is biased by 4 in the low 6 bits: a target frame carries 4..=11 there.
        let field = d0 & 0x3f;
        if !(4..=11).contains(&field) {
            // en: Not a frame the target wrote - attach / flash traffic leaves its own values in
            // data0 (measured: 0xffffffff after AttachChip + UID read) and bit7 happens to be set.
            // Clear it so the target's next write is not blocked behind it, and carry no input.
            // ja: target の frame ではない(attach/flash が data0 に残した値。実測 0xffffffff)。
            // target の次の write を塞がないようクリアし、入力は載せない。
            self.write(DMDATA0, 0)?;
            return Ok(DmdataPoll::default());
        }
        let count = (field - 4) as usize;
        let d1 = if count > 3 { self.read(DMDATA1)? } else { 0 };
        let bytes = [
            (d0 >> 8) as u8,
            (d0 >> 16) as u8,
            (d0 >> 24) as u8,
            d1 as u8,
            (d1 >> 8) as u8,
            (d1 >> 16) as u8,
            (d1 >> 24) as u8,
        ];
        let received = bytes[..count.min(7)].to_vec();
        // ACK: clear bit7; carry host input (if any) in the same word.
        let sent = host_input.len().min(3);
        self.write(DMDATA0, encode_host_input(host_input))?;
        Ok(DmdataPoll { received, sent })
    }

    /// en: Write one 32-bit word to target memory via program buffer (`sw x7,0(x5)`). The hart
    /// must be halted. Transcribed from wlink `write_mem32`.
    /// ja: program buffer 経由で target メモリへ 32bit を 1 word 書く(`sw x7,0(x5)`)。
    /// hart は halt 済みであること。wlink `write_mem32` から転記。
    pub fn write_mem32(&mut self, addr: u32, data: u32) -> Result<(), DmiError> {
        // One sequence, as in `read_mem32`.
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0072_a023), // sw x7, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0010_0073), // ebreak
            DmiOp::Write(DMDATA0, addr),           // data0 <- address
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMCOMMAND, 0x0023_1005), // x5 <- data0
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Write(DMDATA0, data),          // data0 <- data
            DmiOp::Write(DMCOMMAND, 0x0027_1007), // x7 <- data0, then execute progbuf
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
        ])?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.get(1).copied())
    }

    /// en: Write consecutive words from `addr`. Four or more, on a DM whose program buffer holds
    /// three words, go through `abstractauto`: the program buffer stores x7 at x5 and steps x5,
    /// so each further word is one DATA0 write (each DMI access is a USB round trip on a
    /// WCH-Link: about 4 ms a word one by one, measured on a CH32H417). Any cmderr (a DATA0
    /// written while busy, say) shows at the end; the block is then written again word by word.
    /// The hart must be halted.
    /// ja: `addr` から連続する語を書く。4 語以上で program buffer が 3 語ある DM では
    /// `abstractauto` を使い、2 語目からは DATA0 を 1 回書くだけにする(WCH-Link は DMI 1 回が USB
    /// 1 往復)。cmderr は最後に見て、出ていれば 1 語ずつ書き直す。hart は halt 済みであること。
    pub fn write_mem32_block(&mut self, addr: u32, data: &[u32]) -> Result<(), DmiError> {
        let progbuf = (self.read(DMABSTRACTCS)? >> 24) & 0x1f;
        if data.len() >= 4 && progbuf >= 3 {
            let fast = self.write_mem32_auto(addr, data);
            let off = self.write(DMABSTRACTAUTO, 0);
            if fast.is_ok() {
                return off;
            }
            off?;
            self.clear_cmderr()?;
            if self.no_auto && self.write_mem32_repeat(addr, data).is_ok() {
                return Ok(());
            }
        }
        for (i, w) in data.iter().enumerate() {
            self.write_mem32(addr + 4 * i as u32, *w)?;
        }
        Ok(())
    }

    /// en: [`Self::write_mem32_block`] on a debug module without `abstractauto` (CH32V103): the
    /// program buffer stays, and each word is a DATA0 and a COMMAND write instead of nine
    /// accesses. ja: `abstractauto` の無い DM(CH32V103)用。program buffer はそのままにし、1 語を
    /// DATA0 と COMMAND の 2 回で書く(1 語ずつだと 9 回)。
    fn write_mem32_repeat(&mut self, addr: u32, data: &[u32]) -> Result<(), DmiError> {
        let mut ops = vec![
            DmiOp::Write(DMPROGBUF0, 0x0072_a023), // sw x7, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0042_8293), // addi x5, x5, 4
            DmiOp::Write(DMPROGBUF2, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, addr),
            DmiOp::Write(DMCOMMAND, 0x0023_1005), // x5 <- data0
            POLL_COMMAND,
        ];
        for w in data {
            ops.push(DmiOp::Write(DMDATA0, *w));
            ops.push(DmiOp::Write(DMCOMMAND, 0x0027_1007)); // x7 <- data0, then the program buffer
        }
        // A command that met a busy or failed one leaves cmderr set, seen here.
        ops.push(POLL_COMMAND);
        let v = self.command_sequence(&ops)?;
        self.abstract_done(v.last().copied())
    }

    fn write_mem32_auto(&mut self, addr: u32, data: &[u32]) -> Result<(), DmiError> {
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0072_a023), // sw x7, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0042_8293), // addi x5, x5, 4
            DmiOp::Write(DMPROGBUF2, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, addr),
            DmiOp::Write(DMCOMMAND, 0x0023_1005), // x5 <- data0
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Write(DMDATA0, data[0]),
            DmiOp::Write(DMCOMMAND, 0x0027_1007), // x7 <- data0, then the program buffer
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Write(DMABSTRACTAUTO, 1), // a DATA0 write runs the command again
            DmiOp::Read(DMABSTRACTAUTO),
        ])?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.get(1).copied())?;
        self.autoexec_taken(v.get(2).copied())?;
        let mut ops: Vec<DmiOp> = data[1..]
            .iter()
            .map(|w| DmiOp::Write(DMDATA0, *w))
            .collect();
        ops.push(DmiOp::PollClear {
            addr: DMABSTRACTCS,
            mask: ABSTRACTCS_BUSY,
            max_reads: 64,
        });
        let v = self.command_sequence(&ops)?;
        self.abstract_done(v.last().copied())
    }

    /// en: `abstractauto.autoexecdata[0]` read back as written (the field is WARL): a DM that does
    /// not implement it ignores the write, and a block access through it would quietly touch only
    /// the first word - seen on a CH32V103 (V3A), whose DM reads it back as 0.
    /// ja: `abstractauto.autoexecdata[0]` が書いたとおり読めるか(WARL)。持たない DM は書き込みを
    /// 無視し、ブロックの読み書きが 1 語目しか届かない(CH32V103 で 0 と読めた)。
    fn autoexec_taken(&mut self, v: Option<u32>) -> Result<(), DmiError> {
        match v {
            Some(v) if v & 1 != 0 => Ok(()),
            _ => {
                self.no_auto = true;
                Err(DmiError::OperationFailed(
                    "the debug module has no abstractauto".to_owned(),
                ))
            }
        }
    }

    /// en: Store one 16-bit halfword to target memory via program buffer (`sh x7,0(x5)`). The
    /// hart must be halted. Needed for CH32V103 standard flash programming, which latches the
    /// FLASH controller on each 16-bit store (a 32-bit `sw` does not program it correctly).
    /// ja: program buffer 経由で 16bit halfword を store(`sh x7,0(x5)`)。CH32V103 の標準 flash
    /// programming は 16bit store ごとに controller が latch するため必要(32bit `sw` では不可)。
    pub fn write_mem16(&mut self, addr: u32, data: u16) -> Result<(), DmiError> {
        // One sequence, as in `read_mem32`.
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0072_9023), // sh x7, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0010_0073), // ebreak
            DmiOp::Write(DMDATA0, addr),           // data0 <- address
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMCOMMAND, 0x0023_1005), // x5 <- data0
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
            DmiOp::Write(DMDATA0, u32::from(data)), // data0 <- data
            DmiOp::Write(DMCOMMAND, 0x0027_1007),   // x7 <- data0, then execute progbuf
            DmiOp::PollClear {
                addr: DMABSTRACTCS,
                mask: ABSTRACTCS_BUSY,
                max_reads: 64,
            },
        ])?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.get(1).copied())
    }

    /// en: The GPRs the program-buffer memory access uses (x5 address, x6 read value, x7 write
    /// value), read so they can be put back: a halted program resumes with its own t0-t2.
    /// ja: program buffer の memory access が使う GPR(x5 番地、x6 読んだ値、x7 書く値)。戻すために読む
    /// (止めた program が自分の t0〜t2 で走り直すように)。
    pub fn save_scratch(&mut self) -> Result<[u32; 3], DmiError> {
        Ok([
            self.read_reg(RegName::Gpr(5))?,
            self.read_reg(RegName::Gpr(6))?,
            self.read_reg(RegName::Gpr(7))?,
        ])
    }

    /// Put back what [`save_scratch`](Self::save_scratch) read.
    pub fn restore_scratch(&mut self, saved: [u32; 3]) -> Result<(), DmiError> {
        self.write_reg(RegName::Gpr(5), saved[0])?;
        self.write_reg(RegName::Gpr(6), saved[1])?;
        self.write_reg(RegName::Gpr(7), saved[2])
    }

    /// en: Run `f` - single-word accesses and FLASH-controller steps, which use the program's
    /// x5-x7 and leave them clobbered - with the three put back after it, whether it went through
    /// or not. For whatever the halted program is to run on from. ja: `f`(1 語ずつのアクセスや FLASH
    /// controller の操作。program の x5〜x7 を使って壊す)の後で、成否によらず 3 つを戻す。
    pub fn keeping_scratch<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> Result<R, DmiError> {
        const TRAP_REGS: [RegName; 3] =
            [RegName::Gpr(10), RegName::Csr(0x342), RegName::Csr(0x343)];
        let saved = self.save_scratch()?;
        let trap = if self.keep_trap {
            TRAP_REGS.map(|r| self.read_reg(r).ok())
        } else {
            [None; 3]
        };
        self.raised = false;
        let r = f(self);
        self.restore_scratch(saved)?;
        if self.raised {
            for (reg, v) in TRAP_REGS.into_iter().zip(trap) {
                if let Some(v) = v {
                    self.write_reg(reg, v)?;
                }
            }
        }
        Ok(r)
    }

    /// en: Write `data` to target memory starting at `addr`. Reads-modifies-writes the head
    /// and tail words to keep byte granularity. The hart must be halted. The program's x5-x7,
    /// which the program buffer uses, are put back afterwards (RTT, gdb and semihosting write
    /// memory of a program that then runs on; leaving them clobbered broke it, found on an OEP
    /// probe's RTT). The per-word [`Self::write_mem32`] leaves them as they are.
    /// ja: `addr` から `data` を書く。端の word は read-modify-write で byte 単位を保つ。program buffer が
    /// 使う x5〜x7 は後で戻す(RTT・gdb・semihosting は、その後も走る program の memory を書く。壊した
    /// ままだと program が壊れた。OEP の probe の RTT で発見)。語ごとの [`Self::write_mem32`] は戻さない。
    pub fn write_mem(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError> {
        if data.is_empty() {
            return Ok(());
        }
        self.keeping_scratch(|dm| dm.write_mem_raw(addr, data))?
    }

    fn write_mem_raw(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError> {
        if data.is_empty() {
            return Ok(());
        }
        let mut a = addr;
        let mut rest = data;
        // Head: if misaligned, patch within the first word.
        while !rest.is_empty() {
            let word_addr = a & !3;
            let off = (a - word_addr) as usize;
            if off == 0 && rest.len() >= 4 {
                let w = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
                self.write_mem32(word_addr, w)?;
                a = a
                    .checked_add(4)
                    .ok_or(DmiError::OperationFailed("overflow".into()))?;
                rest = &rest[4..];
            } else {
                // Partial word: read, splice, write.
                let mut w = self.read_mem32(word_addr)?.to_le_bytes();
                let n = (4 - off).min(rest.len());
                w[off..off + n].copy_from_slice(&rest[..n]);
                self.write_mem32(word_addr, u32::from_le_bytes(w))?;
                a = word_addr
                    .checked_add(4)
                    .ok_or(DmiError::OperationFailed("overflow".into()))?;
                rest = &rest[n..];
            }
        }
        Ok(())
    }

    /// en: Read `len` bytes starting at `addr` (word-aligned reads; caller trims). Halts first
    /// is the caller's responsibility. The program's x5 / x6 are put back afterwards, as in
    /// [`Self::write_mem`].
    /// ja: `addr` から `len` byte を読む(word 単位。端数は呼び出し側で調整)。x5 / x6 は後で戻す。
    pub fn read_mem(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        self.keeping_scratch(|dm| dm.read_mem_raw(addr, len))?
    }

    fn read_mem_raw(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
        let mut out = Vec::with_capacity(len as usize);
        let start = addr & !3;
        let end = addr.saturating_add(len);
        let count = (end.div_ceil(4) * 4 - start) / 4;
        if count >= 4 && (self.read(DMABSTRACTCS)? >> 24) & 0x1f >= 3 {
            let fast = self.read_mem32_auto(start, count as usize);
            let off = self.write(DMABSTRACTAUTO, 0);
            match fast {
                Ok(words) => {
                    off?;
                    for w in words {
                        out.extend_from_slice(&w.to_le_bytes());
                    }
                    let head = (addr - start) as usize;
                    out.drain(0..head);
                    out.truncate(len as usize);
                    return Ok(out);
                }
                Err(_) => {
                    off?;
                    self.clear_cmderr()?;
                    if self.no_auto
                        && let Ok(words) = self.read_mem32_repeat(start, count as usize)
                    {
                        out.extend(words.into_iter().flat_map(u32::to_le_bytes));
                        out.drain(0..(addr - start) as usize);
                        out.truncate(len as usize);
                        return Ok(out);
                    }
                }
            }
        }
        let mut a = start;
        while a < end {
            let word = self.read_mem32(a)?;
            out.extend_from_slice(&word.to_le_bytes());
            a = a
                .checked_add(4)
                .ok_or(DmiError::OperationFailed("address overflow".to_owned()))?;
        }
        let head = (addr - start) as usize;
        out.drain(0..head);
        out.truncate(len as usize);
        Ok(out)
    }

    /// en: `count` (>= 4) words from `addr` through `abstractauto`: the program buffer loads x6 from
    /// x5 and steps x5, and a DATA0 read returns one word and runs the command again (transfer x6
    /// to DATA0, then the program buffer) - one DMI access a word instead of about ten. The
    /// last word is taken with autoexec off, so nothing past the block is read. Any cmderr is
    /// returned (the caller then reads word by word).
    /// ja: `abstractauto` で `count` 語を読む(1 語あたり DMI 1 回)。最後の語は autoexec を止めて
    /// から取るので、範囲の外は読まない。cmderr は返す(呼び出し側が 1 語ずつ読み直す)。
    fn read_mem32_auto(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
        let busy = DmiOp::PollClear {
            addr: DMABSTRACTCS,
            mask: ABSTRACTCS_BUSY,
            max_reads: 64,
        };
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0002_a303), // lw x6, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0042_8293), // addi x5, x5, 4
            DmiOp::Write(DMPROGBUF2, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, addr),
            DmiOp::Write(DMCOMMAND, 0x0027_1005), // x5 <- data0, then the program buffer: x6 = w0
            busy,
            DmiOp::Write(DMCOMMAND, 0x0026_1006), // data0 <- x6 (w0), then x6 = w1
            busy,
            DmiOp::Write(DMABSTRACTAUTO, 1),
            DmiOp::Read(DMABSTRACTAUTO),
        ])?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.get(1).copied())?;
        self.autoexec_taken(v.get(2).copied())?;
        // Reads 1..count-2 each return w(k-1) and load w(k+1) into x6 (the last load is w(count-1)).
        let mut ops: Vec<DmiOp> = (0..count - 2).map(|_| DmiOp::Read(DMDATA0)).collect();
        ops.extend([
            DmiOp::Write(DMABSTRACTAUTO, 0),
            busy,
            DmiOp::Read(DMDATA0),                 // w(count-2)
            DmiOp::Write(DMCOMMAND, 0x0022_1006), // data0 <- x6 (w(count-1))
            busy,
            DmiOp::Read(DMDATA0),
        ]);
        let v = self.command_sequence(&ops)?;
        // v: count-2 words, ABSTRACTCS, w(count-2), ABSTRACTCS, w(count-1).
        self.abstract_done(v.get(count - 2).copied())?;
        self.abstract_done(v.get(count).copied())?;
        let mut words = v[..count - 2].to_vec();
        words.push(v[count - 1]);
        words.push(v[count + 1]);
        Ok(words)
    }

    /// en: `count` (>= 2) words on a debug module without `abstractauto`: a COMMAND write and a DATA0
    /// read each. ja: `abstractauto` の無い DM での読み。1 語を COMMAND と DATA0 の 2 回で読む。
    fn read_mem32_repeat(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, DmiError> {
        let mut ops = vec![
            DmiOp::Write(DMPROGBUF0, 0x0002_a303), // lw x6, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x0042_8293), // addi x5, x5, 4
            DmiOp::Write(DMPROGBUF2, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, addr),
            DmiOp::Write(DMCOMMAND, 0x0027_1005), // x5 <- data0, then the program buffer: x6 = w0
            POLL_COMMAND,
        ];
        for k in 0..count {
            // data0 <- x6 (this word), then the next one into x6; none past the last.
            let next = if k + 1 < count {
                0x0026_1006
            } else {
                0x0022_1006
            };
            ops.push(DmiOp::Write(DMCOMMAND, next));
            ops.push(DmiOp::Read(DMDATA0));
        }
        ops.push(POLL_COMMAND);
        let v = self.command_sequence(&ops)?;
        self.abstract_done(v.first().copied())?;
        self.abstract_done(v.last().copied())?;
        v.get(1..=count)
            .map(<[u32]>::to_vec)
            .ok_or(DmiError::Timeout)
    }

    /// en: Run one instruction from the program buffer instead of from where it lies: for one that
    /// only writes a register, with the program's own registers. pc does not move. The hart must
    /// be halted. ja: 命令 1 つを、置かれた所でなく program buffer から実行する(register に書くだけの
    /// もの用)。pc は動かない。
    pub fn run_instruction(&mut self, code: &[u8]) -> Result<(), DmiError> {
        let word = match *code {
            [a, b] => u32::from_le_bytes([a, b, 0x01, 0x00]), // and a c.nop
            [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
            _ => {
                return Err(DmiError::OperationFailed(
                    "an instruction is 2 or 4 bytes long".to_owned(),
                ));
            }
        };
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, word),
            DmiOp::Write(DMPROGBUF1, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMCOMMAND, 0x0024_0000), // no transfer, the program buffer only
            POLL_COMMAND,
        ])?;
        self.abstract_done(v.first().copied())
    }

    // ---- Direct FLASH-controller programming over DMI (fast page erase / program) ----
    //
    // en: These drive the memory-mapped FLASH controller (0x4002_2000) through `read_mem32`/
    // `write_mem32`, exactly as the QingKe reference manual and wlink's reference block
    // describe. Unlike the WCH-Link stub write path, this is page-granular (256-byte fast
    // pages on V20x/V30x/X035/CH643/L103), so it supports surgical read-modify-write of a
    // single page - the basis for `erase --range` and flash software breakpoints. Verified
    // live on CH32V203/V307/X035 (2026-09-01). Note: on V20x/V30x an erased cell reads back as
    // `0xe339e339`, not 0xff - that is the silicon's erase pattern (RM group B), not a link
    // artefact - so callers must not blank-check for 0xff; trust the controller's completion
    // status instead. The hart must be halted.
    // ja: memory-mapped FLASH controller(0x4002_2000)を read_mem32/write_mem32 で駆動する
    // (QingKe manual と wlink 参照ブロックの手順)。WCH-Link stub 経路と違い page 単位
    // (V20x/V30x/X035/CH643/L103 は 256byte fast page)なので 1 page の read-modify-write が
    // でき、`erase --range` と flash SW breakpoint の土台になる。CH32V203/V307/X035 で実機確認。
    // V20x/V30x の消去済みセルは 0xff でなく `0xe339e339`(link の都合でなく RM 系統 B =
    // シリコン自体の消去パターン)なので 0xff の blank-check は不可、controller の完了
    // ステータスで判定する。hart は halt 済みであること。

    /// en: Unlock the FLASH controller (LOCK + FLOCK) with the standard key sequence. Idempotent.
    /// ja: FLASH controller を鍵手順で unlock(LOCK + FLOCK)。冪等。
    fn flash_unlock(&mut self) -> Result<(), DmiError> {
        if self.boot_area {
            self.write_mem32(FLASH_KEYR, FLASH_KEY1)?;
            self.write_mem32(FLASH_KEYR, FLASH_KEY2)?;
            self.write_mem32(FLASH_BOOT_MODEKEYR, FLASH_KEY1)?;
            self.write_mem32(FLASH_BOOT_MODEKEYR, FLASH_KEY2)?;
            self.write_mem32(FLASH_MODEKEYR, FLASH_KEY1)?;
            self.write_mem32(FLASH_MODEKEYR, FLASH_KEY2)?;
            return Ok(());
        }
        let ctlr = self.read_mem32(FLASH_CTLR)?;
        if ctlr & (FLASH_LOCK | FLASH_FLOCK) == 0 {
            return Ok(()); // already unlocked
        }
        self.write_mem32(FLASH_KEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_KEYR, FLASH_KEY2)?;
        self.write_mem32(FLASH_MODEKEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_MODEKEYR, FLASH_KEY2)?;
        Ok(())
    }

    /// Re-lock the FLASH controller (LOCK + FLOCK).
    fn flash_lock(&mut self) -> Result<(), DmiError> {
        let ctlr = self.read_mem32(FLASH_CTLR)?;
        self.write_mem32(FLASH_CTLR, ctlr | FLASH_LOCK | FLASH_FLOCK)
    }

    /// en: Like [`Self::flash_wait`], but bounded by `limit` and going on through read errors (a
    /// debug module busy behind a mass erase). ja: `limit` までの時間で待ち、読みの誤りも待ち続ける。
    fn flash_wait_through(
        &mut self,
        mask: u32,
        limit: std::time::Duration,
    ) -> Result<u32, DmiError> {
        let deadline = std::time::Instant::now() + limit;
        loop {
            match self.read_mem32(FLASH_STATR) {
                Ok(v) if v & mask == 0 => return Ok(v),
                Ok(_) => {}
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
            if std::time::Instant::now() >= deadline {
                return Err(DmiError::Timeout);
            }
        }
    }

    /// `op` again until it goes through, for up to 10 s (a debug module busy behind a mass erase).
    fn retry_through(
        &mut self,
        mut op: impl FnMut(&mut Self) -> Result<(), DmiError>,
    ) -> Result<(), DmiError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match op(self) {
                Ok(()) => return Ok(()),
                Err(e @ (DmiError::Timeout | DmiError::OperationFailed(_))) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(e);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Spin until every bit in `mask` reads 0 in the FLASH status register, then return it.
    fn flash_wait(&mut self, mask: u32) -> Result<u32, DmiError> {
        for _ in 0..4000 {
            let v = self.read_mem32(FLASH_STATR)?;
            if v & mask == 0 {
                return Ok(v);
            }
        }
        Err(DmiError::Timeout)
    }

    /// en: CH32V103-only "commit" side effect the EVT driver performs after every fast erase /
    /// buffer load: read the word at `(addr & !3) ^ 0x1000` and write it to the undocumented
    /// FLASH register 0x4002_2034. Without it, a V103 erase/program silently does nothing.
    /// ja: CH32V103 専用。EVT ドライバが fast erase / buffer load の後に必ず行う "commit" 副作用:
    /// `(addr & !3) ^ 0x1000` の word を読み、未文書 FLASH レジスタ 0x4002_2034 へ書く。これが
    /// 無いと V103 の erase/program は無反応になる。
    fn flash_v103_commit(&mut self, addr: u32) -> Result<(), DmiError> {
        let v = self.read_mem32((addr & 0xFFFF_FFFC) ^ 0x0000_1000)?;
        self.write_mem32(FLASH_MAGIC_V103, v)
    }

    /// CH32M030's commit: the same register, from `(addr & !3) ^ 0x100`.
    fn flash_m030_commit(&mut self, addr: u32) -> Result<(), DmiError> {
        let v = self.read_mem32((addr & 0xFFFF_FFFC) ^ 0x0000_0100)?;
        self.write_mem32(FLASH_MAGIC_V103, v)
    }

    /// en: Fast-page-erase the page at `addr` (page-aligned) with FTER + STRT. `mode` selects the
    /// family quirks: X315 uses PER (4 KiB); V103 adds its mandatory commit side effect. The hart
    /// must be halted.
    /// ja: `addr` の fast page を FTER + STRT で消去。`mode` で family 差を選ぶ(V103 は commit 副作用
    /// が必須)。halt 済みで。
    /// en: Put down erase / program mode bits a stopped operation left in FLASH_CTLR, and return
    /// the bits it found (0 when the controller was idle). A process killed between setting FTER
    /// and clearing it (a page erase over DMI) leaves FTER set; the WCH stub then programs only
    /// the first page of every image until the chip resets (CH32V003). The hart must be halted.
    /// ja: 止まった操作が FLASH_CTLR に残した消去・書き込みのモードのビットを下ろし、見つけたビットを
    /// 返す。FTER を立てて下ろす前に止まると FTER が残り、WCH の stub は以後 1 ページ目しか書かない。
    ///
    /// `keep_program_buffer`: put PROGBUF0/1 back as they were. This runs right before the
    /// WCH-Link's own erase and stub; on CH32V103 those use the instructions the Link loaded there
    /// at attach (overwritten, the Link refuses them: `81 55 01 02`), while on CH32V003 the stub
    /// does not erase the pages it writes with them in place (`transfer timed out`), so the caller
    /// decides per family.
    /// ja: `keep_program_buffer` なら PROGBUF0/1 を元に戻す。V103 では Link の消去と stub が attach で
    /// 入れた命令を使い、V003 ではそれが残っていると stub が書く page を消さない。family で呼び手が決める。
    ///
    /// The program's x5-x7 are left clobbered: before anything but a reset, call it inside
    /// [`keeping_scratch`](Self::keeping_scratch).
    pub fn flash_clear_stale_mode(&mut self, keep_program_buffer: bool) -> Result<u32, DmiError> {
        let kept = if keep_program_buffer {
            Some(self.program_buffer()?)
        } else {
            None
        };
        let stale = self.read_mem32(FLASH_CTLR).and_then(|ctlr| {
            let stale = ctlr & FLASH_MODE_BITS;
            if stale != 0 {
                self.write_mem32(FLASH_CTLR, ctlr & !FLASH_MODE_BITS)?;
            }
            Ok(stale)
        });
        if let Some(kept) = kept {
            self.put_program_buffer(kept)?;
        }
        stale
    }

    /// en: PROGBUF0/1, the words ch32rv's memory accesses overwrite. A WCH-Link loads its own
    /// instructions there at attach and its erase and stub use them on CH32V103: take them before
    /// a memory access that precedes the Link's own flash work, and [`put_program_buffer`] after.
    /// ja: PROGBUF0/1(ch32rv のメモリアクセスが上書きする語)。V103 では Link が attach で入れた命令を
    /// Link の消去と stub が使うので、その前のメモリアクセスの前後で取って戻す。
    ///
    /// [`put_program_buffer`]: Self::put_program_buffer
    pub fn program_buffer(&mut self) -> Result<[u32; 2], DmiError> {
        Ok([self.read(DMPROGBUF0)?, self.read(DMPROGBUF1)?])
    }

    /// Put back what [`program_buffer`](Self::program_buffer) took.
    pub fn put_program_buffer(&mut self, words: [u32; 2]) -> Result<(), DmiError> {
        self.write(DMPROGBUF0, words[0])?;
        self.write(DMPROGBUF1, words[1])
    }

    pub fn flash_page_erase(&mut self, addr: u32, mode: FlashProgMode) -> Result<(), DmiError> {
        self.flash_unlock()?;
        if self.read_mem32(FLASH_STATR)? & FLASH_BUSY != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        let ctlr = self.read_mem32(FLASH_CTLR)?;
        let erase_bit = if matches!(
            mode,
            FlashProgMode::PgStartPageErase | FlashProgMode::PgStartSectorErase8K
        ) {
            1 << 1
        } else {
            FLASH_FTER
        };
        let sectors: &[u32] = if mode == FlashProgMode::PgStartSectorErase8K {
            &[0, 4096]
        } else {
            &[0]
        };
        self.write_mem32(FLASH_CTLR, ctlr | erase_bit)?;
        let mut statr = 0;
        for off in sectors {
            self.write_mem32(FLASH_ADDR, addr + off)?;
            let ctlr = self.read_mem32(FLASH_CTLR)?;
            self.write_mem32(FLASH_CTLR, ctlr | FLASH_STRT)?;
            statr |= self.flash_wait(FLASH_BUSY)?;
        }
        // Clear the erase request, then surface a write-protect error.
        let ctlr = self.read_mem32(FLASH_CTLR)?;
        self.write_mem32(FLASH_CTLR, ctlr & !erase_bit)?;
        self.write_mem32(FLASH_STATR, statr)?; // write 1s to clear EOP/WPRERR
        if mode == FlashProgMode::V103 {
            self.flash_v103_commit(addr)?;
        }
        if mode == FlashProgMode::M030 {
            self.flash_m030_commit(addr)?;
        }
        self.flash_lock()?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: CH32H417's block erase (CTLR.BER, bit 18, under the fast-mode unlock), as the EVT's
    /// `FLASH_EraseBlock_Fast`: BER, ADDR, STRT, wait BUSY, BER cleared. It erases the 32 KiB
    /// block holding `addr`, or the 64 KiB one with FLASH_CFGR0.DBMODE set (RM §46.2.1), so
    /// stepping by 32 KiB covers a span either way (in double-flash mode every other step erases
    /// the same block again). The wait goes by time (2 s a block). Only
    /// [`FlashProgMode::PgStartSectorErase8K`] has it; other modes are refused. The hart must be
    /// halted.
    /// ja: H417 の block 消去(BER、bit18)。EVT の FLASH_EraseBlock_Fast と同じ手順。DBMODE で
    /// 32 / 64 KiB を消すので、32 KiB ずつ進めればどちらでも範囲を覆う。H417 以外は断る。
    pub fn flash_block_erase(&mut self, addr: u32, mode: FlashProgMode) -> Result<(), DmiError> {
        if mode != FlashProgMode::PgStartSectorErase8K {
            return Err(DmiError::OperationFailed(
                "this family has no block erase (FLASH_CTLR.BER)".to_owned(),
            ));
        }
        const BER: u32 = 1 << 18;
        self.flash_unlock()?;
        if self.read_mem32(FLASH_STATR)? & FLASH_BUSY != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        let stale = self.read_mem32(FLASH_STATR)?;
        if stale & (FLASH_WPRERR | FLASH_EOP) != 0 {
            self.write_mem32(FLASH_STATR, stale)?;
        }
        let ctlr = self.read_mem32(FLASH_CTLR)? & !FLASH_MODE_BITS;
        self.write_mem32(FLASH_CTLR, ctlr | BER)?;
        self.write_mem32(FLASH_ADDR, addr & !(BLOCK_32K - 1))?;
        match self.write_mem32(FLASH_CTLR, ctlr | BER | FLASH_STRT) {
            Ok(()) | Err(DmiError::Timeout | DmiError::OperationFailed(_)) => {}
            Err(e) => return Err(e),
        }
        let statr = self.flash_wait_through(FLASH_BUSY, std::time::Duration::from_secs(2))?;
        let mut ctlr = 0;
        self.retry_through(|dm| {
            ctlr = dm.read_mem32(FLASH_CTLR)?;
            Ok(())
        })?;
        self.write_mem32(FLASH_CTLR, ctlr & !BER)?;
        self.write_mem32(FLASH_STATR, statr)?; // write 1s to clear EOP / WPRERR
        self.flash_lock()?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: Erase the whole code flash with the controller's mass erase (CTLR.MER + STRT), as the
    /// family's EVT `FLASH_EraseAllPages` does: PER / OPTER cleared first (X035 / L103 / V006 /
    /// V205 do), MER, STRT, wait BUSY, MER cleared. No commit write after it - the V103 / M030
    /// drivers do none for a mass erase. The V20x / V30x / X315 / V407 drivers spin a delay
    /// afterwards (`FLASH_EraseAll_Delay`, up to 1e6 nops); 20 ms here covers it. The bus may
    /// stall under the erase, so the wait goes by time and through read errors.
    /// [`FlashProgMode::PgStartSectorErase8K`] (CH32H417: no MER in its RM-derived register data,
    /// no FLASH_EraseAllPages in its EVT) is refused. The hart must be halted.
    /// ja: controller の全消去(MER + STRT)。EVT の FLASH_EraseAllPages と同じ手順。V103 / M030 も
    /// 全消去の後に commit はしない。V20x / V30x / X315 / V407 は後に待ちがあるので 20 ms 待つ。
    /// H417 は MER が無いので断る。hart は halt 済みで。
    pub fn flash_mass_erase(&mut self, mode: FlashProgMode) -> Result<(), DmiError> {
        if mode == FlashProgMode::PgStartSectorErase8K {
            return Err(DmiError::OperationFailed(
                "this family has no mass erase (FLASH_CTLR.MER)".to_owned(),
            ));
        }
        const PER: u32 = 1 << 1;
        const MER: u32 = 1 << 2;
        const OPTER: u32 = 1 << 5;
        self.flash_unlock()?;
        if self.read_mem32(FLASH_STATR)? & FLASH_BUSY != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        let stale = self.read_mem32(FLASH_STATR)?;
        if stale & (FLASH_WPRERR | FLASH_EOP) != 0 {
            self.write_mem32(FLASH_STATR, stale)?;
        }
        let ctlr = self.read_mem32(FLASH_CTLR)? & !(PER | OPTER);
        self.write_mem32(FLASH_CTLR, ctlr | MER)?;
        // The store that sets STRT may not finish within the abstract command's poll (the bus
        // stalls under the erase it starts): it was issued, so go on to the wait.
        match self.write_mem32(FLASH_CTLR, ctlr | MER | FLASH_STRT) {
            Ok(()) | Err(DmiError::Timeout | DmiError::OperationFailed(_)) => {}
            Err(e) => return Err(e),
        }
        let statr = self.flash_wait_through(FLASH_BUSY, std::time::Duration::from_secs(10))?;
        if matches!(
            mode,
            FlashProgMode::PgStart | FlashProgMode::PgStartPageErase
        ) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut ctlr = 0;
        self.retry_through(|dm| {
            ctlr = dm.read_mem32(FLASH_CTLR)?;
            Ok(())
        })?;
        self.write_mem32(FLASH_CTLR, ctlr & !MER)?;
        self.write_mem32(FLASH_STATR, statr)?; // write 1s to clear EOP / WPRERR
        self.flash_lock()?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: Fast-page-program `data` at `addr` (page-aligned, `data.len()` == the page size, and
    /// the page already erased), using the family's programming `mode`. The hart must be halted.
    /// X315 splits one 4 KiB erase page into sixteen PGSTART commits. Other mechanisms are: [`FlashProgMode::PgStart`] (V20x/V30x - load words,
    /// then PGSTART), [`FlashProgMode::Buffered`] (V003/X035/L103 - buffer reset, then per-word
    /// write+BUFLOAD, then STRT), and [`FlashProgMode::V103`] (CH32V103 - standard 16-bit halfword
    /// programming via CR_PG with the mandatory commit side effect per word). All verified live.
    /// ja: `addr` へ `data` を program(page 境界・page サイズ長・消去済みが前提)。`mode` で分岐:
    /// PgStart(V20x/V30x)、Buffered(V003/V00x/X035/L103)、V103(標準 16bit halfword + commit)。全て実機確認済み。
    pub fn flash_program_page(
        &mut self,
        addr: u32,
        data: &[u8],
        mode: FlashProgMode,
    ) -> Result<(), DmiError> {
        if matches!(
            mode,
            FlashProgMode::PgStartPageErase | FlashProgMode::PgStartSectorErase8K
        ) {
            let page = if mode == FlashProgMode::PgStartSectorErase8K {
                8192
            } else {
                4096
            };
            if data.len() != page || !addr.is_multiple_of(page as u32) {
                return Err(DmiError::OperationFailed(format!(
                    "this programming mode requires one aligned {page}-byte erase page"
                )));
            }
            // en: A CH32H417 has to finish each word (WRBSY) before it is given the next: written in
            // one go through a fast probe its bus hung, and only a power cycle brought it back
            // (2026-12-29). ja: H417 は 1 語ごとに WRBSY を待つ。速い probe でまとめて書くとバスが
            // 固まり、電源を入れ直すまで戻らなかった。
            let each_word = mode == FlashProgMode::PgStartSectorErase8K;
            for (i, chunk) in data.as_chunks::<256>().0.iter().enumerate() {
                let at = addr + i as u32 * 256;
                self.flash_program_fast_page(at, chunk, FlashProgMode::PgStart, each_word)?;
            }
            return Ok(());
        }
        self.flash_program_fast_page(addr, data, mode, false)
    }

    fn flash_program_fast_page(
        &mut self,
        addr: u32,
        data: &[u8],
        mode: FlashProgMode,
        each_word: bool,
    ) -> Result<(), DmiError> {
        if !data.len().is_multiple_of(4) {
            return Err(DmiError::OperationFailed(
                "page data length must be a multiple of 4".to_owned(),
            ));
        }
        self.flash_unlock()?;
        if self.read_mem32(FLASH_STATR)? & FLASH_BUSY != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        if mode == FlashProgMode::V103 && data.len() == 128 && addr.is_multiple_of(128) {
            return self.flash_program_page_v103_fast(addr, data);
        }
        if mode == FlashProgMode::V103 {
            // Standard programming via 16-bit halfword stores. Set PG once for the whole page,
            // store each halfword (waiting for BSY), then clear PG and do the commit once - this
            // is verified equivalent to the EVT per-word sequence but far fewer DMI round-trips,
            // which keeps a single Z0 insert under GDB's remote timeout.
            let ctlr = self.read_mem32(FLASH_CTLR)?;
            self.write_mem32(FLASH_CTLR, ctlr | FLASH_PG)?;
            for (i, word) in data.chunks(4).enumerate() {
                let a = addr + i as u32 * 4;
                self.write_mem16(a, u16::from_le_bytes([word[0], word[1]]))?;
                self.flash_wait(FLASH_BUSY)?;
                self.write_mem16(a + 2, u16::from_le_bytes([word[2], word[3]]))?;
                self.flash_wait(FLASH_BUSY)?;
            }
            let ctlr = self.read_mem32(FLASH_CTLR)?;
            self.write_mem32(FLASH_CTLR, ctlr & !FLASH_PG)?;
            self.flash_v103_commit(addr)?;
            self.flash_lock()?;
            return Ok(());
        }
        match mode {
            FlashProgMode::PgStartPageErase | FlashProgMode::PgStartSectorErase8K => {
                unreachable!("handled above")
            }
            FlashProgMode::V103 => unreachable!("handled above"),
            FlashProgMode::PgStart => {
                self.write_mem32(FLASH_CTLR, FLASH_FTPG)?;
                if each_word {
                    for (i, w) in le_words(data).into_iter().enumerate() {
                        self.write_mem32(addr + i as u32 * 4, w)?;
                        self.flash_wait(FLASH_WRBUSY)?;
                    }
                } else {
                    // Each of the probe's accesses takes far longer than a word needs.
                    self.write_mem32_block(addr, &le_words(data))?;
                    self.flash_wait(FLASH_WRBUSY)?;
                }
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_PGSTART)?;
            }
            FlashProgMode::Buffered => {
                // Reset the page buffer, then load each word (write + BUFLOAD), then start.
                self.write_mem32(FLASH_CTLR, FLASH_FTPG)?;
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFRST)?;
                self.flash_wait(FLASH_BUSY)?;
                let words = le_words(data);
                let fast = self.flash_load_buffer_auto(addr, &words);
                let off = self.write(DMABSTRACTAUTO, 0);
                if fast.is_err() {
                    // Word by word, from an empty buffer again: nothing is programmed before STRT.
                    self.clear_cmderr()?;
                    self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFRST)?;
                    self.flash_wait(FLASH_BUSY)?;
                    for (i, w) in words.iter().enumerate() {
                        self.write_mem32(addr + i as u32 * 4, *w)?;
                        self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFLOAD)?;
                        self.flash_wait(FLASH_BUSY)?;
                    }
                }
                off?;
                self.flash_wait(FLASH_BUSY)?;
                self.write_mem32(FLASH_ADDR, addr)?;
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_STRT)?;
            }
            FlashProgMode::M030 => {
                if !data.len().is_multiple_of(8) {
                    return Err(DmiError::OperationFailed(
                        "CH32M030 pages load 8 bytes at a time".to_owned(),
                    ));
                }
                self.write_mem32(FLASH_CTLR, FLASH_FTPG)?;
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFRST)?;
                self.flash_wait(FLASH_BUSY)?;
                for (i, pair) in data.chunks(8).enumerate() {
                    let a = addr + i as u32 * 8;
                    let w0 = u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
                    let w1 = u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
                    self.write_mem32(a, w0)?;
                    self.write_mem32(a + 4, w1)?;
                    self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFLOAD)?;
                    self.flash_wait(FLASH_BUSY)?;
                    self.flash_m030_commit(a)?;
                }
                self.write_mem32(FLASH_ADDR, addr)?;
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_STRT)?;
            }
        }
        let statr = self.flash_wait(FLASH_BUSY)?;
        self.write_mem32(FLASH_CTLR, 0)?; // clear FTPG (and any BUF bits)
        if mode == FlashProgMode::M030 {
            self.flash_m030_commit(addr)?;
        }
        self.write_mem32(FLASH_STATR, statr)?;
        self.flash_lock()?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: A page's words into the buffered controllers' page buffer, one DATA0 write each: the
    /// program buffer stores the word, sets BUFLOAD and steps on. One by one each word was some 30
    /// accesses (256 bytes on a CH32V006 behind a WCH-LinkE: 1 s on Windows). The caller turns
    /// `abstractauto` off. ja: buffered の controller の page buffer へ、1 語を DATA0 の 1 回で積む。
    /// program buffer が store、BUFLOAD、次の番地まで行う。`abstractauto` は呼び手が切る。
    fn flash_load_buffer_auto(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
        let Some((first, rest)) = words.split_first() else {
            return Ok(());
        };
        if (self.read(DMABSTRACTCS)? >> 24) & 0x1f < 5 {
            return Err(DmiError::OperationFailed(
                "the program buffer is too short".to_owned(),
            ));
        }
        let v = self.command_sequence(&[
            DmiOp::Write(DMPROGBUF0, 0x0072_a023),     // sw x7, 0(x5)
            DmiOp::Write(DMPROGBUF1, 0x4002_23b7),     // lui x7, 0x40022 (FLASH)
            DmiOp::Write(DMPROGBUF2, 0x0063_a823),     // sw x6, 0x10(x7) (CTLR)
            DmiOp::Write(DMPROGBUF0 + 3, 0x0042_8293), // addi x5, x5, 4
            DmiOp::Write(DMPROGBUF0 + 4, 0x0010_0073), // ebreak
            DmiOp::Write(DMABSTRACTCS, ABSTRACTCS_CMDERR_MASK),
            DmiOp::Write(DMDATA0, addr),
            DmiOp::Write(DMCOMMAND, 0x0023_1005), // x5 <- data0
            POLL_COMMAND,
            DmiOp::Write(DMDATA0, FLASH_FTPG | FLASH_BUFLOAD),
            DmiOp::Write(DMCOMMAND, 0x0023_1006), // x6 <- data0
            POLL_COMMAND,
            DmiOp::Write(DMDATA0, *first),
            DmiOp::Write(DMCOMMAND, 0x0027_1007), // x7 <- data0, then the program buffer
            POLL_COMMAND,
            DmiOp::Write(DMABSTRACTAUTO, 1), // a DATA0 write runs the command again
            DmiOp::Read(DMABSTRACTAUTO),
        ])?;
        for done in v.iter().take(3) {
            self.abstract_done(Some(*done))?;
        }
        self.autoexec_taken(v.get(3).copied())?;
        let mut ops: Vec<DmiOp> = rest.iter().map(|w| DmiOp::Write(DMDATA0, *w)).collect();
        ops.push(POLL_COMMAND);
        let v = self.command_sequence(&ops)?;
        self.abstract_done(v.last().copied())
    }

    /// en: The same for a CH32V103, which has no `abstractauto` and loads 16 bytes at a time: four
    /// registers take them, and the program buffer stores them, sets BUFLOAD, waits and does the
    /// commit ([`Self::flash_v103_commit`]). The registers are the program's again afterwards.
    /// ja: 同じことを CH32V103 で。4 つの register に 16 バイトを置き、program buffer が store、
    /// BUFLOAD、待ち、commit まで行う。使った register は元に戻す。
    fn flash_load_buffer_v103(&mut self, addr: u32, words: &[u32]) -> Result<(), DmiError> {
        // c.sw a0-a3, 0-12(s0); c.sw a4, 0x10(s1); 1: c.lw a0, 0xc(s1); c.andi a0, 1; c.bnez a0, 1b;
        // c.lw a0, 0(a5); c.sw a0, 0x34(s1); c.addi s0, 16; c.addi a5, 16; c.ebreak; c.nop
        const CODE: [u32; 7] = [
            0xc04c_c008,
            0xc454_c410,
            0x44c8_c898,
            0xfd75_8905,
            0xd8c8_4388,
            0x07c1_0441,
            0x0001_9002,
        ];
        const USED: [u8; 8] = [8, 9, 10, 11, 12, 13, 14, 15];
        if (self.read(DMABSTRACTCS)? >> 24) & 0x1f < CODE.len() as u32 {
            return Err(DmiError::OperationFailed(
                "the program buffer is too short".to_owned(),
            ));
        }
        let mut kept = [0; USED.len()];
        for (v, r) in kept.iter_mut().zip(USED) {
            *v = self.read_reg(RegName::Gpr(r))?;
        }
        let loaded = (|| {
            for (r, v) in [
                (8, addr),
                (9, FLASH_BASE),
                (14, FLASH_FTPG | FLASH_BUFLOAD),
                (15, addr ^ 0x1000),
            ] {
                self.write_reg(RegName::Gpr(r), v)?;
            }
            let mut ops: Vec<DmiOp> = (DMPROGBUF0..)
                .zip(CODE)
                .map(|(at, w)| DmiOp::Write(at, w))
                .collect();
            for chunk in words.chunks(4) {
                for (r, w) in (10u32..).zip(chunk) {
                    // The last one runs the program buffer after it.
                    let exec = if r == 13 { 1 << 18 } else { 0 };
                    ops.push(DmiOp::Write(DMDATA0, *w));
                    ops.push(DmiOp::Write(DMCOMMAND, 0x0023_1000 | exec | r));
                }
                ops.push(POLL_COMMAND);
            }
            for done in self.command_sequence(&ops)? {
                self.abstract_done(Some(done))?;
            }
            Ok(())
        })();
        for (v, r) in kept.into_iter().zip(USED) {
            self.write_reg(RegName::Gpr(r), v)?;
        }
        loaded
    }

    /// en: CH32V103's fast page programming (FTPG, 128-byte page): reset the page buffer, load it
    /// 16 bytes at a time (four words, then BUFLOAD, then the V103 commit), set ADDR, STRT, commit.
    /// Its standard halfword programming (FlashProgMode::V103) leaves the BOOT area untouched
    /// (0xFF read back after a "successful" write, 2026-12-01); this is what the EVT's
    /// FLASH_ProgramPage_Fast does. The page must be erased. The hart must be halted.
    /// ja: V103 の fast page 書き込み(128 B。16 B ずつ buffer に積む)。標準の halfword 書き込みは BOOT
    /// 領域に効かなかった。
    pub fn flash_program_page_v103_fast(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError> {
        if data.len() != 128 || !addr.is_multiple_of(128) {
            return Err(DmiError::OperationFailed(
                "CH32V103 fast programming writes one aligned 128-byte page".to_owned(),
            ));
        }
        self.flash_unlock()?;
        if self.read_mem32(FLASH_STATR)? & FLASH_BUSY != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        self.write_mem32(FLASH_CTLR, FLASH_FTPG)?;
        self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFRST)?;
        self.flash_wait(FLASH_BUSY)?;
        let words = le_words(data);
        if self.flash_load_buffer_v103(addr, &words).is_err() {
            // Word by word, from an empty buffer again: nothing is programmed before STRT.
            self.clear_cmderr()?;
            self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFRST)?;
            self.flash_wait(FLASH_BUSY)?;
            for (i, chunk) in words.chunks(4).enumerate() {
                let a = addr + i as u32 * 16;
                for (j, w) in chunk.iter().enumerate() {
                    self.write_mem32(a + j as u32 * 4, *w)?;
                }
                self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_BUFLOAD)?;
                self.flash_wait(FLASH_BUSY)?;
                self.flash_v103_commit(a)?;
            }
        }
        self.write_mem32(FLASH_ADDR, addr)?;
        self.write_mem32(FLASH_CTLR, FLASH_FTPG | FLASH_STRT)?;
        let statr = self.flash_wait(FLASH_BUSY)?;
        self.write_mem32(FLASH_CTLR, 0)?;
        self.flash_v103_commit(addr)?;
        self.write_mem32(FLASH_STATR, statr)?;
        self.flash_lock()?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: Program one erased 256-byte page of a CH32H417's BOOT area: the family's fast page
    /// program with CTLR bit 29 set beside FTPG. The RM does not name that bit; without it the
    /// first store never finishes (WRBSY). Found by [core], who wrote a factory bootloader back
    /// with it (2026-12-29). There is no erase here: what bit 29 makes an erase reach is not known,
    /// and the UID and the vendor's settings lie above. The hart must be halted.
    /// ja: H417 の BOOT 領域の、消えている 256 B の page を書く。CTLR の bit 29(RM に無い)を FTPG と
    /// 一緒に立てる。消去は持たない(bit 29 での消去の範囲が分かっていない)。
    pub fn flash_program_h417_boot_page(
        &mut self,
        addr: u32,
        data: &[u8; 256],
    ) -> Result<(), DmiError> {
        const BOOT_PROGRAM: u32 = 1 << 29;
        if !addr.is_multiple_of(256) {
            return Err(DmiError::OperationFailed(
                "the BOOT area is programmed in aligned 256-byte pages".to_owned(),
            ));
        }
        self.flash_unlock()?;
        let r = self.h417_boot_page(addr, data, BOOT_PROGRAM | FLASH_FTPG);
        // The mode comes down and the controller is locked whatever happened.
        let down = self.write_mem32(FLASH_CTLR, 0);
        let lock = self.flash_lock();
        r.and(down).and(lock)
    }

    fn h417_boot_page(&mut self, addr: u32, data: &[u8; 256], mode: u32) -> Result<(), DmiError> {
        let statr = self.read_mem32(FLASH_STATR)?;
        if statr & (FLASH_BUSY | FLASH_WRBUSY) != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller is still busy with an earlier operation".to_owned(),
            ));
        }
        // EOP and WRPRTERR go down on a 1, so that what is read below is this page's.
        self.write_mem32(FLASH_STATR, statr | FLASH_EOP | FLASH_WPRERR)?;
        self.write_mem32(FLASH_CTLR, mode)?;
        for (i, w) in data.as_chunks::<4>().0.iter().enumerate() {
            self.write_mem32(addr + i as u32 * 4, u32::from_le_bytes(*w))?;
            self.flash_wait(FLASH_WRBUSY)?;
        }
        self.write_mem32(FLASH_CTLR, mode | FLASH_PGSTART)?;
        let statr = self.flash_wait(FLASH_BUSY)?;
        self.write_mem32(FLASH_STATR, statr)?;
        if statr & FLASH_WPRERR != 0 {
            return Err(DmiError::OperationFailed(
                "the FLASH controller reported a write-protect error".to_owned(),
            ));
        }
        Ok(())
    }

    /// en: Program the 16 option bytes at `base` (8 halfwords of value+complement). The hart must
    /// be halted. `bytes` is the full 16-byte image exactly as `read_mem(base, 16)` returns it; each
    /// halfword is written verbatim, so the CALLER owns the complement bytes. `base` is per family
    /// and comes from the device DB (`ch32rv_target::option_bytes_layout`) - most parts put the
    /// block at `0x1FFF_F800`, but CH32M030 uses `0x1FFF_F300`, so it must not be assumed. CAUTION:
    /// a wrong RDPR (byte 0) or WRPR here enables read/write protection - an all-0xff option area
    /// means read protection ON, so RDPR is programmed first.
    /// ja: `base` の 16 byte option bytes(value+complement の 8 halfword)を program。hart は halt
    /// 済み。`bytes` は `read_mem(base,16)` の 16 byte をそのまま。各 halfword を verbatim で書くので
    /// complement は呼び出し側の責任。`base` は family 別で device DB から引く
    /// (`ch32rv_target::option_bytes_layout`)。多くは `0x1FFF_F800` だが **CH32M030 は
    /// `0x1FFF_F300`** なので決め打ちにしない。注意: RDPR(byte0)/WRPR を誤ると保護 ON(全 0xff =
    /// 読み出し保護 ON)なので RDPR を最初に書く。
    pub fn flash_program_option_bytes(
        &mut self,
        base: u32,
        bytes: &[u8; 16],
    ) -> Result<(), DmiError> {
        const FLASH_OBKEYR: u32 = 0x4002_2008; // option-write unlock (STM32F1-style OPTKEYR)
        const OPTPG: u32 = 1 << 4;
        const OPTER: u32 = 1 << 5;
        const OPTWRE: u32 = 1 << 9;
        // Unlock main flash and the option-write enable (OBKEYR sets OPTWRE); MODEKEYR is harmless.
        self.write_mem32(FLASH_KEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_KEYR, FLASH_KEY2)?;
        self.write_mem32(FLASH_OBKEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_OBKEYR, FLASH_KEY2)?;
        self.write_mem32(FLASH_MODEKEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_MODEKEYR, FLASH_KEY2)?;
        if self.read_mem32(FLASH_CTLR)? & OPTWRE == 0 {
            return Err(DmiError::OperationFailed(
                "option-byte unlock failed (OPTWRE not set)".to_owned(),
            ));
        }
        // en: Start from a clean controller. A write the program (or a tool) left behind keeps
        // its CTLR bits and a sticky WRPRTERR: on a CH32V203, a fast-page store into a protected
        // page left STATR 0x12 and CTLR PAGE_PG, the option erase that followed did its work but
        // read back WRPRTERR, and stopping there left the option bytes erased - read protection
        // on at the next reset (ArduinoCore-CH32RV, 2026-10-28).
        // ja: controller をきれいにしてから始める。前の書き込みが残した CTLR のビットと WRPRTERR
        // のせいで、V203 では option の消去は済んでいたのに誤りと読み、消えたまま止まっていた。
        self.write_mem32(FLASH_CTLR, OPTWRE)?;
        let stale = self.read_mem32(FLASH_STATR)?;
        if stale & (FLASH_WPRERR | FLASH_EOP) != 0 {
            self.write_mem32(FLASH_STATR, stale)?;
        }
        // en: Erase all option bytes (they must be blank before programming). On a read-protected
        // part this starts the mass erase of the whole flash, and the debug module may not
        // answer until it is done: a CH32X035 behind an OEP probe ran past the 4000 polls and
        // its reads timed out meanwhile (2026-10-02). So wait by time, and through read errors.
        // ja: option bytes を消す。保護のかかった part では flash 全体の消去が始まり、終わるまで DM が
        // 答えないことがある(X035、OEP 経由で 4000 回の poll を越え、その間の読みが timeout した)。
        // だから時間で待ち、読みの誤りも待ち続ける。
        // The store that sets STRT may itself not finish within the abstract command's poll (the
        // bus stalls under the erase it starts, measured on the CH32X035): it was issued, so go
        // on to the wait; each later command clears cmderr first.
        self.write_mem32(FLASH_CTLR, OPTER | OPTWRE)?;
        match self.write_mem32(FLASH_CTLR, OPTER | OPTWRE | FLASH_STRT) {
            Ok(()) | Err(DmiError::Timeout | DmiError::OperationFailed(_)) => {}
            Err(e) => return Err(e),
        }
        let statr = self.flash_wait_through(FLASH_BUSY, std::time::Duration::from_secs(10))?;
        if statr & FLASH_WPRERR != 0 {
            self.write_mem32(FLASH_CTLR, 0)?;
            return Err(DmiError::OperationFailed(
                "option-byte erase: write-protect error".to_owned(),
            ));
        }
        // Program the 8 halfwords; RDPR (halfword 0) first, so read protection is re-established
        // immediately after the erase blanked it.
        // The mass erase may still hold the bus after the option erase reads done: each step
        // here is retried through errors for a while, as the wait above.
        for i in 0..8u32 {
            self.retry_through(|dm| dm.write_mem32(FLASH_CTLR, OPTPG | OPTWRE))?;
            self.retry_through(|dm| dm.write_mem32(FLASH_CTLR, OPTPG | OPTWRE | FLASH_STRT))?;
            let lo = bytes[(i * 2) as usize];
            let hi = bytes[(i * 2 + 1) as usize];
            match self.write_mem16(base + i * 2, u16::from_le_bytes([lo, hi])) {
                Ok(()) | Err(DmiError::Timeout | DmiError::OperationFailed(_)) => {}
                Err(e) => return Err(e),
            }
            let statr = self.flash_wait_through(FLASH_BUSY, std::time::Duration::from_secs(10))?;
            if statr & FLASH_WPRERR != 0 {
                self.write_mem32(FLASH_CTLR, 0)?;
                return Err(DmiError::OperationFailed(format!(
                    "option-byte program: write-protect error at halfword {i}"
                )));
            }
        }
        self.write_mem32(FLASH_CTLR, 0)?; // clear OPTPG / OPTWRE
        Ok(())
    }
}

/// en: Which fast-program mechanism a family uses (see [`DebugModule::flash_program_page`]).
/// ja: family が使う fast-program 方式([`DebugModule::flash_program_page`] 参照)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashProgMode {
    /// X315 standard 4 KiB erase with sixteen 256-byte PG_STRT programming pages.
    PgStartPageErase,
    /// en: CH32H417: the X315 mechanism on 8 KiB pages. PER erases a 4 KiB sector or, with
    /// FLASH_CFGR0.DBMODE set, an 8 KiB one; two PERs 4 KiB apart cover 8 KiB either way (the
    /// second erases the same sector again in double-flash mode).
    /// ja: H417。8 KiB の page で X315 と同じ手順。PER は DBMODE で 4 / 8 KiB を消すので、4 KiB 離して
    /// 2 回掛ければどちらでも 8 KiB を消せる。
    PgStartSectorErase8K,
    /// V20x/V30x: load words, then set PGSTART.
    PgStart,
    /// V003/X035/L103: buffer reset, per-word write + BUFLOAD, then STRT.
    Buffered,
    /// CH32V103: standard 16-bit halfword programming (CR_PG) + the mandatory commit side effect.
    V103,
    /// en: CH32M030: buffered fast page loaded 64 bits per BUFLOAD (two word stores, then
    /// BUFLOAD), with its commit write `*(FLASH + 0x34) = *((addr & ~3) ^ 0x100)` after every
    /// buffer load, erase and program (EVT ch32m030_flash.c).
    /// ja: CH32M030。2 語を書いてから BUFLOAD(64 bit)。積み込み・消去・書き込みのたびに commit。
    M030,
}

// FLASH controller registers (memory-mapped at 0x4002_2000) and bit masks. Transcribed from
// the QingKe reference manual / wlink / WCH EVT drivers; see the FLASH-controller section above.
const FLASH_BASE: u32 = 0x4002_2000;
const FLASH_KEYR: u32 = 0x4002_2004;
const FLASH_STATR: u32 = 0x4002_200C;
const FLASH_CTLR: u32 = 0x4002_2010;
const FLASH_ADDR: u32 = 0x4002_2014;
const FLASH_MODEKEYR: u32 = 0x4002_2024;
const FLASH_BOOT_MODEKEYR: u32 = 0x4002_2028;
// Undocumented CH32V103 "commit" register (EVT ch32v10x_flash.c writes it after each op).
const FLASH_MAGIC_V103: u32 = 0x4002_2034;
/// CH32H417's block erase step: BER erases 32 KiB (64 KiB under FLASH_CFGR0.DBMODE).
const BLOCK_32K: u32 = 32 * 1024;
const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xCDEF_89AB;
// CTLR bits.
const FLASH_PG: u32 = 1 << 0; // standard programming enable (V103)
const FLASH_STRT: u32 = 1 << 6; // start erase
const FLASH_LOCK: u32 = 1 << 7;
const FLASH_FLOCK: u32 = 1 << 15; // fast-mode lock
const FLASH_FTPG: u32 = 1 << 16; // fast page program
const FLASH_FTER: u32 = 1 << 17; // fast page erase
const FLASH_BUFLOAD: u32 = 1 << 18; // load one word into the page buffer (buffered mode)
const FLASH_BUFRST: u32 = 1 << 19; // reset the page buffer (buffered mode)
const FLASH_PGSTART: u32 = 1 << 21; // start fast page program (PgStart mode)
// The erase / program mode and start bits: PG, PER, MER, OBPG, OBER, STRT, FTPG, FTER, BUFLOAD,
// BUFRST, PGSTART.
const FLASH_MODE_BITS: u32 = FLASH_PG
    | (1 << 1)
    | (1 << 2)
    | (1 << 4)
    | (1 << 5)
    | FLASH_STRT
    | FLASH_FTPG
    | FLASH_FTER
    | FLASH_BUFLOAD
    | FLASH_BUFRST
    | FLASH_PGSTART;
// STATR bits.
const FLASH_BUSY: u32 = 1 << 0;
const FLASH_WRBUSY: u32 = 1 << 1;
const FLASH_WPRERR: u32 = 1 << 4;
const FLASH_EOP: u32 = 1 << 5;

/// en: What an abstract command's `cmderr` (debug spec 0.13 §3.12.6) means, for the message.
/// ja: abstract command の `cmderr` の意味(メッセージ用)。
fn cmderr_meaning(cmderr: u32) -> &'static str {
    match cmderr {
        1 => "the debug module was still busy with the previous command",
        2 => "the debug module does not support that command",
        3 => "the command raised an exception on the target (the address may not be accessible)",
        4 => "the core was not in the state the command needs (halted or running)",
        5 => "a bus error on the target",
        _ => "the debug module reported an error",
    }
}

/// Wait for the last abstract command.
const POLL_COMMAND: DmiOp = DmiOp::PollClear {
    addr: DMABSTRACTCS,
    mask: ABSTRACTCS_BUSY,
    max_reads: 64,
};

/// Little-endian words; a length that is no multiple of 4 loses its rest (the callers check).
fn le_words(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect()
}

impl<T: DtmAccess> Drop for DebugModule<'_, T> {
    /// en: The harts halted for DATA0 / DATA1 run again when the module is done (best effort).
    /// ja: 止めた hart は module を手放すときに走らせ直す。
    fn drop(&mut self) {
        let _ = self.unpark_others();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A scriptable [`DtmAccess`] for testing DM logic offline: DMI reads return the last value set
    /// for that register (0 by default) and writes are recorded and stored.
    #[derive(Default)]
    struct MockDtm {
        regs: std::collections::HashMap<u8, u32>,
        writes: Vec<(u8, u32)>,
        hart: u32,
        /// Every abstract command fails with this cmderr.
        cmderr: u32,
    }
    impl MockDtm {
        fn set(&mut self, addr: u8, v: u32) {
            self.regs.insert(addr, v);
        }
    }
    impl DtmAccess for MockDtm {
        fn selected_hart(&self) -> u32 {
            self.hart
        }
        fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
            Ok(self.regs.get(&addr).copied().unwrap_or(0))
        }
        fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
            self.writes.push((addr, value));
            self.regs.insert(addr, value);
            // cmderr is cleared by writing ones to it, and set by a command that fails.
            if addr == DMABSTRACTCS {
                self.regs.insert(addr, 0);
            } else if addr == DMCOMMAND {
                self.regs
                    .insert(DMABSTRACTCS, self.cmderr << ABSTRACTCS_CMDERR_SHIFT);
            }
            if addr == DMCONTROL {
                if value & (1 << 31) != 0 {
                    self.regs
                        .insert(DMSTATUS, DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED);
                } else if value & (1 << 30) != 0 {
                    self.regs.insert(
                        DMSTATUS,
                        DMSTATUS_ALLRUNNING | DMSTATUS_ANYRUNNING | DMSTATUS_ALLRESUMEACK,
                    );
                }
            }
            Ok(())
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
    }

    /// The register values are fixed ones: an OR with what CTLR held once seemed to reach the next
    /// page ([core]'s trials), and an erase bit there must never be set.
    #[test]
    fn an_h417_boot_page_is_programmed_with_bit_29_and_no_erase() {
        let mut m = MockDtm::default();
        let mut dm = DebugModule::new(&mut m);
        assert!(
            dm.flash_program_h417_boot_page(0x1FFF_0080, &[0; 256])
                .is_err()
        );
        dm.flash_program_h417_boot_page(0x1FFF_0100, &[0x6f; 256])
            .unwrap();
        drop(dm);
        let data: Vec<u32> = m
            .writes
            .iter()
            .filter(|(a, _)| *a == DMDATA0)
            .map(|(_, v)| *v)
            .collect();
        assert_eq!(data.iter().filter(|v| **v == 0x6f6f_6f6f).count(), 64);
        for mode in [0x2001_0000, 0x2021_0000] {
            assert_eq!(data.iter().filter(|v| **v == mode).count(), 1);
        }
        // Nothing else with bit 29 but the addresses' and keys' own values.
        assert!(
            !data
                .iter()
                .any(|v| v >> 24 == 0x20 && ![0x2001_0000, 0x2021_0000].contains(v))
        );
    }

    #[test]
    fn hart_control_preserves_selection_across_new_modules() {
        for hart in [0, 1, 0xabcde] {
            let mut m = MockDtm {
                hart,
                ..Default::default()
            };
            // Separate modules mirror CLI wrappers and repeated borrowed transports.
            DebugModule::new(&mut m).halt().unwrap();
            DebugModule::new(&mut &mut m).resume().unwrap();
            DebugModule::new(&mut m).reset_halt().unwrap();
            let selection = ((hart & 0x3ff) << 16) | (((hart >> 10) & 0x3ff) << 6);
            let controls: Vec<_> = m.writes.iter().filter(|(a, _)| *a == DMCONTROL).collect();
            assert!(controls.iter().all(|(_, v)| v & 0x03ff_ffc0 == selection));
            for request in [0x8000_0001, 0x4000_0001, 0x8000_0003, 0x1000_0001, 1] {
                assert!(controls.iter().any(|(_, v)| *v == request | selection));
            }
        }
    }

    /// en: Asked to, the FLASH_CTLR check before a write leaves the program buffer as the
    /// WCH-Link loaded it (CH32V103's Link uses those instructions), whether the read goes through
    /// or fails; not asked, it leaves its own there (CH32V003's stub needs them gone).
    /// ja: 求められれば、書く前の FLASH_CTLR の確かめは Link が入れた program buffer を元に戻す。
    #[test]
    fn the_flash_mode_check_puts_the_program_buffer_back_when_asked() {
        let mut m = MockDtm::default();
        m.set(DMPROGBUF0, 0xffc5_f613);
        let _ = DebugModule::new(&mut m).flash_clear_stale_mode(false);
        assert_ne!(m.regs[&DMPROGBUF0], 0xffc5_f613);
        for fails in [false, true] {
            let mut m = MockDtm::default();
            m.set(DMPROGBUF0, 0xffc5_f613);
            m.set(DMPROGBUF1, 0x00b6_1563);
            if fails {
                m.cmderr = 2;
            }
            let _ = DebugModule::new(&mut m).flash_clear_stale_mode(true);
            // The check used the program buffer, and put it back last.
            assert!(m.writes.contains(&(DMPROGBUF0, 0x0002_a303)));
            assert_eq!(m.regs[&DMPROGBUF0], 0xffc5_f613, "fails = {fails}");
            assert_eq!(m.regs[&DMPROGBUF1], 0x00b6_1563, "fails = {fails}");
        }
    }

    /// The FLASH_CTLR check runs before a plain `write` to RAM too, under a program that runs on
    /// after it: inside `keeping_scratch`, x5-x7, which it uses, are read first and written back
    /// last, and the program buffer is still put back.
    #[test]
    fn the_flash_mode_check_puts_the_programs_registers_back() {
        let mut m = MockDtm::default();
        m.set(DMPROGBUF0, 0xffc5_f613);
        DebugModule::new(&mut m)
            .keeping_scratch(|dm| dm.flash_clear_stale_mode(true))
            .unwrap()
            .unwrap();
        assert_eq!(m.regs[&DMPROGBUF0], 0xffc5_f613);
        let commands: Vec<u32> = m
            .writes
            .iter()
            .filter(|(a, _)| *a == DMCOMMAND)
            .map(|(_, v)| *v)
            .collect();
        assert_eq!(commands[..3], [0x0022_1005, 0x0022_1006, 0x0022_1007]);
        let n = commands.len();
        assert!(n > 6);
        assert_eq!(commands[n - 3..], [0x0023_1005, 0x0023_1006, 0x0023_1007]);
    }

    #[test]
    fn mass_erase_is_refused_without_mer_before_any_access() {
        let mut m = MockDtm::default();
        assert!(
            DebugModule::new(&mut m)
                .flash_mass_erase(FlashProgMode::PgStartSectorErase8K)
                .is_err()
        );
        assert!(m.writes.is_empty());
    }

    #[test]
    fn block_erase_is_refused_outside_h417_before_any_access() {
        for mode in [
            FlashProgMode::PgStart,
            FlashProgMode::PgStartPageErase,
            FlashProgMode::Buffered,
            FlashProgMode::V103,
            FlashProgMode::M030,
        ] {
            let mut m = MockDtm::default();
            assert!(
                DebugModule::new(&mut m)
                    .flash_block_erase(0x0800_0000, mode)
                    .is_err()
            );
            assert!(m.writes.is_empty());
        }
    }

    #[test]
    fn is_halted_reads_dmstatus() {
        let mut m = MockDtm::default();
        m.set(DMSTATUS, DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED);
        assert!(DebugModule::new(&mut m).is_halted().unwrap());

        let mut running = MockDtm::default();
        running.set(DMSTATUS, DMSTATUS_ALLRUNNING | DMSTATUS_ANYRUNNING);
        assert!(!DebugModule::new(&mut running).is_halted().unwrap());
    }

    #[test]
    fn sdi_poll_reads_a_frame_and_clears_the_mailbox() {
        // Measured on the wire (LinkE -> L103 HelloSDI): 7 characters "uptime ".
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x7470_7507);
        m.set(DMDATA1, 0x2065_6d69);
        let got = DebugModule::new(&mut m).sdi_poll().unwrap();
        assert_eq!(got.received, b"uptime ".to_vec());
        assert_eq!(m.writes.last(), Some(&(DMDATA0, 0)));
        // 2 characters "\r\n": DATA1 is not needed.
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x000a_0d02);
        let got = DebugModule::new(&mut m).sdi_poll().unwrap();
        assert_eq!(got.received, b"\r\n".to_vec());
    }

    #[test]
    fn sdi_poll_leaves_other_framings_alone() {
        // A dmdata frame (bit 7 set) is not SDI: nothing read, nothing written.
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x4342_4187);
        let got = DebugModule::new(&mut m).sdi_poll().unwrap();
        assert!(got.received.is_empty() && got.other);
        assert!(m.writes.is_empty());
        // An empty mailbox.
        let mut m = MockDtm::default();
        let got = DebugModule::new(&mut m).sdi_poll().unwrap();
        assert_eq!(got, SdiPoll::default());
    }

    #[test]
    fn mailbox_shapes_are_told_apart() {
        use crate::dmseq::crc8;
        assert_eq!(mailbox_shape(0, 0), MailboxShape::Empty);
        assert_eq!(mailbox_shape(0x7470_7507, 0x2065_6d69), MailboxShape::Sdi);
        // dmdata "ABC" and its empty invitation frame.
        assert_eq!(mailbox_shape(0x4342_4187, 0), MailboxShape::Dmdata);
        assert_eq!(mailbox_shape(0x0000_0084, 0), MailboxShape::Dmdata);
        // A dmseq frame: status T|SYN with N = 2, payload "hi", CRC.
        let b0 = 0x80 | 0x08 | 2u8;
        let c = crc8(&[b0, b'h', b'i']);
        let d0 = u32::from_le_bytes([b0, b'h', b'i', c]);
        assert_eq!(mailbox_shape(d0, 0), MailboxShape::Dmseq);
        assert_eq!(mailbox_shape(0xffff_ffff, 0xffff_ffff), MailboxShape::Other);
        assert_eq!(mailbox_shape(0xe339_e339, 0xe339_e339), MailboxShape::Other);
    }

    #[test]
    fn sdi_prepare_clears_only_leftovers() {
        for (word, cleared) in [
            (0xffff_ffffu32, true),
            (0xe339_e339, true),
            (0x7470_7507, false),
            (0x4342_4187, false),
            (0, false),
        ] {
            let mut m = MockDtm::default();
            m.set(DMDATA0, word);
            DebugModule::new(&mut m).sdi_prepare().unwrap();
            assert_eq!(
                m.writes.last() == Some(&(DMDATA0, 0)),
                cleared,
                "{word:08x}"
            );
        }
    }

    #[test]
    fn dmdata_poll_decodes_a_frame() {
        // A 3-byte target->host frame "ABC": low byte = 0x80 | (count+4) = 0x80|7 = 0x87,
        // data bytes in DMDATA0 bits 8.. (0x41, 0x42, 0x43).
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x4342_4187);
        let got = DebugModule::new(&mut m).dmdata_poll(&[]).unwrap();
        assert_eq!(got.received, vec![0x41, 0x42, 0x43]);
        assert_eq!(got.sent, 0);
        // The ACK cleared bit7 (a bare 0: nothing to send).
        assert_eq!(m.writes.last(), Some(&(DMDATA0, 0)));
    }

    #[test]
    fn dmdata_poll_empty_when_bit7_clear() {
        // No pending frame: bit7 of DMDATA0's low byte is clear. Nothing is written either,
        // even with input queued - the target has not invited the next word yet.
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x0000_0000);
        let got = DebugModule::new(&mut m).dmdata_poll(b"xyz").unwrap();
        assert_eq!(got, DmdataPoll::default());
        assert!(m.writes.is_empty());
    }

    #[test]
    fn dmdata_poll_discards_stale_non_frame_words() {
        // Leftover from attach: bit7 set but the count field (0x3f) is not a frame's 4..=11.
        // It is cleared (so the target can write) and nothing is reported or sent.
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0xffff_ffff);
        let got = DebugModule::new(&mut m).dmdata_poll(b"abc").unwrap();
        assert_eq!(got, DmdataPoll::default());
        assert_eq!(m.writes.last(), Some(&(DMDATA0, 0)));
    }

    #[test]
    fn dmdata_poll_sends_input_on_ack() {
        // The target left an empty pending frame (0x84: bit7 + count 0+4) inviting input.
        // The ACK carries the first 3 input bytes with count+4; the rest stays with the caller.
        let mut m = MockDtm::default();
        m.set(DMDATA0, 0x0000_0084);
        let got = DebugModule::new(&mut m).dmdata_poll(b"hello").unwrap();
        assert!(got.received.is_empty());
        assert_eq!(got.sent, 3);
        assert_eq!(m.writes.last(), Some(&(DMDATA0, 0x6c65_6807)));
    }

    #[test]
    fn reg_abstract_numbers() {
        // GPRs are abstract regno 0x1000 + n.
        assert_eq!(RegName::Gpr(0).abstract_regno(), 0x1000);
        assert_eq!(RegName::Gpr(10).abstract_regno(), 0x100a); // a0
        assert_eq!(RegName::Gpr(31).abstract_regno(), 0x101f);
        // PC is read as CSR dpc.
        assert_eq!(RegName::Pc.abstract_regno(), 0x7b1);
        // A plain CSR passes through.
        assert_eq!(RegName::Csr(0x300).abstract_regno(), 0x300); // mstatus
    }

    #[test]
    fn host_input_frame_encoding() {
        // Empty: a bare ACK (0), no bit7 (host->target).
        assert_eq!(encode_host_input(&[]), 0);
        // One byte sits at <<8; the low byte is count + 4 (minichlink `i + 4`).
        assert_eq!(encode_host_input(&[0xaa]), 0x0000_aa05);
        // Three bytes fill bytes 1..4; count 3 + 4.
        assert_eq!(encode_host_input(&[0x11, 0x22, 0x33]), 0x3322_1107);
        // Never sets bit7 in the count byte.
        assert_eq!(encode_host_input(&[0xff; 3]) & 0x80, 0);
        // More than 3 bytes: only 3 carried, count saturates at 3 (+4 bias).
        assert_eq!(encode_host_input(&[1, 2, 3, 4, 5]) & 0xff, 7);
    }

    /// A DM with `harts` harts (hartsel past the last one reads back but says nonexistent, as on
    /// a CH32H417) or, with `harts = 0`, one that keeps any hartsel and never says nonexistent
    /// (a CH32V103). Hart k > 0 starts running; halt / resume requests take at once.
    struct HartsDtm {
        harts: u32,
        sel: u32,
        halted: Vec<bool>,
        halts: Vec<u32>,
        resumes: Vec<u32>,
    }
    impl HartsDtm {
        fn new(harts: u32) -> Self {
            HartsDtm {
                harts,
                sel: 0,
                halted: vec![true, false, false, false, false, false],
                halts: Vec::new(),
                resumes: Vec::new(),
            }
        }
    }
    impl DtmAccess for HartsDtm {
        /// Follows DMCONTROL writes, as a WCH-Link does.
        fn selected_hart(&self) -> u32 {
            self.sel
        }
        fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
            Ok(match addr {
                DMCONTROL => (self.sel << 16) | 1,
                DMSTATUS if self.harts != 0 && self.sel >= self.harts => {
                    DMSTATUS_ALLNONEXISTENT | DMSTATUS_ANYNONEXISTENT
                }
                DMSTATUS if self.halted[self.sel as usize] => {
                    DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED
                }
                DMSTATUS => DMSTATUS_ALLRUNNING | DMSTATUS_ANYRUNNING | DMSTATUS_ALLRESUMEACK,
                _ => 0,
            })
        }
        fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
            if addr == DMCONTROL {
                self.sel = (value >> 16) & 0x3ff;
                let k = self.sel as usize;
                if value & (1 << 31) != 0 && k < self.halted.len() && !self.halted[k] {
                    self.halted[k] = true;
                    self.halts.push(self.sel);
                }
                if value & (1 << 30) != 0 && k < self.halted.len() && self.halted[k] {
                    self.halted[k] = false;
                    self.resumes.push(self.sel);
                }
            }
            Ok(())
        }
        fn dmi_nop(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
    }

    #[test]
    fn another_running_hart_is_halted_while_data0_is_used_and_runs_again() {
        let mut t = HartsDtm::new(2);
        {
            let mut dm = DebugModule::new(&mut t);
            dm.read_reg(RegName::Gpr(3)).unwrap();
            dm.read_reg(RegName::Gpr(4)).unwrap();
        }
        assert_eq!(t.halts, vec![1], "hart 1 halted once for both reads");
        assert_eq!(t.resumes, vec![1], "and run again when the module is done");
        assert_eq!(t.sel, 0, "hart 0 selected again");
        // A transport that knows its selection from DMCONTROL writes (a WCH-Link) is put back
        // on hart 0 too, also between the reads: they go to the hart that was selected.
        let mut t = HartsDtm::new(2);
        {
            let mut dm = DebugModule::new(&mut t);
            dm.read_reg(RegName::Gpr(3)).unwrap();
            assert_eq!(dm.dtm.selected_hart(), 0);
        }
        assert_eq!(t.sel, 0);
    }

    #[test]
    fn a_hart_someone_else_halted_is_left_halted() {
        let mut t = HartsDtm::new(2);
        t.halted[1] = true;
        DebugModule::new(&mut t).read_reg(RegName::Gpr(3)).unwrap();
        assert!(t.halts.is_empty() && t.resumes.is_empty());
        assert!(t.halted[1]);
    }

    #[test]
    fn a_dm_that_never_says_nonexistent_has_no_other_hart() {
        let mut t = HartsDtm::new(0);
        DebugModule::new(&mut t).read_reg(RegName::Gpr(3)).unwrap();
        assert!(t.halts.is_empty() && t.resumes.is_empty(), "{:?}", t.halts);
        assert_eq!(t.sel, 0);
    }
}
