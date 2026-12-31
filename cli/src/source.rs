//! en: DMI-backed runtime I/O sources shared by `monitor`, `run` and `arduino monitor`
//! (docs/cli.ja.md §4.5): `dmdata` (the ch32fun/minichlink DM data0/data1 mailbox), `dmseq` (the
//! same mailbox with sequence numbers and a CRC-8 - OEP `target.console` framing 2) and `rtt`
//! (a SEGGER-format ring buffer in target RAM). Both are bidirectional: one [`DmiSource::poll`]
//! drains the target's output and hands over pending host input. Also here: the output [`Sink`]
//! (raw bytes on stdout, or `output` NDJSON events on stderr under `--json`, where stdout is
//! reserved for the result envelope) and the reader thread that feeds host input (stdin or a
//! socket) into a channel.
//!
//! `rtt` reads and writes target RAM over the Debug Module, which needs the hart halted, so a
//! poll briefly halts the core (unless it already is - a `run` servicing semihosting leaves a
//! halted core alone). `dmdata` only touches the DM data registers and never halts.
//!
//! ja: `monitor`/`run`/`arduino monitor` が共用する DMI 経由の実行時 I/O source(dmdata / rtt)。
//! どちらも双方向で、1 回の [`DmiSource::poll`] で target 出力を汲み host 入力を渡す。出力先
//! [`Sink`](生 stdout。`--json` 時は stdout を envelope に譲り stderr の `output` event)と、
//! host 入力(stdin / socket)を channel に流す reader thread もここに置く。`rtt` は RAM の
//! 読み書きに halt が要るので poll ごとに一瞬 halt する(既に halt 中ならそのまま)。

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use ch32rv_contract::event::Event;
use ch32rv_contract::policy::MonitorSource;
use ch32rv_contract::{ErrorKind, Warning};
use ch32rv_dmi::{DmSeq, DmiError, dmseq};

use crate::args::Cli;
use crate::session::Session;

// ---- RTT control block layout (SEGGER format; ArduinoCore-CH32RV SerialRTT publishes the same) ----

/// SRAM starts here on every CH32 but the CH32H417 (see [`rtt_window`]).
const RTT_RAM_BASE: u32 = 0x2000_0000;
/// en: CH32H417: no RAM at 0x20000000 (RM table 4-2); the shared SRAM starts at 0x20100000, where
/// the boot copies the first 64 KiB of code, and data follows.
/// ja: H417 は 0x20000000 に RAM が無い。共有 SRAM は 0x20100000 から(先頭 64 KiB はコードの写し)。
const H417_RAM_BASE: u32 = 0x2010_0000;

/// The RAM window an RTT control block is looked for in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RttWindow {
    pub base: u32,
    pub len: u32,
}
/// The control-block id string the target publishes once its RTT channel is up.
const RTT_MAGIC: &[u8] = b"SEGGER RTT";
/// Sanity cap on a ring-buffer size read out of RAM (reject a half-initialized / garbage block).
const RTT_MAX_BUF: u32 = 0x1_0000;
/// Sanity cap on the channel counts in the header.
const RTT_MAX_CHANNELS: u32 = 16;
/// Scan length when the target's SRAM size is unknown (the `_SEGGER_RTT` block lives in early .bss).
const RTT_DEFAULT_SCAN: u32 = 8 * 1024;
/// Header: id[16] + max_up(4) + max_down(4); then `max_up` up descriptors, then the down ones.
const RTT_HEADER_LEN: u32 = 24;
/// One ring descriptor: name(+0) buffer(+4) size(+8) write_off(+12) read_off(+16) flags(+20).
const RTT_DESC_LEN: u32 = 24;
const RTT_DESC_WRITE_OFF: u32 = 12;
const RTT_DESC_READ_OFF: u32 = 16;

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// A control block found in a RAM snapshot: its offset and channel counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RttHeader {
    offset: usize,
    max_up: u32,
    max_down: u32,
}

/// The live fields of one ring descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RingDesc {
    buffer: u32,
    size: u32,
    wr: u32,
    rd: u32,
}

impl RingDesc {
    /// Parse and validate a 24-byte descriptor (buffer in RAM, sane size, offsets in range).
    fn parse(d: &[u8]) -> Option<Self> {
        if d.len() < RTT_DESC_LEN as usize {
            return None;
        }
        let desc = RingDesc {
            buffer: le32(d, 4),
            size: le32(d, 8),
            wr: le32(d, 12),
            rd: le32(d, 16),
        };
        let ok = desc.size > 0
            && desc.size <= RTT_MAX_BUF
            && desc.wr < desc.size
            && desc.rd < desc.size
            && desc.buffer >= RTT_RAM_BASE;
        ok.then_some(desc)
    }

    fn used(&self) -> u32 {
        if self.wr >= self.rd {
            self.wr - self.rd
        } else {
            self.size - self.rd + self.wr
        }
    }
}

/// Find a SEGGER RTT control block in a RAM snapshot: the magic, a header with sane channel
/// counts, and an up[0] descriptor that validates. Validating rejects a stray copy of the magic
/// that lives in a ring buffer's own contents, not in a real block.
fn find_control_block(snap: &[u8]) -> Option<RttHeader> {
    let mut from = 0usize;
    while let Some(rel) = snap[from..]
        .windows(RTT_MAGIC.len())
        .position(|w| w == RTT_MAGIC)
    {
        let pos = from + rel;
        let hdr_end = pos + RTT_HEADER_LEN as usize;
        if hdr_end + RTT_DESC_LEN as usize <= snap.len() {
            let max_up = le32(snap, pos + 16);
            let max_down = le32(snap, pos + 20);
            if (1..=RTT_MAX_CHANNELS).contains(&max_up)
                && max_down <= RTT_MAX_CHANNELS
                && RingDesc::parse(&snap[hdr_end..]).is_some()
            {
                return Some(RttHeader {
                    offset: pos,
                    max_up,
                    max_down,
                });
            }
        }
        from = pos + 1;
    }
    None
}

// ---- sources ----

/// Target addresses of the RTT ring descriptors this session streams (channel 0 each way).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RttChannels {
    up: u32,
    down: Option<u32>,
}

/// An opened runtime output source over the Debug Module.
pub(crate) enum DmiSource {
    Dmdata,
    Dmseq(Box<DmseqStream>),
    Sdi(SdiStream),
    Rtt(RttChannels),
}

/// en: How long to read no SDI frame before saying so: the mailbox holding another framing's word
/// means another console (dmdata / dmseq), an empty one may be a LinkE's own SDI forwarding taking
/// the frames first (or a sketch that has not printed).
/// ja: SDI の frame が来ないと言うまでの時間。郵便受けに別の framing の語があれば別の console、
/// 空なら LinkE の SDI 転送が先に取っている(か、まだ何も出していない)。
const SDI_QUIET_AFTER: Duration = Duration::from_secs(3);

/// One `sdi` session over the Debug Module.
pub(crate) struct SdiStream {
    opened: Instant,
    seen_frame: bool,
    seen_other: bool,
    reported: bool,
    notices: Vec<(&'static str, String)>,
}

/// en: How long to read nothing that is a dmseq frame before saying there is no dmseq console on
/// this target. The spec leaves the delay to the host; long enough that a target which simply has
/// not printed yet (it still posts empty frames) is never reported, short enough to answer
/// "why is nothing coming out?" while the user is still looking.
/// ja: 「この target に dmseq console が無い」と報告するまでの時間(仕様は host 任せ)。まだ印字
/// していないだけの target(空フレームは出している)を誤報しない長さで、利用者が見ている間に
/// 「何も出ない」に答えられる短さ。
const DMSEQ_NO_CONSOLE_AFTER: Duration = Duration::from_secs(3);

/// en: The target's output that never reached the reader, for the notices of every monitor: bytes
/// that left the probe's buffer before they were read (their number is known), and places where the
/// target itself discarded (it is not). Without them a missing answer in a console's record looks
/// the same whether the target was silent or its answer was lost ([core] 2026-12-27). At most one
/// round a [`LOSS_EVERY`], so a console that loses all the time does not flood.
/// ja: 読み手に届かなかった target の出力。読む前に probe の buffer から消えた分(数が分かる)と、target が
/// 自分で捨てた所(数は分からない)。これが無いと、返事の無い記録が、target が黙っていたのか、返事が失われた
/// のか区別できない。失い続ける console で溢れないよう、伝えるのは LOSS_EVERY に 1 回まで。
#[derive(Default)]
pub(crate) struct Losses {
    bytes: u64,
    discards: u32,
    /// Output has come: a discard before the first of it was before anyone read, and is no news.
    heard: bool,
    said: Option<Instant>,
}

/// The least time between two rounds of loss notices.
const LOSS_EVERY: Duration = Duration::from_secs(1);

/// The notice's code for bytes gone before they were read.
pub(crate) const OUTPUT_LOST: &str = "output-lost";
/// The notice's code for output the target discarded.
pub(crate) const OUTPUT_DISCARDED: &str = "output-discarded";

impl Losses {
    /// Output came.
    pub(crate) fn heard(&mut self) {
        self.heard = true;
    }

    /// `n` bytes were gone before they were read.
    pub(crate) fn lost(&mut self, n: u64) {
        self.bytes = self.bytes.saturating_add(n);
    }

    /// The target discarded output right before what comes next.
    pub(crate) fn discarded(&mut self) {
        if self.heard {
            self.discards = self.discards.saturating_add(1);
        }
    }

    /// What to say now; `last` when nothing is read after this (nothing is held back then).
    pub(crate) fn take(&mut self, last: bool) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if (self.bytes, self.discards) == (0, 0)
            || (!last && self.said.is_some_and(|t| t.elapsed() < LOSS_EVERY))
        {
            return out;
        }
        self.said = Some(Instant::now());
        let (bytes, discards) = (
            std::mem::take(&mut self.bytes),
            std::mem::take(&mut self.discards),
        );
        if bytes > 0 {
            out.push((
                OUTPUT_LOST,
                format!("{bytes} byte(s) of the target's output were lost: read too late, after the probe's buffer had filled"),
            ));
        }
        if discards > 0 {
            out.push((
                OUTPUT_DISCARDED,
                format!("the target discarded some of its output in {discards} place(s): nobody took it in time"),
            ));
        }
        out
    }
}

/// One `dmseq` session: the framing state plus what the stream should tell the user about it.
pub(crate) struct DmseqStream {
    session: DmSeq,
    opened: Instant,
    no_console_reported: bool,
    notices: Vec<(&'static str, String)>,
    /// The last byte handed out did not end a line.
    mid_line: bool,
    losses: Losses,
    /// Where in the bytes last handed out the target had discarded output (before that byte).
    discard_at: Option<usize>,
}

pub(crate) enum OpenError {
    /// The source is not a DMI one (uart/sdi go through the probe's CDC port).
    NotDmi,
    /// No RTT control block appeared in the scanned RAM window.
    NoControlBlock {
        window: RttWindow,
    },
    Dmi(DmiError),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NotDmi => f.write_str("not a DMI source"),
            OpenError::NoControlBlock { window } => write!(
                f,
                "no SEGGER RTT control block in {} bytes of RAM from 0x{:08x} (flash an RTT sketch first)",
                window.len, window.base
            ),
            OpenError::Dmi(e) => write!(f, "{e}"),
        }
    }
}

impl From<DmiError> for OpenError {
    fn from(e: DmiError) -> Self {
        OpenError::Dmi(e)
    }
}

fn transport(e: ch32rv_wchlink::WchLinkError) -> DmiError {
    DmiError::Transport(e.to_string())
}

/// en: What RTT needs of a target: run control and byte-granular memory access (the hart halted
/// for the memory). A WCH-Link session and an OEP probe's riscv-dm (`crate::oep`) both provide it,
/// so one RTT implementation streams on either.
/// ja: RTT が target に求めるもの: run control と byte 単位の memory(memory は hart を止めて)。
/// WCH-Link の session と OEP の probe の riscv-dm が両方持つので、RTT の実装は 1 つで済む。
pub(crate) trait RttTarget {
    fn is_halted(&mut self) -> Result<bool, DmiError>;
    fn halt(&mut self) -> Result<(), DmiError>;
    fn resume(&mut self) -> Result<(), DmiError>;
    /// `len` bytes at `addr` (hart halted).
    fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError>;
    /// `data` at `addr`, byte-granular (hart halted).
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError>;
}

impl RttTarget for Session {
    fn is_halted(&mut self) -> Result<bool, DmiError> {
        self.dm().is_halted()
    }

    fn halt(&mut self) -> Result<(), DmiError> {
        self.dm().halt()
    }

    fn resume(&mut self) -> Result<(), DmiError> {
        self.dm().resume()
    }

    fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
        if !crate::session::link_fast_read_ok(
            self.probe_info.variant,
            self.attach.family_byte,
            addr,
            len,
        ) {
            return self.dm().read_mem(addr, len);
        }
        self.link().read_mem(addr, len).map_err(transport)
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError> {
        self.dm().write_mem(addr, data)
    }
}

/// en: Find the RTT control block in the first `scan_len` bytes of RAM (retried while the target
/// is still starting up) and leave the hart HALTED; the caller resumes it. A block with more
/// than one channel per direction is warned about: only channel 0 is streamed.
/// ja: RAM の先頭 `scan_len` byte から control block を探し(target の起動中は数回やり直す)、hart を
/// 止めたまま返す(resume は呼び出し側)。
pub(crate) fn rtt_find(
    t: &mut impl RttTarget,
    window: RttWindow,
    warnings: &mut Vec<Warning>,
) -> Result<RttChannels, OpenError> {
    rtt_find_within(t, window, warnings, 10, RTT_START_WAIT)
}

/// en: How long a target may take to publish its control block: past this it is not coming, and
/// what was read later than this needs no second look.
/// ja: control block を待つ時間。これより後に読んだ所は、見直さなくてよい。
const RTT_START_WAIT: Duration = Duration::from_secs(3);

/// en: [`rtt_find`] with up to `tries` scans (100 ms apart, two at least, no new one after `wait`);
/// the core runs between and after a failed one. Each scan goes in [`RttScan`] steps, so the hart
/// stops only briefly at a time. A scan that outlasts `wait` is repeated only up to where it was
/// then: 64 KiB take 9 s through a WCH-Link (CH549), whose SRAM is read through the Debug Module,
/// and ten times that on a busy PC; "no control block" came after 19 s, now 13 s (CH32V203RB,
/// 2026-12-26).
/// ja: `tries` 回まで走査する(100 ms おき、2 回は見る、`wait` を過ぎたら新しく始めない)。`wait` を
/// 過ぎても続いた走査は、過ぎた時点で読んでいた所までだけ見直す。CH549 の Link では 64 KiB に
/// 9 秒(PC が混んでいるとその 10 倍)かかり、「無い」と言うまで 19 秒だったのが 13 秒になった。
fn rtt_find_within(
    t: &mut impl RttTarget,
    window: RttWindow,
    warnings: &mut Vec<Warning>,
    tries: usize,
    wait: Duration,
) -> Result<RttChannels, OpenError> {
    let started = std::time::Instant::now();
    let mut len = window.len;
    for i in 0..tries {
        if i >= 2 && started.elapsed() >= wait {
            break;
        }
        if i > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut scan = RttScan::new(RttWindow { len, ..window });
        // Where this scan was when `wait` had passed.
        let mut late: Option<u32> = None;
        loop {
            if late.is_none() && started.elapsed() >= wait {
                late = Some(scan.at);
            }
            match scan.step(t, warnings)? {
                ScanStep::Found(ch) => return Ok(ch),
                ScanStep::More => {}
                ScanStep::Done => break,
            }
        }
        if let Some(at) = late {
            if at == 0 {
                break;
            }
            // A block that starts just before `at` ends past it.
            len = len.min(at + RTT_HEADER_LEN + RTT_DESC_LEN);
        }
    }
    Err(OpenError::NoControlBlock { window })
}

/// en: How much RAM one scan step reads with the hart stopped. Measured with a sketch timing its
/// own loop (2026-12-01): a whole 64 KiB window in one stop held it 1.18 s (CH32V307, WCH-LinkE);
/// a 256-byte step about 7-17 ms (halting alone costs some 7 ms), a 2 KiB one 28-49 ms.
/// ja: 走査の 1 歩で hart を止めて読む量。64 KiB を一度に読むと 1.18 秒止めた(V307)。256 B で約
/// 7〜17 ms(止めるだけで約 7 ms)、2 KiB で 28〜49 ms。
const RTT_SCAN_STEP: u32 = 256;

/// en: A scan for the RTT control block in steps: each halts the hart, reads one step of the
/// window (plus a header and a descriptor past it, so a block across the boundary is seen
/// whole), and lets the hart run again unless the block is there (then it stays HALTED, as
/// [`rtt_find`] leaves it).
/// ja: 歩みに分けた control block の走査。1 歩ごとに止めて読み、見つからなければ走らせる。
pub(crate) struct RttScan {
    window: RttWindow,
    at: u32,
    step: u32,
}

/// What one step of an [`RttScan`] found.
pub(crate) enum ScanStep {
    /// The control block (the hart is left halted).
    Found(RttChannels),
    /// Not in this step; more of the window is left.
    More,
    /// The whole window was read without finding it.
    Done,
}

impl RttScan {
    pub(crate) fn new(window: RttWindow) -> Self {
        RttScan {
            window,
            at: 0,
            step: RTT_SCAN_STEP,
        }
    }

    pub(crate) fn step(
        &mut self,
        t: &mut impl RttTarget,
        warnings: &mut Vec<Warning>,
    ) -> Result<ScanStep, OpenError> {
        let w = self.window;
        if self.at >= w.len {
            return Ok(ScanStep::Done);
        }
        let len = (self.step + RTT_HEADER_LEN + RTT_DESC_LEN).min(w.len - self.at);
        t.halt()?;
        let snap = match t.read(w.base + self.at, len) {
            Ok(b) => b,
            // The first read failing is an error; a later one ends the window there.
            Err(e) if self.at == 0 => {
                let _ = t.resume();
                return Err(e.into());
            }
            Err(_) => {
                t.resume()?;
                self.at = w.len;
                return Ok(ScanStep::Done);
            }
        };
        if let Some(h) = find_control_block(&snap) {
            return Ok(ScanStep::Found(channels_of(h, w.base + self.at, warnings)));
        }
        t.resume()?;
        self.at += self.step;
        Ok(if self.at >= w.len {
            ScanStep::Done
        } else {
            ScanStep::More
        })
    }
}

/// The channels of a control block found at `h.offset` from `base`.
fn channels_of(h: RttHeader, base: u32, warnings: &mut Vec<Warning>) -> RttChannels {
    if h.max_up > 1 || h.max_down > 1 {
        warnings.push(Warning {
            code: "rtt-channels".to_owned(),
            msg: format!(
                "the RTT control block has {} up / {} down channels; only channel 0 is streamed",
                h.max_up, h.max_down
            ),
        });
    }
    let block = base + h.offset as u32;
    let up = block + RTT_HEADER_LEN;
    let down = (h.max_down >= 1).then_some(up + RTT_DESC_LEN * h.max_up);
    RttChannels { up, down }
}

/// en: One RTT exchange: halt (unless already halted, as a semihosting stop `run` services is),
/// drain up[0], feed down[0] from `input`, resume.
/// ja: RTT の交換 1 回: 止め(既に止まっていればそのまま)、up[0] を汲み、`input` を down[0] に入れ、走らせる。
pub(crate) fn rtt_poll(
    t: &mut impl RttTarget,
    ch: RttChannels,
    input: &mut Vec<u8>,
) -> Result<Vec<u8>, DmiError> {
    let was_halted = t.is_halted()?;
    if !was_halted {
        t.halt()?;
    }
    let result = rtt_exchange(t, ch, input);
    if !was_halted {
        t.resume()?;
    }
    result
}

/// en: The RTT scan window for a chip: its SRAM (from `db`) from 0x20000000, or a default. A
/// CH32H417's SRAM starts at 0x20100000 with the 64 KiB code copy first, so its window covers
/// that and the 64 KiB of data after it.
/// ja: RTT を探す範囲。SRAM(DB)を 0x20000000 から。H417 は 0x20100000 から、コードの写しと
/// その後の 64 KiB。
pub(crate) fn rtt_window_in(db: &ch32rv_target::Db, chip_id: Option<u32>) -> RttWindow {
    match chip_id.map(|id| db.resolve_by_chip_id(id)) {
        Some(ch32rv_target::Resolution::Sku(s)) if s.family.eq_ignore_ascii_case("CH32H417") => {
            RttWindow {
                base: H417_RAM_BASE,
                len: 128 * 1024,
            }
        }
        part => RttWindow {
            base: RTT_RAM_BASE,
            len: part
                .and_then(|p| p.geometry())
                .filter(|&(_, sram)| sram > 0)
                .map_or(RTT_DEFAULT_SCAN, |(_, sram)| sram.min(64 * 1024)),
        },
    }
}

/// [`rtt_window_in`] with the built-in DB.
pub(crate) fn rtt_window(chip_id: Option<u32>) -> RttWindow {
    rtt_window_in(&ch32rv_target::Db::builtin(), chip_id)
}

impl DmiSource {
    /// en: Open `source` on an attached session. `rtt` scans RAM for the control block (the
    /// target has usually been running since power-on, so begin() has published it; a few
    /// retries cover a very early attach) and leaves the core HALTED - the caller resumes it.
    /// `dmdata` needs no setup. A block with more than one channel per direction is reported as
    /// a warning: only channel 0 is streamed.
    /// ja: attach 済み session 上で source を開く。`rtt` は RAM を走査して control block を見つけ、
    /// core を halt のまま返す(resume は呼び出し側)。channel が複数ある block は警告して 0 番だけ流す。
    pub(crate) fn open(
        session: &mut Session,
        source: MonitorSource,
        warnings: &mut Vec<Warning>,
    ) -> Result<Self, OpenError> {
        match source {
            MonitorSource::Dmdata => {
                // Empty the mailbox before the core runs: a word left in data0 by attach/flash
                // reads as host input on the target (see `DebugModule::dmdata_clear`).
                session.dm().dmdata_clear()?;
                Ok(DmiSource::Dmdata)
            }
            MonitorSource::Dmseq => {
                // en: Nothing to set up, and in particular the mailbox is NOT cleared the way
                // `dmdata` clears it. dmseq's ownership rule is that the host writes DATA0 only
                // while bit 7 is set, and a conforming target reads a zero word as silence, not as
                // an answer - so clearing could only destroy a frame that was already posted and
                // make the target wait out its timeout (up to 1 s) before posting it again, with a
                // spurious "output was dropped" warning on the way. What a stale mailbox needs
                // instead is already in the framing: whatever the probe's attach left in DATA0
                // (measured: 0xe339e339 on a CH32V203, 0xffffffff elsewhere) fails the target's
                // answer check, so the target posts its frame again by itself. Verified on a
                // CH32V203 with a target left latched for 12 s: the session syncs and streams both
                // ways without the host writing anything first.
                // ja: 準備は無く、特に **`dmdata` のような mailbox クリアはしない**。dmseq の所有権
                // 規則では host は bit 7 が 1 のときしか DATA0 を書かず、規格どおりの target は 0 の
                // word を「沈黙」と読む(答えとは見ない)。したがってクリアは、既に出ているフレームを
                // 壊して target の timeout(最大 1 秒)を待たせ、偽の「出力が捨てられた」警告まで出す
                // だけになる。古い mailbox の始末は framing 側にある: probe の attach が DATA0 に
                // 残す値(実測 CH32V203 は 0xe339e339、他は 0xffffffff)は target の答え検査を通らない
                // ので、target が自分でフレームを出し直す。12 秒放置して latch させた CH32V203 で
                // 確認済み(host が先に何も書かなくても同期し、双方向に流れる)。
                Ok(DmiSource::Dmseq(Box::new(DmseqStream {
                    session: DmSeq::new(),
                    opened: Instant::now(),
                    no_console_reported: false,
                    mid_line: false,
                    notices: Vec::new(),
                    losses: Losses::default(),
                    discard_at: None,
                })))
            }
            MonitorSource::Sdi => {
                // A leftover of attach / flash in DATA0 would keep an SDI_Printf target waiting.
                session.dm().sdi_prepare()?;
                Ok(DmiSource::Sdi(SdiStream {
                    opened: Instant::now(),
                    seen_frame: false,
                    seen_other: false,
                    reported: false,
                    notices: Vec::new(),
                }))
            }
            MonitorSource::Rtt => Self::open_rtt(session, warnings),
            MonitorSource::Auto
            | MonitorSource::Uart
            | MonitorSource::FixtureUart
            | MonitorSource::Hid => Err(OpenError::NotDmi),
        }
    }

    /// The dmseq session's target restarts seen so far (0 for the other sources).
    pub(crate) fn restarts(&self) -> u64 {
        match self {
            DmiSource::Dmseq(st) => st.session.restarts,
            _ => 0,
        }
    }

    fn open_rtt(session: &mut Session, warnings: &mut Vec<Warning>) -> Result<Self, OpenError> {
        // How much RAM to scan: the target's SRAM (from the session's DB, which may carry an
        // overlay) or a default.
        let window = rtt_window_in(session.db(), Some(session.attach.chip_id));
        Ok(DmiSource::Rtt(rtt_find(session, window, warnings)?))
    }

    /// en: Anything the source wants said to the user since the last poll (dmseq: the target's
    /// timeout, "no console here"). Taken, not peeked, so each notice is reported once.
    /// ja: 前回以降に source が利用者へ伝えたいこと(dmseq の TO / console 不在)。取り出したら消える。
    pub(crate) fn take_notices(&mut self) -> Vec<(&'static str, String)> {
        match self {
            DmiSource::Dmseq(st) => {
                let mut n = std::mem::take(&mut st.notices);
                n.append(&mut st.losses.take(false));
                n
            }
            DmiSource::Sdi(st) => std::mem::take(&mut st.notices),
            DmiSource::Dmdata | DmiSource::Rtt(_) => Vec::new(),
        }
    }

    /// en: Where in the bytes of the last poll the target had discarded output (the offset of the
    /// first byte after it), for the broker's marks. ja: 直前の poll の中で、target が捨てた位置。
    pub(crate) fn take_discard(&mut self) -> Option<usize> {
        match self {
            DmiSource::Dmseq(st) => st.discard_at.take(),
            _ => None,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            DmiSource::Dmdata => "dmdata",
            DmiSource::Dmseq(_) => "dmseq",
            DmiSource::Sdi(_) => "sdi",
            DmiSource::Rtt(_) => "rtt",
        }
    }

    /// How long to wait between polls that returned nothing.
    pub(crate) fn idle(&self) -> Duration {
        match self {
            DmiSource::Dmdata => Duration::from_millis(2),
            // The target waits 1 s for an answer once it has had one, and drops what it writes
            // after that, so the poll interval is what decides whether output survives.
            DmiSource::Dmseq(_) => Duration::from_millis(2),
            // SDI_Printf waits while the mailbox is full: the sooner it is read, the less the
            // sketch waits.
            DmiSource::Sdi(_) => Duration::from_millis(1),
            DmiSource::Rtt(_) => Duration::from_millis(50),
        }
    }

    /// One-line description for the human "monitor: ..." banner.
    pub(crate) fn describe(&self) -> String {
        match self {
            DmiSource::Dmdata => "dmdata (DMI mailbox, core runs)".to_owned(),
            DmiSource::Dmseq(_) => "dmseq (DMI mailbox, sequenced + CRC, core runs)".to_owned(),
            DmiSource::Sdi(_) => "sdi (WCH SDI_Printf mailbox over DMI, core runs)".to_owned(),
            DmiSource::Rtt(ch) => format!(
                "rtt (RAM ring @ 0x{:08x}, core briefly halts per poll)",
                ch.up - RTT_HEADER_LEN
            ),
        }
    }

    /// en: One exchange: returns the target's output since the last poll and removes from the
    /// front of `input` whatever was handed to the target (dmdata: up to 3 bytes per target
    /// frame; rtt: as much as the down ring has room for).
    /// ja: 1 回の交換。前回以降の target 出力を返し、target へ渡せた分だけ `input` の先頭を消す。
    pub(crate) fn poll(
        &mut self,
        session: &mut Session,
        input: &mut Vec<u8>,
    ) -> Result<Vec<u8>, DmiError> {
        match self {
            DmiSource::Dmdata => {
                let r = session.dm().dmdata_poll(&input[..input.len().min(3)])?;
                input.drain(..r.sent);
                Ok(r.received)
            }
            DmiSource::Dmseq(st) => {
                let take = input.len().min(dmseq::MAX_HOST_PAYLOAD);
                let r = session.dm().dmseq_poll(&mut st.session, &input[..take])?;
                input.drain(..r.sent);
                // en: The target dropped bytes before this frame: what it carries does not continue
                // a line left open, so that line ends here (the piece before is kept, cut).
                // ja: このフレームの前に target が捨てた: 開いた行の続きではないので、そこで改行する。
                let mut out = r.received;
                if r.discontinuity {
                    st.losses.discarded();
                    if st.mid_line {
                        out.insert(0, b'\n');
                    }
                    st.discard_at = Some(usize::from(st.mid_line));
                }
                if let Some(&last) = out.last() {
                    st.losses.heard();
                    st.mid_line = last != b'\n';
                }
                if !st.session.synced()
                    && !st.no_console_reported
                    && st.opened.elapsed() >= DMSEQ_NO_CONSOLE_AFTER
                {
                    st.no_console_reported = true;
                    st.notices.push((
                        "dmseq-no-console",
                        format!(
                            "no dmseq frame in {} s ({} word(s) rejected): this target may not \
                             have a dmseq console (SerialDMSeq) - `--source dmdata` speaks the \
                             older framing",
                            DMSEQ_NO_CONSOLE_AFTER.as_secs(),
                            st.session.invalid
                        ),
                    ));
                }
                Ok(out)
            }
            DmiSource::Sdi(st) => {
                // SDI carries nothing from host to target.
                input.clear();
                let r = session.dm().sdi_poll()?;
                st.seen_frame |= !r.received.is_empty();
                st.seen_other |= r.other;
                if !st.seen_frame && !st.reported && st.opened.elapsed() >= SDI_QUIET_AFTER {
                    st.reported = true;
                    st.notices.push(if st.seen_other {
                        (
                            "sdi-no-console",
                            format!(
                                "no SDI frame in {} s, and the mailbox holds another framing: this \
                                 target may print with dmdata or dmseq instead",
                                SDI_QUIET_AFTER.as_secs()
                            ),
                        )
                    } else {
                        (
                            "sdi-quiet",
                            format!(
                                "no SDI frame in {} s: the sketch has not printed over SDI yet, or \
                                 a WCH-LinkE's SDI print forwarding is on and takes the frames to \
                                 its CDC port (`ch32rv monitor sdi off` turns it off)",
                                SDI_QUIET_AFTER.as_secs()
                            ),
                        )
                    });
                }
                Ok(r.received)
            }
            // RAM access needs the hart halted (rtt_poll halts for the exchange).
            DmiSource::Rtt(ch) => rtt_poll(session, *ch, input),
        }
    }
}

/// Drain up[0] (acknowledging by moving its read offset) and push host input into down[0].
fn rtt_exchange(
    t: &mut impl RttTarget,
    ch: RttChannels,
    input: &mut Vec<u8>,
) -> Result<Vec<u8>, DmiError> {
    let raw = t.read(ch.up, RTT_DESC_LEN)?;
    let Some(up) = RingDesc::parse(&raw) else {
        // Not ready or garbage: let the target run and retry next poll.
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    if up.wr != up.rd {
        if up.wr > up.rd {
            out = t.read(up.buffer + up.rd, up.wr - up.rd)?;
        } else {
            // Wrapped: [rd, size) then [0, wr).
            out = t.read(up.buffer + up.rd, up.size - up.rd)?;
            if up.wr > 0 {
                out.extend(t.read(up.buffer, up.wr)?);
            }
        }
        // Tell the target we drained: up[0].read_off = write_off.
        t.write(ch.up + RTT_DESC_READ_OFF, &up.wr.to_le_bytes())?;
    }
    if let Some(down_addr) = ch.down
        && !input.is_empty()
    {
        let raw = t.read(down_addr, RTT_DESC_LEN)?;
        if let Some(down) = RingDesc::parse(&raw) {
            // A ring spends one slot telling full from empty.
            let room = (down.size - 1 - down.used()) as usize;
            let n = input.len().min(room);
            if n > 0 {
                let first = n.min((down.size - down.wr) as usize);
                t.write(down.buffer + down.wr, &input[..first])?;
                if n > first {
                    t.write(down.buffer, &input[first..n])?;
                }
                // Publish the offset only after the bytes are in place (the target reads it).
                t.write(
                    down_addr + RTT_DESC_WRITE_OFF,
                    &((down.wr + n as u32) % down.size).to_le_bytes(),
                )?;
                input.drain(..n);
            }
        }
    }
    Ok(out)
}

/// Hand the source's notices to the sink. Called from every streaming loop (`monitor` / `run`).
pub(crate) fn report_notices(src: &mut DmiSource, sink: &mut Sink) {
    sink.warn_all(src.take_notices());
}

/// Exit code class for a DMI failure while streaming (docs/cli.ja.md §3.6: 40 either way, the
/// JSON `kind` tells a true timeout from a failed transfer).
pub(crate) fn dmi_error_kind(e: &DmiError) -> ErrorKind {
    match e {
        DmiError::Timeout => ErrorKind::TransportTimeout,
        _ => ErrorKind::TransferFailed,
    }
}

// ---- output sink ----

/// en: Where the target's output goes. Human mode: raw bytes straight to stdout. `--json`: one
/// `output` NDJSON event per chunk on stderr, split on UTF-8 character boundaries so a
/// multi-byte character straddling two 7-byte dmdata frames is not mangled.
/// ja: target 出力の行き先。human は生 byte を stdout へ。`--json` は stderr へ `output` event
/// (UTF-8 文字境界で分割。dmdata の 7 byte frame をまたぐ多バイト文字を壊さない)。
pub(crate) enum Sink {
    Raw,
    Json {
        source: &'static str,
        pending: Vec<u8>,
    },
}

impl Sink {
    pub(crate) fn new(cli: &Cli, source: &'static str) -> Self {
        if cli.json {
            Sink::Json {
                source,
                pending: Vec::new(),
            }
        } else {
            Sink::Raw
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match self {
            Sink::Raw => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            Sink::Json { source, pending } => {
                pending.extend_from_slice(bytes);
                let text = take_text(pending);
                emit_output(source, text);
            }
        }
    }

    /// en: Tell the user something about the stream itself (not target output): human mode gets
    /// the same `warning[code]: msg` line the rest of the CLI uses, `--json` a `warn` event on
    /// stderr, where the runtime output already goes.
    /// ja: stream 自体についての通知(target 出力ではない)。human は CLI 共通の
    /// `warning[code]: msg`、`--json` は stderr の `warn` event。
    pub(crate) fn warn(&mut self, code: &str, msg: &str) {
        match self {
            Sink::Raw => eprintln!("warning[{code}]: {msg}"),
            Sink::Json { .. } => {
                let ev = Event::Warn {
                    code: code.to_owned(),
                    msg: msg.to_owned(),
                };
                if let Ok(line) = serde_json::to_string(&ev) {
                    let mut err = std::io::stderr().lock();
                    let _ = writeln!(err, "{line}");
                }
            }
        }
    }

    pub(crate) fn warn_all(&mut self, notices: Vec<(&'static str, String)>) {
        for (code, msg) in notices {
            self.warn(code, &msg);
        }
    }

    /// Flush an incomplete trailing sequence (lossily) when the stream ends.
    pub(crate) fn finish(&mut self) {
        if let Sink::Json { source, pending } = self
            && !pending.is_empty()
        {
            let text = String::from_utf8_lossy(pending).into_owned();
            pending.clear();
            emit_output(source, text);
        }
    }
}

fn emit_output(source: &str, data: String) {
    if data.is_empty() {
        return;
    }
    let ev = Event::Output {
        source: source.to_owned(),
        data,
    };
    if let Ok(line) = serde_json::to_string(&ev) {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{line}");
    }
}

/// Take the longest run of complete UTF-8 characters off the front of `buf`, replacing invalid
/// sequences with U+FFFD. An incomplete multi-byte sequence at the end (at most 3 bytes) stays in
/// `buf` for the next chunk to complete.
fn take_text(buf: &mut Vec<u8>) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    loop {
        match std::str::from_utf8(&buf[i..]) {
            Ok(s) => {
                out.push_str(s);
                i = buf.len();
                break;
            }
            Err(e) => {
                let ok = e.valid_up_to();
                out.push_str(&String::from_utf8_lossy(&buf[i..i + ok]));
                i += ok;
                match e.error_len() {
                    Some(bad) => {
                        out.push('\u{FFFD}');
                        i += bad;
                    }
                    // Incomplete sequence at the end: keep it for the next chunk.
                    None => break,
                }
            }
        }
    }
    buf.drain(..i);
    out
}

// ---- host input ----

/// en: Read `r` (stdin, a socket) on its own thread and hand chunks to the returned channel;
/// ends quietly at EOF or error. The main loop pulls from it between polls so a blocking read
/// never stalls the target exchange.
/// ja: `r`(stdin / socket)を別 thread で読み、chunk を channel に渡す。EOF/エラーで静かに終わる。
pub(crate) fn spawn_reader(mut r: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    rx
}

/// Move everything the reader has produced so far into `into` (non-blocking).
pub(crate) fn drain_input(rx: &Receiver<Vec<u8>>, into: &mut Vec<u8>) {
    while let Ok(chunk) = rx.try_recv() {
        into.extend_from_slice(&chunk);
    }
}

/// en: Stream `src` to `sink` and `input` to the target until `deadline` (None = until Ctrl-C).
/// The caller has resumed the core. Errors are DMI failures the caller turns into an exit code.
/// ja: `deadline` まで(None なら Ctrl-C まで)`src`→`sink`、`input`→target を流す。
pub(crate) fn stream(
    session: &mut Session,
    src: &mut DmiSource,
    sink: &mut Sink,
    input: &Receiver<Vec<u8>>,
    deadline: Option<Instant>,
) -> Result<(), DmiError> {
    let mut pending = Vec::new();
    loop {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            if let DmiSource::Dmseq(st) = src {
                sink.warn_all(st.losses.take(true));
            }
            return Ok(());
        }
        drain_input(input, &mut pending);
        let out = src.poll(session, &mut pending)?;
        report_notices(src, sink);
        if out.is_empty() {
            std::thread::sleep(src.idle());
        } else {
            sink.write(&out);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A target that is plain memory at 0x2000_0000, for the RTT engine.
    struct MemTarget {
        ram: Vec<u8>,
        halted: bool,
        halts: usize,
    }

    impl RttTarget for MemTarget {
        fn is_halted(&mut self) -> Result<bool, DmiError> {
            Ok(self.halted)
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            self.halted = true;
            self.halts += 1;
            Ok(())
        }
        fn resume(&mut self) -> Result<(), DmiError> {
            self.halted = false;
            Ok(())
        }
        fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
            assert!(self.halted, "RAM read on a running hart");
            let a = (addr - RTT_RAM_BASE) as usize;
            Ok(self.ram[a..a + len as usize].to_vec())
        }
        fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), DmiError> {
            assert!(self.halted, "RAM write on a running hart");
            let a = (addr - RTT_RAM_BASE) as usize;
            self.ram[a..a + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    /// A control block at 0x100 (1 up, 1 down), up ring at 0x200 (size 64), down at 0x300 (16).
    fn rtt_ram() -> Vec<u8> {
        let mut ram = vec![0u8; 0x400];
        let put = |ram: &mut Vec<u8>, at: usize, v: u32| {
            ram[at..at + 4].copy_from_slice(&v.to_le_bytes())
        };
        ram[0x100..0x10a].copy_from_slice(b"SEGGER RTT");
        put(&mut ram, 0x110, 1); // max_up
        put(&mut ram, 0x114, 1); // max_down
        // up[0] at 0x118: name, buffer, size, wr, rd, flags
        put(&mut ram, 0x118 + 4, RTT_RAM_BASE + 0x200);
        put(&mut ram, 0x118 + 8, 64);
        // down[0] at 0x130
        put(&mut ram, 0x130 + 4, RTT_RAM_BASE + 0x300);
        put(&mut ram, 0x130 + 8, 16);
        ram
    }

    /// en: Losses are told once a second at most, all of them by the end; a discard before the
    /// first output is not one. ja: 失った分は 1 秒に 1 回まで、最後には全部伝える。
    #[test]
    fn losses_are_told_together_and_none_is_left_out() {
        let mut l = Losses::default();
        l.discarded();
        assert!(l.take(true).is_empty());
        l.heard();
        l.discarded();
        l.lost(1200);
        let said = l.take(false);
        assert_eq!(said.len(), 2);
        assert_eq!(said[0].0, OUTPUT_LOST);
        assert!(said[0].1.starts_with("1200 byte(s)"));
        assert_eq!(said[1].0, OUTPUT_DISCARDED);
        l.lost(3);
        l.lost(4);
        assert!(l.take(false).is_empty());
        assert!(l.take(true)[0].1.starts_with("7 byte(s)"));
        assert!(l.take(true).is_empty());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn rtt_runs_on_any_rtt_target() {
        let mut t = MemTarget {
            ram: rtt_ram(),
            halted: false,
            halts: 0,
        };
        let mut w = Vec::new();
        let ch = rtt_find(
            &mut t,
            RttWindow {
                base: RTT_RAM_BASE,
                len: 0x400,
            },
            &mut w,
        )
        .map_err(|e| e.to_string())
        .unwrap();
        assert!(t.halted, "the scan leaves the hart halted for the caller");
        t.resume().unwrap();
        // The target prints "hi\n": 3 bytes into up[0], write offset 3.
        t.ram[0x200..0x203].copy_from_slice(b"hi\n");
        t.ram[0x118 + 12..0x118 + 16].copy_from_slice(&3u32.to_le_bytes());
        let mut input = b"ab".to_vec();
        let out = rtt_poll(&mut t, ch, &mut input).unwrap();
        assert_eq!(out, b"hi\n");
        assert!(!t.halted, "a poll resumes a hart it halted");
        // The read offset follows the write offset; the input sits in down[0].
        assert_eq!(le32(&t.ram, 0x118 + 16), 3);
        assert!(input.is_empty());
        assert_eq!(&t.ram[0x300..0x302], b"ab");
        assert_eq!(le32(&t.ram, 0x130 + 12), 2);
        // Nothing new: nothing out.
        assert!(rtt_poll(&mut t, ch, &mut Vec::new()).unwrap().is_empty());
    }

    /// en: A target whose RAM reads are slow (a WCH-Link CH549), with the control block put in RAM
    /// after `appears` reads. ja: 読むのが遅い target。`appears` 回読んだ後に control block が現れる。
    struct SlowTarget {
        ram: Vec<u8>,
        per_read: Duration,
        appears: usize,
        block: (usize, Vec<u8>),
        reads: Vec<u32>,
    }

    impl RttTarget for SlowTarget {
        fn is_halted(&mut self) -> Result<bool, DmiError> {
            Ok(false)
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, DmiError> {
            std::thread::sleep(self.per_read);
            if self.reads.len() == self.appears {
                let (at, b) = &self.block;
                self.ram[*at..*at + b.len()].copy_from_slice(b);
            }
            self.reads.push(addr - RTT_RAM_BASE);
            let a = (addr - RTT_RAM_BASE) as usize;
            Ok(self.ram[a..a + len as usize].to_vec())
        }
        fn write(&mut self, _: u32, _: &[u8]) -> Result<(), DmiError> {
            Ok(())
        }
    }

    /// 32 steps of 20 ms, against a `wait` of 100 ms: some 5 of them are read before it.
    fn slow_scan(appears: usize, at: usize) -> (Result<RttChannels, OpenError>, Vec<u32>) {
        let mut t = SlowTarget {
            ram: vec![0; 0x2000],
            per_read: Duration::from_millis(20),
            appears,
            block: (at, rtt_ram()[0x100..0x148].to_vec()),
            reads: Vec::new(),
        };
        let window = RttWindow {
            base: RTT_RAM_BASE,
            len: 0x2000,
        };
        let wait = Duration::from_millis(100);
        let r = rtt_find_within(&mut t, window, &mut Vec::new(), 10, wait);
        (r, t.reads)
    }

    #[test]
    fn a_scan_that_outlasts_the_wait_is_repeated_only_where_it_was_early() {
        let (r, reads) = slow_scan(usize::MAX, 0);
        assert!(matches!(
            r,
            Err(OpenError::NoControlBlock { window }) if window.len == 0x2000
        ));
        // The whole window once, then only its start; never a third time.
        assert_eq!(reads.iter().filter(|a| **a == 0).count(), 2, "{reads:?}");
        assert_eq!(reads.iter().filter(|a| **a == 0x1f00).count(), 1);
        assert!((33..=39).contains(&reads.len()), "{}", reads.len());
    }

    #[test]
    fn a_block_published_behind_a_slow_scan_is_found_by_the_second_look() {
        // At 0x20, put there once the scan is past it.
        let (r, reads) = slow_scan(2, 0x20);
        assert!(r.is_ok_and(|ch| ch.up == RTT_RAM_BASE + 0x20 + RTT_HEADER_LEN));
        assert_eq!(reads.len(), 33);
    }

    /// A target whose memory cannot be read at all (a CH32H417 V5F build through core 0).
    struct NoMemTarget;

    impl RttTarget for NoMemTarget {
        fn is_halted(&mut self) -> Result<bool, DmiError> {
            Ok(true)
        }
        fn halt(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), DmiError> {
            Ok(())
        }
        fn read(&mut self, _: u32, _: u32) -> Result<Vec<u8>, DmiError> {
            Err(DmiError::OperationFailed("cmderr 3".to_owned()))
        }
        fn write(&mut self, _: u32, _: &[u8]) -> Result<(), DmiError> {
            Ok(())
        }
    }

    #[test]
    fn rtt_scan_with_no_ram_read_is_the_read_error() {
        let window = RttWindow {
            base: RTT_RAM_BASE,
            len: 0x400,
        };
        let r = rtt_find(&mut NoMemTarget, window, &mut Vec::new());
        assert!(
            matches!(&r, Err(OpenError::Dmi(e)) if e.to_string().contains("cmderr 3")),
            "expected the read error"
        );
    }

    use super::*;

    /// Build a RAM snapshot with a control block at `at` (`max_up`/`max_down` channels) whose
    /// up[0] descriptor is valid and whose down[0], if any, sits after all the up descriptors.
    fn snapshot(at: usize, max_up: u32, max_down: u32, up0: RingDesc) -> Vec<u8> {
        let descs = (max_up + max_down) as usize;
        let mut ram = vec![0u8; at + 24 + 24 * descs + 8];
        ram[at..at + RTT_MAGIC.len()].copy_from_slice(RTT_MAGIC);
        ram[at + 16..at + 20].copy_from_slice(&max_up.to_le_bytes());
        ram[at + 20..at + 24].copy_from_slice(&max_down.to_le_bytes());
        let d = at + 24;
        ram[d + 4..d + 8].copy_from_slice(&up0.buffer.to_le_bytes());
        ram[d + 8..d + 12].copy_from_slice(&up0.size.to_le_bytes());
        ram[d + 12..d + 16].copy_from_slice(&up0.wr.to_le_bytes());
        ram[d + 16..d + 20].copy_from_slice(&up0.rd.to_le_bytes());
        ram
    }

    fn valid_up0() -> RingDesc {
        RingDesc {
            buffer: RTT_RAM_BASE + 0x100,
            size: 256,
            wr: 10,
            rd: 0,
        }
    }

    #[test]
    fn finds_valid_control_block_with_counts() {
        let ram = snapshot(64, 1, 1, valid_up0());
        assert_eq!(
            find_control_block(&ram),
            Some(RttHeader {
                offset: 64,
                max_up: 1,
                max_down: 1
            })
        );
    }

    #[test]
    fn an_h417_is_scanned_in_its_shared_sram() {
        // CH32H417QEU6 on the bench: chip id 0x4170053d.
        let w = rtt_window(Some(0x4170_053d));
        assert_eq!((w.base, w.len), (H417_RAM_BASE, 128 * 1024));
        // A V203 keeps the 0x20000000 window.
        assert_eq!(rtt_window(Some(0x2031_0500)).base, RTT_RAM_BASE);
        // CH32V203C8 (20 KiB); an unknown part gets the default.
        assert_eq!(rtt_window(Some(0x2031_0500)).len, 20 * 1024);
        assert_eq!(rtt_window(None).len, RTT_DEFAULT_SCAN);
    }

    #[test]
    fn down_descriptor_follows_all_up_descriptors() {
        // With 2 up channels, down[0] is the third descriptor after the header.
        let h = RttHeader {
            offset: 0,
            max_up: 2,
            max_down: 1,
        };
        let base = RTT_RAM_BASE + h.offset as u32;
        let up = base + RTT_HEADER_LEN;
        let down = up + RTT_DESC_LEN * h.max_up;
        assert_eq!(down, RTT_RAM_BASE + 24 + 48);
    }

    #[test]
    fn rejects_bogus_channel_counts() {
        // max_up = 0 (no up channel to stream) and an absurd count are both garbage.
        assert_eq!(find_control_block(&snapshot(0, 0, 1, valid_up0())), None);
        assert_eq!(find_control_block(&snapshot(0, 1000, 1, valid_up0())), None);
    }

    #[test]
    fn skips_magic_with_bogus_descriptor() {
        // A stray "SEGGER RTT" in buffer contents: the descriptor after it is garbage (size huge),
        // so it must not be mistaken for a real block.
        let bogus = RingDesc {
            buffer: 0,
            size: 0xFFFF_FFFF,
            wr: 0,
            rd: 0,
        };
        assert_eq!(find_control_block(&snapshot(64, 1, 1, bogus)), None);
        assert_eq!(find_control_block(&[0u8; 64]), None);
    }

    #[test]
    fn ring_used_handles_wrap() {
        let d = RingDesc {
            buffer: RTT_RAM_BASE,
            size: 16,
            wr: 2,
            rd: 14,
        };
        assert_eq!(d.used(), 4);
        assert_eq!(RingDesc { wr: 9, rd: 3, ..d }.used(), 6);
    }

    #[test]
    fn take_text_keeps_incomplete_tail_across_chunks() {
        // "こ" is e3 81 93; a 7-byte dmdata frame can end after e3 81.
        let mut buf = b"ab\xe3\x81".to_vec();
        assert_eq!(take_text(&mut buf), "ab");
        assert_eq!(buf, b"\xe3\x81");
        buf.extend_from_slice(b"\x93!");
        assert_eq!(take_text(&mut buf), "こ!");
        assert!(buf.is_empty());
    }

    #[test]
    fn take_text_replaces_invalid_bytes() {
        let mut buf = b"x\xffy".to_vec();
        assert_eq!(take_text(&mut buf), "x\u{FFFD}y");
        assert!(buf.is_empty());
    }

    #[test]
    fn le32_reads_little_endian() {
        assert_eq!(le32(&[0x78, 0x56, 0x34, 0x12], 0), 0x1234_5678);
    }
}
