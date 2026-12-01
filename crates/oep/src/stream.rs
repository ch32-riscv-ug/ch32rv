//! en: Position streams (oep-if-common §1): `oep.target.console` (a stream per connection and
//! mechanism) and `oep.fixture.uart` (the fixture's UART). Reading never consumes, so a reader
//! keeps its own position; bytes evicted before they were read show up as a gap.
//! ja: 位置付きのストリーム。`oep.target.console`(接続と mechanism ごと)と `oep.fixture.uart`。
//! 読んでも消えないので、読み手が自分の位置を持つ。読む前に追い出された分は gap になる。

use crate::registry::{fixture_uart, target_console as console};
use crate::session::{OepError, Probe, check};

/// Where a read starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum From {
    Position(u64),
    Oldest,
    Now,
    /// The last mark of this kind (0 = any).
    LastMark(u8),
}

/// en: A console mechanism (oep-if-console §1). Mechanisms are a named list (core §7.7): on the
/// wire a mechanism is its place (from 1) in the list the console fn declares in describe
/// (`mechanism`, one text TLV each), so the code is looked up per probe.
/// ja: console の mechanism。名前の一覧で、線上では describe が並べた中の位置(1 から)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    Sdi,
    Dmdata,
    Dmseq,
}

impl Mechanism {
    /// The mechanism of a standard name, if ch32rv knows it.
    pub fn from_name(name: &str) -> Option<Self> {
        use console::names::mechanism as m;
        match name {
            n if n == m::SDI => Some(Mechanism::Sdi),
            n if n == m::DMDATA => Some(Mechanism::Dmdata),
            n if n == m::DMSEQ => Some(Mechanism::Dmseq),
            _ => None,
        }
    }

    /// Its standard name (also how `--source` spells it).
    pub fn name(self) -> &'static str {
        use console::names::mechanism as m;
        match self {
            Mechanism::Sdi => m::SDI,
            Mechanism::Dmdata => m::DMDATA,
            Mechanism::Dmseq => m::DMSEQ,
        }
    }

    /// Its wire value on this probe: the place (from 1) of its name in the console fn's
    /// describe `mechanism` list; an error when the probe does not offer it.
    fn place(self, p: &mut Probe, func: u16) -> Result<u8, OepError> {
        let names: Vec<Vec<u8>> = p
            .describe(func)?
            .into_iter()
            .filter(|t| t.tag == console::tlvs::describe::MECHANISM)
            .map(|t| t.value)
            .collect();
        names
            .iter()
            .position(|n| n.as_slice() == self.name().as_bytes())
            .and_then(|i| u8::try_from(i + 1).ok())
            .ok_or_else(|| {
                OepError::Malformed(format!(
                    "the probe's console does not offer {}",
                    self.name()
                ))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Console { func: u16, stream: u32 },
    Uart { func: u16 },
}

/// What one read brought.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chunk {
    pub data: Vec<u8>,
    /// Bytes lost before this chunk (evicted before they were read).
    pub gap: u64,
    /// More is buffered than one read carried.
    pub more: bool,
    /// en: Offsets in `data` before which the target discarded output (a console's lost mark with
    /// detail target_discard, dmseq's D, oep-if-console §2): the output breaks there. Only a
    /// console whose probe offers marks reports them.
    /// ja: target が出力を捨てた位置(data 内の offset。その byte の前で途切れている)。
    pub breaks: Vec<usize>,
}

/// en: One mark (oep-if-common §1.3): serial(u32) position(u64) kind(u8) time_ns(u64) detail(u8).
/// ja: マーク 1 つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub serial: u32,
    pub position: u64,
    pub kind: u8,
    pub time_ns: u64,
    pub detail: u8,
}

/// en: Where a console reader is in the marks: the next serial to ask for (None: from the oldest
/// kept) and the break positions read ahead of the bytes.
/// ja: marks の読み位置(次に求める serial)と、まだ本文が届いていない切れ目の位置。
#[derive(Debug, Clone, Default)]
struct MarkCursor {
    next: Option<u32>,
    ahead: Vec<u64>,
}

/// A stream with the reader's position.
#[derive(Debug, Clone)]
pub struct PosStream {
    kind: Kind,
    pub pos: u64,
    /// The console's marks cursor (None: not read yet / the probe offers no marks).
    marks: Option<MarkCursor>,
    /// Whether the probe offers marks on this console (asked once).
    has_marks: Option<bool>,
}

impl PosStream {
    /// en: `oep.target.console` open on `connection`: a new stream (one per connection; a second
    /// open on it is refused, oep-if-console §2). conn(u32) mech(u8) -> stream(u32). A probe has
    /// one console taking every wire's connections (oep-spec 4a75ae1, common §2), but
    /// oep-probe-arduino 0.0.38 has one per wire on ESP32-P4 / P4X (console/0 rvswd, console/1
    /// swio), so one that answers `unavailable` is passed over for the next.
    /// ja: console を開く(接続ごとに 1 つ。2 つ目は断られる)。console は probe に 1 つ(oep-spec
    /// 4a75ae1)だが、0.0.38 の ESP32-P4 / P4X は wire ごとに持つので、unavailable を返すものは
    /// 飛ばして次を試す。
    pub fn open_console(p: &mut Probe, connection: u32, mech: Mechanism) -> Result<Self, OepError> {
        let mut funcs: Vec<(u16, u16)> = p
            .list(console::NAME)?
            .into_iter()
            .filter(|i| i.name == console::NAME)
            .map(|i| (i.instance, i.func))
            .collect();
        funcs.sort_unstable();
        if funcs.is_empty() {
            funcs.push((0, p.interface(console::NAME)?.func));
        }
        let mut last = None;
        for (_, func) in funcs {
            match Self::open_console_on(p, func, connection, mech) {
                Err(OepError::Rejected { reason, payload })
                    if reason == crate::registry::reject_reasons::UNAVAILABLE =>
                {
                    last = Some(OepError::Rejected { reason, payload });
                }
                other => return other,
            }
        }
        Err(last.unwrap_or_else(|| OepError::NoInterface(console::NAME.into())))
    }

    fn open_console_on(
        p: &mut Probe,
        func: u16,
        connection: u32,
        mech: Mechanism,
    ) -> Result<Self, OepError> {
        let mut pl = connection.to_le_bytes().to_vec();
        pl.push(mech.place(p, func)?);
        let a = check(p.call(func, console::op::OPEN, pl)?)?;
        if a.len() < 4 {
            return Err(OepError::Malformed("console open answer too short".into()));
        }
        Ok(PosStream {
            kind: Kind::Console {
                func,
                stream: u32::from_le_bytes([a[0], a[1], a[2], a[3]]),
            },
            pos: 0,
            marks: None,
            has_marks: None,
        })
    }

    /// en: Whether this console stream is still open, by `streams` (lock-free, required,
    /// oep-if-console §1: only live streams are listed): `Some(false)` when it is no longer
    /// listed, `None` for a stream that is not a console's.
    /// ja: console のストリームがまだ開いているか(streams は生きているものだけを並べる)。
    pub fn is_open(&self, p: &mut Probe) -> Result<Option<bool>, OepError> {
        let Kind::Console { func, stream } = self.kind else {
            return Ok(None);
        };
        // first(u16) (oep-if-console §1, oep-spec 0098b56).
        let mut first: u16 = 0;
        for _ in 0..16 {
            let a = check(p.link().call(crate::link::Call {
                func,
                op: console::op::STREAMS,
                session: None,
                payload: first.to_le_bytes().to_vec(),
            })?)?;
            let (Some(&more), Some(&count)) = (a.first(), a.get(1)) else {
                return Err(OepError::Malformed("streams answer too short".into()));
            };
            // count x (stream(u32) connection(u32) mechanism(u8)): 9 bytes, live streams only.
            for k in 0..usize::from(count) {
                let Some(e) = a.get(2 + 9 * k..2 + 9 * (k + 1)) else {
                    break;
                };
                if u32::from_le_bytes([e[0], e[1], e[2], e[3]]) == stream {
                    return Ok(Some(true));
                }
            }
            first = first.saturating_add(u16::from(count));
            if more == 0 || count == 0 {
                break;
            }
        }
        Ok(Some(false))
    }

    /// en: Open the console again on `connection` (after a lost line was attached again). A new
    /// open is always a new stream number with a fresh buffer and no marks (numbers are never
    /// reused within a boot, core §9), so the reader starts at its oldest byte.
    /// ja: console を開き直す。番号は必ず新しく、バッファも mark も引き継がないので、最も古い所から読む。
    pub fn reopen_console(
        &mut self,
        p: &mut Probe,
        connection: u32,
        mech: Mechanism,
    ) -> Result<(), OepError> {
        let fresh = Self::open_console(p, connection, mech)?;
        self.kind = fresh.kind;
        self.marks = None;
        self.has_marks = None;
        self.pos = self.read(p, From::Oldest, 0)?.0;
        Ok(())
    }

    /// en: The fixture's UART, set to `baud`; returns the real baud. A probe may offer several
    /// `oep.fixture.uart`, and only one with pins planned takes a configure (the others answer
    /// unavailable), so each is tried in order and the first that takes it is used.
    /// ja: fixture の UART を `baud` にして開く。`oep.fixture.uart` が複数あり、configure を受けるのは
    /// ピンの plan のあるものだけ(ほかは unavailable)なので、順に試して最初に受けたものを使う。
    pub fn open_uart(
        p: &mut Probe,
        baud: u32,
        pins: Option<(u16, Option<u16>)>,
    ) -> Result<(Self, u32), OepError> {
        let uarts: Vec<u16> = p
            .list(fixture_uart::NAME)?
            .into_iter()
            .filter(|i| i.name == fixture_uart::NAME)
            .map(|i| i.func)
            .collect();
        if uarts.is_empty() {
            return Err(OepError::NoInterface(fixture_uart::NAME.to_owned()));
        }
        let plan = p
            .interface(crate::registry::probe_plan::NAME)
            .ok()
            .map(|i| i.func);
        let mut last = None;
        for func in uarts {
            // en: The UART takes data once the session plans its pins: an RX (role 1) and, where
            // the target's RX is wired, a TX (role 2) on another channel (oep-if-fixture §2: a
            // plan without TX receives only, a write is then unavailable; oep-if-plan §2.1). The
            // channels are the host's to know (the port's `rx` / `tx` labels).
            // ja: UART はピンを plan してはじめて動く。RX と(配線があれば)TX。TX の無い plan は受信だけ。
            if let (Some((rx, tx)), Some(plan)) = (pins, plan) {
                use crate::registry::{fixture_uart::enums::role, probe_plan};
                let mut pl = Vec::new();
                for (r, ch) in std::iter::once((role::RX, rx)).chain(tx.map(|t| (role::TX, t))) {
                    let mut v = func.to_le_bytes().to_vec();
                    v.push(r);
                    v.extend_from_slice(&ch.to_le_bytes());
                    crate::codec::put_tlv(
                        &mut pl,
                        probe_plan::tlvs::plan_apply::ROLE_ASSIGNMENT,
                        false,
                        &v,
                    );
                }
                if let Err(e) = check(p.call(plan, probe_plan::op::PLAN_APPLY, pl)?) {
                    last = Some(e);
                    continue;
                }
            }
            let s = PosStream {
                kind: Kind::Uart { func },
                pos: 0,
                marks: None,
                has_marks: Some(false),
            };
            match s.configure_baud(p, baud) {
                Ok(real) => return Ok((s, real)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| OepError::NoInterface(fixture_uart::NAME.to_owned())))
    }

    /// `oep.fixture.uart` configure (the UART's speed is set only here, never by a line coding).
    pub fn configure_baud(&self, p: &mut Probe, baud: u32) -> Result<u32, OepError> {
        let Kind::Uart { func } = self.kind else {
            return Ok(baud);
        };
        let a = check(p.call(
            func,
            fixture_uart::op::CONFIGURE,
            baud.to_le_bytes().to_vec(),
        )?)?;
        Ok(a.get(..4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .unwrap_or(baud))
    }

    fn head(&self) -> (u16, Vec<u8>) {
        match self.kind {
            Kind::Console { func, stream } => (func, stream.to_le_bytes().to_vec()),
            Kind::Uart { func } => (func, Vec::new()),
        }
    }

    fn read_op(&self) -> u8 {
        match self.kind {
            Kind::Console { .. } => console::op::READ,
            Kind::Uart { .. } => fixture_uart::op::READ,
        }
    }

    /// One read from `from`, at most `max` bytes. Lock-free (sent without the session).
    pub fn read(&self, p: &mut Probe, from: From, max: u16) -> Result<(u64, Chunk), OepError> {
        use crate::registry::common::enum_::read_from as f;
        let (func, mut pl) = self.head();
        let (code, arg) = match from {
            From::Position(x) => (f::POSITION, x),
            From::Oldest => (f::OLDEST, 0),
            From::Now => (f::NOW, 0),
            From::LastMark(k) => (f::LAST_MARK, u64::from(k)),
        };
        pl.push(code);
        pl.extend_from_slice(&arg.to_le_bytes());
        pl.extend_from_slice(&max.to_le_bytes());
        let a = check(p.call(func, self.read_op(), pl)?)?;
        // start(u64), flags(u8), len(u16), data, [TLV] (oep-if-common §1.2)
        let len = a
            .get(9..11)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])));
        let (Some(len), Some(_)) = (len, a.get(..11)) else {
            return Err(OepError::Malformed("stream read answer too short".into()));
        };
        let Some(data) = a.get(11..11 + len) else {
            return Err(OepError::Malformed(
                "stream read answer shorter than its len".into(),
            ));
        };
        let start = u64::from_le_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
        Ok((
            start,
            Chunk {
                data: data.to_vec(),
                gap: 0,
                more: a[8] & crate::registry::common::enum_::read_flags::MORE != 0,
                breaks: Vec::new(),
            },
        ))
    }

    /// en: Place the reader at the last reset mark (so a monitor opened right after a flash starts
    /// with the target's first line), or at "now" when there is none. Only a console has reset
    /// marks (kind 0x40, oep-if-console), and only when the probe offers marks (an optional op):
    /// without them, and on a fixture UART, the reader starts now. `read(from 3)` answers "now"
    /// when no mark of the kind exists (oep-if-common §1.2).
    /// ja: 最後の reset の mark に置く。mark は console だけで、marks を持つ probe だけ。無ければ「今」。
    pub fn start_at_last_reset(&mut self, p: &mut Probe) -> Result<(), OepError> {
        let from = match self.kind {
            Kind::Console { func, .. } if p.offers(func, console::op::MARKS)? => {
                From::LastMark(console::enums::mark_kind::RESET)
            }
            _ => From::Now,
        };
        self.pos = self.read(p, from, 0)?.0;
        Ok(())
    }

    /// Read what has come since the position (at most `max`), advancing it.
    pub fn poll(&mut self, p: &mut Probe, max: u16) -> Result<Chunk, OepError> {
        // A read changes nothing: one whose answer was lost on the way (a broker answers
        // result_lost then) is simply asked again on the next poll. A closed stream answers
        // no_resource (oep-if-console §1): the caller learns it from the error.
        let (start, mut c) = match self.read(p, From::Position(self.pos), max) {
            Err(OepError::Rejected { reason, .. })
                if reason == crate::registry::reject_reasons::RESULT_LOST =>
            {
                return Ok(Chunk::default());
            }
            r => r?,
        };
        c.gap = start.saturating_sub(self.pos);
        self.pos = start + c.data.len() as u64;
        if !c.data.is_empty() {
            c.breaks = self.discard_breaks(p, start, self.pos)?;
        }
        Ok(c)
    }

    /// en: The marks from `from_serial` (one answer; `more` says whether more follow). Lock-free.
    /// ja: from_serial からの marks(1 回の答え)。
    pub fn marks(&self, p: &mut Probe, from_serial: u32) -> Result<(bool, Vec<Mark>), OepError> {
        let (func, mut pl) = self.head();
        pl.extend_from_slice(&from_serial.to_le_bytes());
        let a = check(p.call(func, console::op::MARKS, pl)?)?;
        parse_marks(&a)
    }

    /// en: Where in `start..end` (the bytes just read) the target discarded output: a console's
    /// lost marks with detail target_discard, whose position is that of the first byte after the
    /// discard (oep-if-console §2). Marks are read only when bytes came (a discard is marked just
    /// before the bytes that follow it); one ahead of the bytes is kept for the next read, one
    /// behind them (evicted bytes, or before the reader started) is dropped.
    /// ja: 読んだ範囲の中で target が出力を捨てた位置。本文が来たときだけ marks を読み、先の印は
    /// 次まで取っておき、後ろの印は捨てる。
    fn discard_breaks(
        &mut self,
        p: &mut Probe,
        start: u64,
        end: u64,
    ) -> Result<Vec<usize>, OepError> {
        use crate::registry::common::enum_::mark_kind;
        use console::enums::mark_detail_lost::TARGET_DISCARD;
        let Kind::Console { func, .. } = self.kind else {
            return Ok(Vec::new());
        };
        let has = match self.has_marks {
            Some(h) => h,
            None => {
                let h = p.offers(func, console::op::MARKS)?;
                self.has_marks = Some(h);
                h
            }
        };
        if !has {
            return Ok(Vec::new());
        }
        let mut cur = self.marks.take().unwrap_or_default();
        for _ in 0..64 {
            let (more, got) = match self.marks(p, cur.next.unwrap_or(0)) {
                Ok(x) => x,
                Err(e) => {
                    self.marks = Some(cur);
                    return Err(e);
                }
            };
            for m in &got {
                if m.kind == mark_kind::LOST && m.detail == TARGET_DISCARD {
                    cur.ahead.push(m.position);
                }
            }
            if let Some(last) = got.last() {
                cur.next = Some(last.serial.wrapping_add(1));
            } else if cur.next.is_none() {
                // No mark kept yet: the first one the probe adds is asked for from the oldest.
                break;
            }
            if !more {
                break;
            }
        }
        let mut breaks: Vec<usize> = cur
            .ahead
            .iter()
            .filter(|&&x| x >= start && x < end)
            .map(|&x| (x - start) as usize)
            .collect();
        breaks.sort_unstable();
        breaks.dedup();
        cur.ahead.retain(|&x| x >= end);
        self.marks = Some(cur);
        Ok(breaks)
    }

    /// en: Send `data` to the target; returns how many bytes were taken (the rest is sent again
    /// later). `write` is optional (oep-if-console §1, oep-if-fixture §2): a probe that does not
    /// offer it takes no input - an error the caller reports. At most what fits max_frame
    /// (header 10, stream 4, count 2) goes in one request.
    /// ja: 入力を送る。write は任意の op で、無ければ入力を受けない(エラー)。max_frame に入る分だけ。
    /// en: Close a console stream (oep-if-console: `close`): the probe stops answering the
    /// target's mailbox at once, so a target learns without delay that nobody reads. A fixture
    /// UART has no close; nothing is sent for it.
    /// ja: console のストリームを閉じる。probe はすぐ郵便受けに答えるのをやめるので、target は
    /// 読み手が居なくなったことを待たずに知る。fixture UART には close が無いので何もしない。
    pub fn close(&self, p: &mut Probe) -> Result<(), OepError> {
        let Kind::Console { func, stream } = self.kind else {
            return Ok(());
        };
        check(p.call(func, console::op::CLOSE, stream.to_le_bytes().to_vec())?).map(|_| ())
    }

    pub fn write(&self, p: &mut Probe, data: &[u8]) -> Result<usize, OepError> {
        let (func, mut pl) = self.head();
        let op = match self.kind {
            Kind::Console { .. } => console::op::WRITE,
            Kind::Uart { .. } => fixture_uart::op::WRITE,
        };
        if !p.offers(func, op)? {
            return Err(OepError::Malformed(
                "the probe takes no input on this stream (no write op)".into(),
            ));
        }
        let room = usize::from(p.limits().max_frame).saturating_sub(10 + pl.len() + 2);
        let data = &data[..data.len().min(room)];
        pl.extend_from_slice(&(data.len() as u16).to_le_bytes());
        pl.extend_from_slice(data);
        let r = p.call(func, op, pl)?;
        // Not all taken is completed partial: still an answer with `accepted`.
        let a = match r.resolution {
            crate::codec::Resolution::Completed(_) => r.payload,
            _ => check(r)?,
        };
        Ok(a.get(..2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
            .unwrap_or(0))
    }
}

/// more(u8) count(u8) count x mark(22) [TLV] (oep-if-common §1.3).
fn parse_marks(a: &[u8]) -> Result<(bool, Vec<Mark>), OepError> {
    let (Some(&more), Some(&count)) = (a.first(), a.get(1)) else {
        return Err(OepError::Malformed("marks answer too short".into()));
    };
    let mut out = Vec::with_capacity(usize::from(count));
    for i in 0..usize::from(count) {
        let Some(m) = a.get(2 + i * 22..2 + (i + 1) * 22) else {
            return Err(OepError::Malformed(
                "marks answer shorter than its count".into(),
            ));
        };
        let u32_at = |o: usize| u32::from_le_bytes([m[o], m[o + 1], m[o + 2], m[o + 3]]);
        let u64_at = |o: usize| u64::from(u32_at(o)) | (u64::from(u32_at(o + 4)) << 32);
        out.push(Mark {
            serial: u32_at(0),
            position: u64_at(4),
            kind: m[12],
            time_ns: u64_at(13),
            detail: m[21],
        });
    }
    Ok((more != 0, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_read_from_their_answer() {
        let mut a = vec![0u8, 2];
        for (serial, pos, kind, detail) in [(7u32, 0x1_0000_0005u64, 1u8, 0x40u8), (8, 9, 0x40, 1)]
        {
            a.extend_from_slice(&serial.to_le_bytes());
            a.extend_from_slice(&pos.to_le_bytes());
            a.push(kind);
            a.extend_from_slice(&123u64.to_le_bytes());
            a.push(detail);
        }
        let (more, m) = parse_marks(&a).unwrap_or_default();
        assert!(!more);
        assert_eq!(m.len(), 2);
        assert_eq!(
            (m[0].serial, m[0].position, m[0].kind, m[0].detail),
            (7, 0x1_0000_0005, 1, 0x40)
        );
        assert_eq!((m[1].time_ns, m[1].kind), (123, 0x40));
        assert!(parse_marks(&a[..30]).is_err());
    }
}
