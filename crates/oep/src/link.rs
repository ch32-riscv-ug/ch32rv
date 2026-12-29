//! en: The OEP link: one byte stream to one probe, framed, with the core §5 rules - corr per
//! request, one write per frame (and per pipelined batch), results routed by role and corr,
//! pushes queued, `max_inflight` / `window` respected, a lost or broken answer resent once with
//! the same corr, and the length-framing resync (quiet, then confirm). docs/oep-host.ja.md §3.4.
//!
//! ja: OEP の link。1 本の byte stream に framing を掛け、core §5 の規則(要求ごとの corr、1 フレーム
//! 1 write、role と corr での振り分け、push の保留、max_inflight / window、失われた応答は同じ corr で
//! 1 回だけ送り直す、長さ見出しの resync)を守る。

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::codec::{
    FramingLost, Incoming, LengthDeframer, Request, Resolution, SerialDeframer, length_frame,
    next_corr, serial_frame,
};
use crate::registry::{self, constants, core, timing};

/// A byte stream to a probe. `read` returns 0 bytes when nothing arrived within `timeout`.
pub trait ByteStream: Send {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
    /// What came within `timeout`: 0 for nothing yet, a read a signal broke off (the process was
    /// stopped and goes on) included.
    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    /// The host side's line speed (a serial port; others have none).
    fn set_baud(&mut self, _baud: u32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this stream has no line speed",
        ))
    }
    /// Drop what the OS has received and not read yet.
    fn clear_input(&mut self) {}
}

impl ByteStream for TcpStream {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        Write::write_all(self, data)
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        match Read::read(self, buf) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed",
            )),
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

/// How messages are framed on the stream (docs/oep-host.ja.md §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// Serial-visible transports: COBS + CRC-16, 0x00-delimited. Needs no resync.
    Cobs,
    /// Vendor bulk, HID's inner stream, TCP: `length(u16) message`.
    Length,
}

/// What confirm reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub revision: u8,
    /// The largest message the probe accepts (and sends).
    pub max_frame: u16,
    /// The most message bytes that may be outstanding.
    pub window: u32,
    /// The most requests that may be outstanding.
    pub max_inflight: u8,
    /// Changes on every boot of the probe (oep-core §6.5): a host without the lock learns a restart.
    pub boot_id: u32,
}

/// en: `CH32RV_OEP_TRACE=<file>`: one line per OEP request sent and result received on this
/// process's links (time, pid, direction, corr, then fn op session_id payload-length for a request
/// and resolution detail payload-length for a result, and the payload's first bytes), for counting
/// what an upload asks of a probe. Off by default. A broker writes its upstream link's: set it
/// where the broker starts (a client's environment, when the client starts the broker).
/// ja: `CH32RV_OEP_TRACE=<file>` で、OEP の要求と答えを 1 行ずつ書く(既定は無し)。
fn trace(line: std::fmt::Arguments<'_>, payload: &[u8]) {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("CH32RV_OEP_TRACE") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let head: String = payload
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
        // One write per line: a broker and its clients may share the file.
        let text = format!("{t:.4} {} {line} {head}\n", std::process::id());
        let _ = f.write_all(text.as_bytes());
    }
}

/// en: Where a request's argument time comes from (core §4.4: its wait is at least the argument
/// time + host_wait_add_ms + the transfer time, and nothing is resent before that). Filled in by
/// [`crate::session::Probe`] from what list names, keyed by (fn, op).
/// ja: 要求の引数の時間の出どころ(core §4.4 の待ちの下限)。list の名前から Probe が埋める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgTime {
    /// A fixed time (ms).
    Fixed(u32),
    /// A u32 of ms at this payload offset (riscv-dm run's timeout_ms).
    U32At(usize),
    /// The probe's max_op_ms (attach, scan and riscv-dm reset, oep-if-debug §1 / §4.3; probe.config
    /// save).
    MaxOp,
}

/// How long a host waits after restart's answer before it reopens and confirms (host guide §5.2;
/// the probe begins its restart within it).
const RESTART_AFTER_ANSWER: Duration = Duration::from_millis(100);

/// How often one exchange resends on a broken frame before it waits out the timeout.
const BROKEN_RESENDS: u32 = 4;

/// The resends one exchange has made.
#[derive(Default)]
struct Resent {
    /// On a broken frame (sent at once).
    broken: u32,
    /// After a timeout with nothing arriving (once).
    timeout: bool,
}

/// One request to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub func: u16,
    pub op: u8,
    pub session: Option<u32>,
    pub payload: Vec<u8>,
}

/// The probe's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub resolution: Resolution,
    pub payload: Vec<u8>,
}

impl Reply {
    /// Completed with outcome success.
    pub fn succeeded(&self) -> bool {
        self.resolution == Resolution::Completed(registry::outcomes::SUCCESS)
    }
}

/// A push from the probe (event or data), kept until the caller takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Push {
    Event {
        func: u16,
        seq: u16,
        kind: u8,
        payload: Vec<u8>,
    },
    Data {
        func: u16,
        seq: u16,
        payload: Vec<u8>,
    },
}

impl Push {
    /// The fn the push came from.
    pub fn func(&self) -> u16 {
        match self {
            Push::Event { func, .. } | Push::Data { func, .. } => *func,
        }
    }

    /// en: The message as the probe sent it (core §10.2): `0x03 fn seq kind payload` or
    /// `0x04 fn seq payload`. ja: probe が送ったとおりのメッセージ。
    pub fn encode(&self) -> Vec<u8> {
        let (role, func, seq, kind, payload) = match self {
            Push::Event {
                func,
                seq,
                kind,
                payload,
            } => (registry::roles::EVENT, func, seq, Some(*kind), payload),
            Push::Data { func, seq, payload } => (registry::roles::DATA, func, seq, None, payload),
        };
        let mut out = Vec::with_capacity(6 + payload.len());
        out.push(role);
        out.extend_from_slice(&func.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend(kind);
        out.extend_from_slice(payload);
        out
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the link to the probe failed: {0}")]
    Io(#[from] io::Error),
    #[error("no answer from the probe within {0:?}")]
    Timeout(Duration),
    #[error("the device did not answer as an OEP v1 probe: {0}")]
    NotOep(String),
    #[error("request of {0} bytes exceeds the probe's max_frame {1}")]
    TooLarge(usize, u16),
    /// A frame broke while an answer was awaited (COBS / CRC): it was that answer, resend at once.
    #[error("an answer from the probe arrived corrupted (COBS / CRC)")]
    Broken,
}

/// The most answer bytes a serial link keeps in flight at once (in-flight requests x max_frame).
pub const ANSWER_BURST_MAX: usize = 6144;

/// Reply wait before confirm and for ordinary requests.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// en: Reply wait on a TCP link (a broker, or a probe reached over TCP). TCP loses nothing, so an
/// answer that is late is still coming: behind the broker it may wait out a lost answer on the
/// probe's serial link (3 s) and the resend, so this must be longer than that (a client that gave
/// up first made the broker's late answer meet a resent corr: `result_lost`, V003 jig over a
/// CP2102, 2026-10-01).
/// ja: TCP の link の応答待ち。TCP は失わないので、遅い答えはまだ来る途中。ブローカーの裏で probe の
/// serial の失われた答え(3 秒)と再送を待つことがあるので、それより長くする。
pub const TCP_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Link {
    /// Each (fn, op)'s argument time, for the core §4.4 wait floor.
    pub arg_time: HashMap<(u16, u8), ArgTime>,
    /// The probe's max_op_ms, once known (for [`ArgTime::MaxOp`]).
    pub max_op_ms: Option<u32>,
    stream: Box<dyn ByteStream>,
    framing: Framing,
    cobs: SerialDeframer,
    length: LengthDeframer,
    corr: u16,
    limits: Option<Limits>,
    timeout: Duration,
    pushes: VecDeque<Push>,
    /// Messages decoded but not yet consumed.
    inbox: VecDeque<Vec<u8>>,
    /// Frames dropped as broken or unknown (diagnostics).
    pub dropped: u64,
    /// Resyncs performed (diagnostics).
    pub resyncs: u64,
    /// Requests sent again after their answer did not come (diagnostics).
    pub resends: u64,
    /// COBS frames that broke on the line (bad encoding or CRC), a part of `dropped`.
    pub broken: u64,
    /// Frames that decoded (answers and pushes): the "good" of the speed watch.
    pub good: u64,
    /// Requests whose answer did not come within the wait (the guide's "lost").
    pub lost: u64,
    /// Whether a lost answer is waited for and the request sent again once: not on a lossless
    /// stream (TCP), where a missing answer is only late.
    resend: bool,
    /// en: Resend at once when a frame breaks while an answer is awaited, instead of waiting out
    /// the timeout. Right only while this host's session holds the port (then every frame on it is
    /// an answer or a push, never the probe's raw output, oep-if-link §3).
    /// ja: 答えを待つ間にフレームが壊れたら、時間切れを待たずにすぐ送り直す。session が口を持っている
    /// 間だけ正しい(その口のフレームは答えか通知で、raw の出力ではない)。
    pub resend_on_broken: bool,
    /// en: A lost answer on a length-framed stream resyncs by waiting for quiet (vendor bulk, TCP);
    /// off where the stream finds frame boundaries itself (HID's `first`, transports §1, §5).
    /// ja: 長さつきの列で答えが失われたら静かになるのを待って立て直す(HID は first で自分で戻すので無し)。
    resync_by_quiet: bool,
    /// The serial port's speed at the probe's boot (every revert's target) and now.
    base_baud: Option<u32>,
    baud: Option<u32>,
    /// At most this many requests outstanding (0: as the probe allows): a raised speed that broke
    /// while both ways carried at once is used one request at a time.
    pub inflight_cap: usize,
    /// Times the probe was found back at the boot speed by itself (diagnostics; the owner of the
    /// link then stays there for the session, oep-if-link §3).
    pub speed_fallbacks: u64,
    /// The boot_id of the last confirm answer seen (a changed one means the probe restarted).
    pub last_boot_id: Option<u32>,
}

impl Link {
    pub fn new(stream: Box<dyn ByteStream>, framing: Framing) -> Self {
        Link {
            arg_time: HashMap::new(),
            max_op_ms: None,
            stream,
            framing,
            cobs: SerialDeframer::new(0xFFFF),
            length: LengthDeframer::new(0xFFFF),
            corr: 0,
            limits: None,
            timeout: DEFAULT_TIMEOUT,
            pushes: VecDeque::new(),
            inbox: VecDeque::new(),
            dropped: 0,
            resyncs: 0,
            resends: 0,
            broken: 0,
            good: 0,
            lost: 0,
            resend: true,
            resend_on_broken: false,
            resync_by_quiet: true,
            base_baud: None,
            baud: None,
            inflight_cap: 0,
            speed_fallbacks: 0,
            last_boot_id: None,
        }
    }

    pub fn set_timeout(&mut self, t: Duration) {
        self.timeout = t;
    }

    /// en: The stream delivers whole frames and finds their boundaries itself (OEP over HID: a
    /// report's `first`, transports §1): a lost answer is resent without waiting for quiet (§5).
    /// ja: 列がフレームの境目を自分で見つける(HID の first)。答えが失われても静かになるのを待たない。
    pub fn set_self_synced(&mut self) {
        self.resync_by_quiet = false;
    }

    pub fn limits(&self) -> Option<Limits> {
        self.limits
    }

    /// en: Restart corr numbering. Only for a new boot (after a restart): an open keeps the order
    /// state of its session id going from the open's corr (core §4.1, §5.1), so resetting after an
    /// open makes the next request look old (`result_lost`). ja: 新しい起動の後だけ。open の後に
    /// 戻すと次の要求が古く見え result_lost になる。
    pub fn reset_corr(&mut self) {
        self.corr = 0;
    }

    /// en: Go on a third of the corr space ahead. For a host that takes back a session it no longer
    /// knows the last corr of: a request counts as new only less than half the space past that one
    /// (core §5.1), and one of three thirds always is.
    /// ja: corr の空間の 3 分の 1 だけ先へ進める。最後の corr が分からない session を引き取る host 用
    /// (最後の corr から空間の半分より手前だけが新しい要求。3 回のどれかは必ず入る)。
    pub fn skip_corr_third(&mut self) {
        self.corr = next_corr(self.corr.wrapping_add(0x5555));
    }

    /// Take the pushes received so far.
    pub fn take_pushes(&mut self) -> Vec<Push> {
        self.pushes.drain(..).collect()
    }

    /// en: Read what arrived within `wait` with no request outstanding, and queue its pushes
    /// ([`Self::take_pushes`]). A result that turns up (a late answer to an earlier try) is
    /// dropped, as while waiting for an answer. For a host that relays pushes between requests
    /// (the broker), so the probe's push queue never backs up (core §10.4).
    /// ja: 要求を待っていない間に `wait` だけ読み、通知をためる。来た応答(前の試みの遅い答え)は捨てる。
    /// 要求の合間に通知を中継する host(ブローカー)のためで、probe の通知を詰まらせない。
    pub fn poll_pushes(&mut self, wait: Duration) -> Result<(), LinkError> {
        self.fill(wait)?;
        while let Some(m) = self.inbox.pop_front() {
            self.good += 1;
            match Incoming::decode(&m) {
                Ok(Incoming::Event {
                    func,
                    seq,
                    kind,
                    payload,
                }) => self.pushes.push_back(Push::Event {
                    func,
                    seq,
                    kind,
                    payload,
                }),
                Ok(Incoming::Data { func, seq, payload }) => {
                    self.pushes.push_back(Push::Data { func, seq, payload })
                }
                Ok(Incoming::Result { .. }) | Err(_) => self.dropped += 1,
            }
        }
        Ok(())
    }

    /// `confirm`: learn the revision and the limits. Refuses a probe that is not v1.
    pub fn confirm(&mut self) -> Result<Limits, LinkError> {
        // en: A serial port just opened may find the probe still at a speed the previous host
        // raised it to (that host gone): it goes back after at most port_speed_idle_max_ms of
        // silence, so confirm is tried that long and a bit (oep-if-link §3). Not for a quick look
        // (discovery's short timeout).
        // ja: 開いたばかりの serial では、前の host が上げた速さが残っていることがある。probe は
        // 最長 3 秒の黙りで戻るので、その間 confirm を繰り返す。discovery の短い待ちでは行わない。
        if self.framing == Framing::Cobs
            && self.base_baud.is_some()
            && self.timeout >= Duration::from_secs(1)
        {
            let deadline = Instant::now()
                + Duration::from_millis(u64::from(timing::PORT_SPEED_IDLE_MS) + 1000);
            while !self.confirm_raw(Duration::from_millis(400)) && Instant::now() < deadline {}
        }
        let mut payload = constants::CONFIRM_REQUEST_MAGIC.as_bytes().to_vec();
        payload.extend_from_slice(&[registry::PROTOCOL_REVISION, registry::PROTOCOL_REVISION]);
        let r = self.call(Call {
            func: core::FN,
            op: core::op::CONFIRM,
            session: None,
            payload,
        })?;
        let p = &r.payload;
        if !r.succeeded() {
            return Err(LinkError::NotOep(format!(
                "confirm answered {:?} (a probe that refuses the revision range is not v1)",
                r.resolution
            )));
        }
        // "OEP!", revision, max_frame(u16), window(u32), max_inflight, boot_id(u32), [TLV]
        // (core §7.1: 16 bytes fixed; no flags byte since oep-spec 675288a).
        if p.len() < 16 || &p[..4] != constants::CONFIRM_RESULT_MAGIC.as_bytes() {
            return Err(LinkError::NotOep(
                "confirm answer is not \"OEP!\"".to_owned(),
            ));
        }
        let limits = Limits {
            revision: p[4],
            max_frame: u16::from_le_bytes([p[5], p[6]]),
            window: u32::from_le_bytes([p[7], p[8], p[9], p[10]]),
            max_inflight: p[11],
            boot_id: u32::from_le_bytes([p[12], p[13], p[14], p[15]]),
        };
        // The bounds of confirm's values (oep-core §7.1): a transport that breaks them is not used.
        let min_frame = u16::from(constants::MIN_MAX_FRAME);
        if limits.max_frame < min_frame
            || limits.window < u32::from(limits.max_frame)
            || limits.max_inflight == 0
        {
            return Err(LinkError::NotOep(format!(
                "confirm's limits are out of bounds (max_frame {} < {min_frame}, window {} < max_frame, or max_inflight 0)",
                limits.max_frame, limits.window
            )));
        }
        // A revision outside the range asked for is a protocol error (core §7.1).
        if limits.revision != registry::PROTOCOL_REVISION {
            return Err(LinkError::NotOep(format!(
                "revision {} (ch32rv asked for {})",
                limits.revision,
                registry::PROTOCOL_REVISION
            )));
        }
        self.cobs.set_max(usize::from(limits.max_frame));
        self.length.set_max(usize::from(limits.max_frame));
        self.limits = Some(limits);
        self.last_boot_id = Some(limits.boot_id);
        Ok(limits)
    }

    /// One request, one answer.
    pub fn call(&mut self, call: Call) -> Result<Reply, LinkError> {
        let mut r = self.exchange(vec![call])?;
        r.pop().ok_or(LinkError::Timeout(self.timeout))
    }

    /// en: Several requests pipelined (the probe processes them in order); answers in the same
    /// order. Admitted requests go out in one write. An answer that does not come is waited for,
    /// then the unanswered tail is sent once more with the same corrs (after a resync on length
    /// framing); a second loss is a timeout.
    /// ja: 複数の要求を pipeline で送り、同じ順で答えを返す。答えが来なければ、答えの無い後ろを同じ
    /// corr で 1 回だけ送り直す(長さ見出しでは resync の後)。2 回目も失えば timeout。
    pub fn exchange(&mut self, calls: Vec<Call>) -> Result<Vec<Reply>, LinkError> {
        // Before confirm answers, nothing longer than min_max_frame (transports §3).
        let max_frame = self
            .limits
            .map_or(u16::from(constants::MIN_MAX_FRAME), |l| l.max_frame);
        let mut reqs = Vec::with_capacity(calls.len());
        for c in calls {
            self.corr = next_corr(self.corr);
            let req = Request {
                corr: self.corr,
                func: c.func,
                op: c.op,
                session: c.session,
                payload: c.payload,
            };
            let len = req.encode().len();
            if len > usize::from(max_frame) {
                return Err(LinkError::TooLarge(len, max_frame));
            }
            reqs.push(req);
        }
        let mut replies: Vec<Option<Reply>> = vec![None; reqs.len()];
        let mut resent = Resent::default();
        // Looks at the boot speed after a raised one stopped answering (once: then it stays there).
        let mut fallbacks = 0;
        // en: A broken frame starts a resend at once, up to BROKEN_RESENDS times: a bridge with no
        // flow control loses bytes on long streams of answers at any rate (a CH340 under 6 s of
        // back-to-back 512-byte answers, 2026-10-07), and waiting out the timeout after the first
        // resend cost 3 s each time. Past that, the answers are waited for to the timeout, more
        // broken frames or not. Nothing arriving at all is resent once, after the timeout.
        // ja: 壊れたフレームではすぐ送り直す(最大 BROKEN_RESENDS 回)。それを越えたら時間切れまで待つ。
        // 何も届かないときは時間切れの後に 1 回だけ送り直す。
        let on_broken = self.resend_on_broken;
        let r = self.exchange_inner(&reqs, &mut replies, &mut resent, &mut fallbacks);
        self.resend_on_broken = on_broken;
        r?;
        replies
            .into_iter()
            .map(|r| r.ok_or(LinkError::Timeout(self.timeout)))
            .collect()
    }

    fn exchange_inner(
        &mut self,
        reqs: &[Request],
        replies: &mut [Option<Reply>],
        resent: &mut Resent,
        fallbacks: &mut u32,
    ) -> Result<(), LinkError> {
        loop {
            // en: Above the boot speed the first wait is short (half of port_speed_idle_max_ms):
            // a request lost on the way gets no answer at all, and waiting the whole timeout
            // (3 s) let the probe's own idle rule (3 s with no good frame) take it back to the
            // boot speed before the host resent - six times in one bench window, each costing the
            // raised speed for the rest of the session (2026-10-07). The resend at the raised
            // speed is a good frame to the probe and keeps it up; only when the resend too gets
            // nothing does the link go back to the boot speed (oep-if-link §3, a lost answer).
            // ja: 上げた速さでは最初の待ちを短く(idle の上限の半分)する。全部待つと probe が自分の idle
            // の規則で先に戻ってしまう。上げた速さのまま送り直し、それにも答えが無いときだけ起動時の速さに戻る。
            let quick = self.baud != self.base_baud && !resent.timeout && self.resend;
            let full = self.timeout;
            if quick {
                self.timeout = full.min(Duration::from_millis(u64::from(
                    timing::PORT_SPEED_IDLE_MS / 2,
                )));
            }
            let r = self.pump(reqs, replies);
            self.timeout = full;
            if matches!(r, Err(LinkError::Timeout(_))) {
                self.lost += 1;
            }
            match r {
                Ok(()) => return Ok(()),
                Err(LinkError::Timeout(_)) if quick => {
                    resent.timeout = true;
                    self.resends += 1;
                    if self.framing == Framing::Length && self.resync_by_quiet {
                        self.resync()?;
                    }
                }
                // en: Above the boot speed and no answer (oep-if-link §3, host): back to the
                // boot speed, confirm until port_speed_idle_max_ms + 1000 ms. It converges either
                // way - a probe still up there takes these confirms as broken and goes back after
                // three - and passing, the rest is sent again there for the session. Not passing
                // is a link failure (no going back up to wait again).
                // ja: 上げた速さで答えが無い(oep-if-link §3): 起動時の速さに戻り、上限まで confirm を繰り返す。
                // probe がまだ上に居ても、この confirm が壊れ 3 つになって戻るので収束する。通れば残りを
                // そこで送り直す。通らなければリンクの失敗(上げた速さに戻って待ち直さない)。
                Err(LinkError::Timeout(_)) if *fallbacks < 1 && self.baud != self.base_baud => {
                    *fallbacks += 1;
                    let wait = Duration::from_millis(u64::from(timing::PORT_SPEED_IDLE_MS) + 1000);
                    if !self.back_to_base(wait) {
                        return Err(LinkError::Timeout(wait));
                    }
                    self.speed_fallbacks += 1;
                }
                Err(LinkError::Broken) if resent.broken < BROKEN_RESENDS && self.resend => {
                    resent.broken += 1;
                    self.resends += 1;
                    if resent.broken == BROKEN_RESENDS {
                        self.resend_on_broken = false;
                    }
                }
                Err(LinkError::Timeout(_)) if !resent.timeout && self.resend => {
                    resent.timeout = true;
                    self.resends += 1;
                    if self.framing == Framing::Length && self.resync_by_quiet {
                        self.resync()?;
                    }
                }
                Err(LinkError::Broken) => return Err(LinkError::Timeout(self.timeout)),
                Err(e) => return Err(e),
            }
        }
    }

    /// Send the requests that have no answer yet, within the limits, and collect answers.
    fn pump(&mut self, reqs: &[Request], replies: &mut [Option<Reply>]) -> Result<(), LinkError> {
        let (window, mut inflight) = self.limits.map_or((usize::MAX, 1), |l| {
            (l.window as usize, usize::from(l.max_inflight))
        });
        if self.inflight_cap > 0 {
            inflight = inflight.min(self.inflight_cap);
        }
        // en: On a serial port, keep the answers that may come back at once within
        // ANSWER_BURST_MAX: the probe's limits are what it can take, not what the
        // host's tty path can - Linux's cdc_acm dropped 20-30 % of 8 x 1008-byte answers in
        // flight on an ESP32-P4's HS CDC, none at 7 (dev-oep, 2026-10-02).
        // ja: serial の口では、同時に返りうる答えの量を ANSWER_BURST_MAX 以内にする(probe の上限は
        // probe の受けの上限で、host の tty の経路の上限ではない)。
        if self.framing == Framing::Cobs {
            let frame = self.limits.map_or(1, |l| usize::from(l.max_frame).max(1));
            inflight = inflight.min((ANSWER_BURST_MAX / frame).max(1));
        }
        let todo: Vec<usize> = (0..reqs.len()).filter(|&i| replies[i].is_none()).collect();
        let mut next = 0; // index into `todo` of the next request to send
        let mut outstanding: VecDeque<(usize, usize)> = VecDeque::new(); // (req index, size)
        let mut bytes_out = 0usize;
        while next < todo.len() || !outstanding.is_empty() {
            // Admit as many as the limits allow, in one write.
            let mut batch = Vec::new();
            while next < todo.len() && outstanding.len() < inflight {
                let i = todo[next];
                let msg = reqs[i].encode();
                let r = &reqs[i];
                trace(
                    format_args!(
                        "> {:5} fn {} op 0x{:02x} sid {:08x} len {}",
                        r.corr,
                        r.func,
                        r.op,
                        r.session.unwrap_or(0),
                        r.payload.len()
                    ),
                    &r.payload,
                );
                if !outstanding.is_empty() && bytes_out + msg.len() > window {
                    break;
                }
                bytes_out += msg.len();
                outstanding.push_back((i, msg.len()));
                batch.extend(match self.framing {
                    Framing::Cobs => serial_frame(&msg),
                    Framing::Length => length_frame(&msg),
                });
                next += 1;
            }
            if !batch.is_empty() {
                self.stream.write_all(&batch)?;
            }
            // Wait for the oldest outstanding answer.
            let Some(&(i, size)) = outstanding.front() else {
                continue;
            };
            let wait = self.timeout.max(self.floor(&reqs[i]));
            let reply = self.wait_result(reqs[i].corr, wait)?;
            replies[i] = Some(reply);
            outstanding.pop_front();
            bytes_out -= size;
        }
        Ok(())
    }

    /// Read until the result for `corr` arrives. Pushes are queued; results for other corrs (a
    /// late answer to an earlier try) are dropped.
    /// en: core §4.4's wait floor for `req`: its processing bound (max_op_ms, plus the argument's
    /// own time) + host_wait_add_ms + the transfer
    /// time of a serial line, (L + max_frame x (1 + notify_pending_max_frames)) x 10 / baud. No
    /// wait for it - the quick first wait at a raised speed included - is shorter.
    /// ja: core §4.4 の待ちの下限(引数の時間 + host_wait_add_ms + 転送の時間)。どの待ちもこれより短くしない。
    fn floor(&self, req: &Request) -> Duration {
        let p = &req.payload;
        // The processing bound: max_op_ms for every request (1000 ms until it is known); fn 0's
        // quick ops at most core_quick_op_max_ms (core §4.4). An argument's own time is added to
        // it, never used in its place.
        let quick = req.func == core::FN
            && [
                core::op::CONFIRM,
                core::op::LIST,
                core::op::DESCRIBE,
                core::op::CLOCK,
                core::op::KEEPALIVE,
                core::op::LOCK_STATE,
            ]
            .contains(&req.op);
        let max_op = self.max_op_ms.unwrap_or(timing::CORE_QUICK_OP_MAX_MS);
        let base = if quick {
            max_op.min(timing::CORE_QUICK_OP_MAX_MS)
        } else {
            max_op
        };
        let arg = base.saturating_add(match self.arg_time.get(&(req.func, req.op)) {
            None | Some(ArgTime::MaxOp) => 0,
            Some(ArgTime::Fixed(ms)) => *ms,
            Some(ArgTime::U32At(at)) => p
                .get(*at..*at + 4)
                .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        });
        let transfer = match (self.framing, self.baud) {
            (Framing::Cobs, Some(baud)) if baud > 0 => {
                let frame = self.limits.map_or(64, |l| usize::from(l.max_frame));
                let len = req.payload.len() + 16;
                let bytes = len + frame * (1 + timing::NOTIFY_PENDING_MAX_FRAMES as usize);
                Duration::from_secs_f64(bytes as f64 * 10.0 / f64::from(baud))
            }
            _ => Duration::ZERO,
        };
        Duration::from_millis(u64::from(arg) + u64::from(timing::HOST_WAIT_ADD_MS)) + transfer
    }

    fn wait_result(&mut self, corr: u16, wait: Duration) -> Result<Reply, LinkError> {
        let deadline = Instant::now() + wait;
        // en: Past the deadline, what has already arrived is still read (LATE_READ at most): a
        // process that was stopped, or got no CPU, for that long finds its answer waiting.
        // ja: 期限を過ぎても、届いている分は読む。止められていた(CPU をもらえなかった)process の
        // 答えは、もう届いている。
        const LATE_READ: Duration = Duration::from_millis(500);
        let mut late: Option<Instant> = None;
        let broken_at_start = self.cobs.dropped;
        loop {
            if self.resend_on_broken
                && self.framing == Framing::Cobs
                && self.cobs.dropped != broken_at_start
                && self.inbox.is_empty()
            {
                return Err(LinkError::Broken);
            }
            while let Some(m) = self.inbox.pop_front() {
                self.good += 1;
                match Incoming::decode(&m) {
                    Ok(Incoming::Result {
                        corr: c,
                        resolution,
                        payload,
                    }) if c == corr => {
                        trace(
                            format_args!("< {c:5} {resolution:?} len {}", payload.len()),
                            &payload,
                        );
                        return Ok(Reply {
                            resolution,
                            payload,
                        });
                    }
                    Ok(Incoming::Result { .. }) => self.dropped += 1,
                    Ok(Incoming::Event {
                        func,
                        seq,
                        kind,
                        payload,
                    }) => self.pushes.push_back(Push::Event {
                        func,
                        seq,
                        kind,
                        payload,
                    }),
                    Ok(Incoming::Data { func, seq, payload }) => {
                        self.pushes.push_back(Push::Data { func, seq, payload })
                    }
                    Err(_) => self.dropped += 1,
                }
            }
            let now = Instant::now();
            let left = deadline.saturating_duration_since(now);
            let got = self.fill(left.clamp(Duration::from_millis(1), Duration::from_millis(20)))?;
            if left.is_zero() && (!got || late.get_or_insert(now).elapsed() >= LATE_READ) {
                return Err(LinkError::Timeout(self.timeout));
            }
        }
    }

    /// Read once and deframe into the inbox; whether anything came.
    fn fill(&mut self, wait: Duration) -> Result<bool, LinkError> {
        let mut buf = [0u8; 4096];
        let n = self.stream.read_timeout(&mut buf, wait)?;
        if n == 0 {
            return Ok(false);
        }
        match self.framing {
            Framing::Cobs => {
                let before = self.cobs.dropped;
                self.inbox.extend(self.cobs.push(&buf[..n]));
                self.dropped += self.cobs.dropped - before;
                self.broken += self.cobs.dropped - before;
            }
            Framing::Length => match self.length.push(&buf[..n]) {
                Ok(msgs) => self.inbox.extend(msgs),
                Err(FramingLost::TooLong(_)) => {
                    self.dropped += 1;
                    self.resync()?;
                }
            },
        }
        Ok(true)
    }

    /// The serial port's speed at the probe's boot, when this link is a serial port.
    pub fn base_baud(&self) -> Option<u32> {
        self.base_baud
    }

    /// The serial port's speed now.
    pub fn baud(&self) -> Option<u32> {
        self.baud
    }

    /// en: The host side of the serial port to `rate`: after the switch, 20 ms for both ends to
    /// settle (the bytes in flight meanwhile break, oep-if-link §3), then what was read dropped.
    /// ja: host 側の serial の速さを変える。両端が落ち着くまで 20 ms 待ち、読んだものを捨てる。
    pub fn set_baud(&mut self, rate: u32) -> Result<(), LinkError> {
        self.stream.set_baud(rate)?;
        self.baud = Some(rate);
        std::thread::sleep(Duration::from_millis(20));
        self.stream.clear_input();
        self.cobs = SerialDeframer::new(self.limits.map_or(0xFFFF, |l| usize::from(l.max_frame)));
        self.inbox.clear();
        Ok(())
    }

    /// A confirm straight on the link: true when its answer came within `timeout`.
    pub fn confirm_raw(&mut self, timeout: Duration) -> bool {
        self.corr = next_corr(self.corr);
        let mut payload = constants::CONFIRM_REQUEST_MAGIC.as_bytes().to_vec();
        payload.extend_from_slice(&[registry::PROTOCOL_REVISION, registry::PROTOCOL_REVISION]); // the revision in use (core §7.1)
        let req = Request {
            corr: self.corr,
            func: core::FN,
            op: core::op::CONFIRM,
            session: None,
            payload,
        };
        let frame = match self.framing {
            Framing::Cobs => serial_frame(&req.encode()),
            Framing::Length => length_frame(&req.encode()),
        };
        if self.stream.write_all(&frame).is_err() {
            return false;
        }
        let saved = (self.timeout, self.resend_on_broken);
        self.timeout = timeout;
        self.resend_on_broken = false;
        let got = self.wait_result(req.corr, self.timeout);
        (self.timeout, self.resend_on_broken) = saved;
        match got {
            Ok(r) => {
                if r.succeeded() && r.payload.len() >= 16 {
                    let p = &r.payload;
                    self.last_boot_id = Some(u32::from_le_bytes([p[12], p[13], p[14], p[15]]));
                }
                true
            }
            Err(_) => false,
        }
    }

    /// en: Back at the boot speed, confirmed there: confirms every 0.25 s up to `wait` (a probe
    /// still trying waits out its verify_ms). ja: 起動時の速さに戻り、confirm で確かめる。
    pub fn back_to_base(&mut self, wait: Duration) -> bool {
        self.inflight_cap = 0;
        let Some(base) = self.base_baud else {
            return false;
        };
        if self.set_baud(base).is_err() {
            return false;
        }
        let deadline = Instant::now() + wait;
        loop {
            if self.confirm_raw(Duration::from_millis(250)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }

    /// en: After restart's answer (oep-if-restart §2): back to the boot speed (oep-if-link §3 host
    /// 2), wait `restart_after_answer_ms`, then confirm until one answers or `wait` (the probe's
    /// restart_max_ms) has passed since the answer. The probe answers nothing between its answer
    /// and its restart, so a confirm that answers is the new boot's (its boot_id is then
    /// `last_boot_id`). False: the probe did not come back (the caller treats it as gone).
    /// ja: restart の応答の後: 起動時の速さに戻り、100 ms 待ってから restart_max_ms まで confirm を
    /// 繰り返す。答えた confirm は新しい起動のもの。戻らなければ false。
    pub fn await_restart(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        self.inflight_cap = 0;
        if let Some(base) = self.base_baud
            && self.set_baud(base).is_err()
        {
            return false;
        }
        std::thread::sleep(RESTART_AFTER_ANSWER);
        loop {
            if self.confirm_raw(Duration::from_millis(400)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            // A transport that went away (a USB device re-enumerating) fails at once: pace it.
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// en: Requests as they are, pipelined `inflight` at a time, with no resend: the answers that
    /// came, in order, up to the first that did not (a measuring tool: port_speed's verify).
    /// ja: 要求をそのまま `inflight` 本ずつ送り、送り直さない。来た答えを順に、最初に来なかった所まで返す。
    pub fn exchange_once(
        &mut self,
        calls: Vec<Call>,
        inflight: usize,
        timeout: Duration,
    ) -> Vec<Reply> {
        let saved = (
            self.timeout,
            self.resend,
            self.inflight_cap,
            self.resend_on_broken,
        );
        self.timeout = timeout;
        self.resend = false;
        self.inflight_cap = inflight.max(1);
        self.resend_on_broken = true;
        let mut reqs = Vec::with_capacity(calls.len());
        for c in calls {
            self.corr = next_corr(self.corr);
            reqs.push(Request {
                corr: self.corr,
                func: c.func,
                op: c.op,
                session: c.session,
                payload: c.payload,
            });
        }
        let mut replies: Vec<Option<Reply>> = vec![None; reqs.len()];
        let _ = self.pump(&reqs, &mut replies);
        (
            self.timeout,
            self.resend,
            self.inflight_cap,
            self.resend_on_broken,
        ) = saved;
        replies.into_iter().map_while(|r| r).collect()
    }

    /// en: Length framing lost its boundaries (core §5.1): discard input until it has been quiet
    /// for longer than `probe_frame_gap_ms` (the probe drops a frame cut short by then; transports
    /// §5), then confirm with a fresh corr until its answer comes back. Pushes
    /// that keep the input busy are not stopped here (the session layer sends the blind
    /// unsubscribe / end, which it alone can address).
    /// ja: 長さ見出しの境界を失った: probe_frame_gap_ms より長く静かになるまで捨て、新しい corr で confirm を送り、その答えを
    /// 待つ(最大 3 回)。
    pub fn resync(&mut self) -> Result<(), LinkError> {
        self.resyncs += 1;
        let quiet = Duration::from_millis(u64::from(timing::PROBE_FRAME_GAP_MS) + 50);
        for _ in 0..3 {
            let give_up = Instant::now() + Duration::from_secs(1);
            let mut last = Instant::now();
            let mut buf = [0u8; 4096];
            while Instant::now() < give_up && last.elapsed() < quiet {
                if self
                    .stream
                    .read_timeout(&mut buf, Duration::from_millis(10))?
                    > 0
                {
                    last = Instant::now();
                }
            }
            self.length.reset();
            self.inbox.clear();
            self.corr = next_corr(self.corr);
            let mut payload = constants::CONFIRM_REQUEST_MAGIC.as_bytes().to_vec();
            payload.extend_from_slice(&[registry::PROTOCOL_REVISION, registry::PROTOCOL_REVISION]); // the revision in use (core §7.1)
            let req = Request {
                corr: self.corr,
                func: core::FN,
                op: core::op::CONFIRM,
                session: None,
                payload,
            };
            self.stream.write_all(&length_frame(&req.encode()))?;
            if self.wait_result(req.corr, self.timeout).is_ok() {
                return Ok(());
            }
        }
        Err(LinkError::Timeout(self.timeout))
    }
}

/// A serial port as an OEP transport (COBS framing).
struct SerialStream {
    port: Box<dyn serialport::SerialPort>,
    /// en: It takes no speed: a pseudo terminal on macOS (the virtual bench's port), which refuses
    /// one. ja: 速度を設定できない port(macOS の疑似端末。仮想ベンチの port)。
    no_speed: bool,
}

impl ByteStream for SerialStream {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        // Serial writes are unbuffered here: write_all queues the entire frame.
        // flush invokes tcdrain on Unix, which can wait forever for a stalled
        // USB device despite the port timeout. Let the protocol's reply wait
        // detect an unresponsive probe instead of waiting for driver drain.
        Write::write_all(&mut self.port, data)
    }

    fn set_baud(&mut self, baud: u32) -> io::Result<()> {
        if self.no_speed {
            return Ok(());
        }
        self.port.set_baud_rate(baud).map_err(io::Error::other)
    }

    fn clear_input(&mut self) {
        let _ = self.port.clear(serialport::ClearBuffer::Input);
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.port
            .set_timeout(timeout.max(Duration::from_millis(1)))
            .map_err(io::Error::other)?;
        match Read::read(&mut self.port, buf) {
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

/// en: Open a probe's serial port (USB CDC, USB-Serial/JTAG, UART bridge) as a COBS link: 115200
/// (fixed for UART bridges, a number only on USB), exclusive (the serialport crate sets TIOCEXCL on
/// unix; Windows is exclusive anyway), DTR and RTS asserted like the reference client, so a classic
/// ESP32 bridge does not reboot. Modem lines a port does not have (a pty) are not an error.
/// ja: probe の serial port を COBS の link として開く。115200、排他、DTR / RTS は立てる(classic
/// ESP32 の bridge を再起動させない)。modem 線の無い port(pty)でも失敗にしない。
pub fn open_serial(path: &str) -> Result<Link, LinkError> {
    let no_speed = cfg!(target_os = "macos") && path.starts_with("/dev/ttys");
    let mut port = serialport::new(path, if no_speed { 0 } else { 115_200 })
        .timeout(Duration::from_millis(20))
        .open()
        .map_err(|e| {
            // The kind is kept so that a caller can tell "no permission" (no udev rule) apart.
            let kind = match e.kind() {
                serialport::ErrorKind::Io(k) => k,
                serialport::ErrorKind::NoDevice => io::ErrorKind::NotFound,
                _ => io::ErrorKind::Other,
            };
            LinkError::Io(io::Error::new(kind, format!("open {path}: {e}")))
        })?;
    let _ = port.write_data_terminal_ready(true);
    let _ = port.write_request_to_send(true);
    let mut link = Link::new(Box::new(SerialStream { port, no_speed }), Framing::Cobs);
    link.base_baud = Some(115_200);
    link.baud = Some(115_200);
    Ok(link)
}

/// Connect to an OEP endpoint over TCP (`length(u16) message`): a probe's TCP transport, or the
/// broker of a ch32rv that holds the probe.
pub fn open_tcp(addr: &str) -> Result<Link, LinkError> {
    let s = TcpStream::connect(addr)?;
    s.set_nodelay(true)?;
    let mut link = Link::new(Box::new(s), Framing::Length);
    link.timeout = TCP_TIMEOUT;
    link.resend = false;
    Ok(link)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::codec::{cobs_decode, encode_result};

    /// Also run under scripts/test-serial-drain.py: tcdrain never returns there,
    /// as on the orphaned discovery process, even though write accepted the frame.
    #[cfg(unix)]
    #[test]
    fn serial_confirm_times_out_when_probe_does_not_answer() {
        use serialport::SerialPort;

        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let mut link = Link::new(
            Box::new(SerialStream {
                port: Box::new(port),
                no_speed: false,
            }),
            Framing::Cobs,
        );
        let started = Instant::now();
        assert!(!link.confirm_raw(Duration::from_millis(30)));
        assert!(started.elapsed() < Duration::from_secs(1));

        // The timeout must not be a failed write: the complete confirm reached
        // the peer in order, without needing an explicit driver drain.
        let mut payload = constants::CONFIRM_REQUEST_MAGIC.as_bytes().to_vec();
        payload.extend_from_slice(&[registry::PROTOCOL_REVISION; 2]);
        let expected = serial_frame(
            &Request {
                corr: link.corr,
                func: core::FN,
                op: core::op::CONFIRM,
                session: None,
                payload,
            }
            .encode(),
        );
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
    }

    /// A relayed push is the message the probe sent (core §10.2): decoding it gives it back.
    #[test]
    fn a_push_encodes_back_to_the_probes_message() {
        let pushes = [
            Push::Event {
                func: 7,
                seq: 0xfffe,
                kind: 3,
                payload: vec![1, 2, 3],
            },
            Push::Data {
                func: 0x0102,
                seq: 5,
                payload: (0..40).collect(),
            },
            Push::Data {
                func: 1,
                seq: 0,
                payload: Vec::new(),
            },
        ];
        for p in pushes {
            let back = match Incoming::decode(&p.encode()).unwrap() {
                Incoming::Event {
                    func,
                    seq,
                    kind,
                    payload,
                } => Push::Event {
                    func,
                    seq,
                    kind,
                    payload,
                },
                Incoming::Data { func, seq, payload } => Push::Data { func, seq, payload },
                Incoming::Result { .. } => Push::Data {
                    func: u16::MAX,
                    seq: 0,
                    payload: Vec::new(),
                },
            };
            assert_eq!(back, p);
            assert_eq!(back.func(), p.func());
        }
    }

    /// A serial port to a probe that breaks the CRC of its first `breaks` answers, after losing
    /// its first `silent` requests outright (no answer at all).
    struct Lossy {
        rx: SerialDeframer,
        out: VecDeque<u8>,
        breaks: usize,
        silent: usize,
        answered: usize,
    }

    impl ByteStream for Lossy {
        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            for m in self.rx.push(data) {
                let req = Request::decode(&m).unwrap();
                if self.silent > 0 {
                    self.silent -= 1;
                    continue;
                }
                let msg = encode_result(
                    req.corr,
                    Resolution::Completed(registry::outcomes::SUCCESS),
                    &[1, 2, 3],
                );
                let mut frame = serial_frame(&msg);
                self.answered += 1;
                if self.answered <= self.breaks {
                    let n = frame.len();
                    let mut body = cobs_decode(&frame[1..n - 1]).unwrap();
                    let last = body.len() - 1;
                    body[last] ^= 0xFF;
                    frame = vec![0];
                    frame.extend(crate::codec::cobs_encode(&body));
                    frame.push(0);
                }
                self.out.extend(frame);
            }
            Ok(())
        }

        fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            if self.out.is_empty() {
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
                return Ok(0);
            }
            let n = buf.len().min(self.out.len());
            for b in buf.iter_mut().take(n) {
                *b = self.out.pop_front().unwrap_or(0);
            }
            Ok(n)
        }

        fn set_baud(&mut self, _: u32) -> io::Result<()> {
            Ok(())
        }
    }

    fn link(breaks: usize) -> Link {
        lossy(breaks, 0)
    }

    fn lossy(breaks: usize, silent: usize) -> Link {
        let mut l = Link::new(
            Box::new(Lossy {
                rx: SerialDeframer::new(0xFFFF),
                out: VecDeque::new(),
                breaks,
                silent,
                answered: 0,
            }),
            Framing::Cobs,
        );
        l.resend_on_broken = true;
        l.set_timeout(Duration::from_millis(400));
        l
    }

    fn call() -> Call {
        Call {
            func: 2,
            op: 5,
            session: Some(7),
            payload: vec![0; 8],
        }
    }

    #[test]
    fn broken_answers_are_resent_at_once_up_to_four_times() {
        let mut l = link(4);
        let t = std::time::Instant::now();
        assert!(l.call(call()).unwrap().succeeded());
        assert_eq!(l.resends, 4);
        // No timeout was waited out.
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn past_four_broken_the_timeout_is_waited_and_resent_once() {
        let mut l = link(5);
        let t = std::time::Instant::now();
        assert!(l.call(call()).unwrap().succeeded());
        assert_eq!(l.resends, 5);
        assert!(t.elapsed() >= Duration::from_millis(400));
        // Six broken answers: four at once, one after the timeout, then nothing more.
        let mut l = link(6);
        assert!(matches!(l.call(call()), Err(LinkError::Timeout(_))));
    }

    #[test]
    fn a_lost_request_at_a_raised_speed_is_resent_there_before_the_probe_goes_back() {
        // Raised: the first wait is half of port_speed_idle_max_ms, then the resend at the same
        // speed answers - no fallback to the boot speed.
        let mut l = lossy(0, 1);
        l.set_timeout(Duration::from_secs(3));
        l.base_baud = Some(115_200);
        l.baud = Some(500_000);
        // A probe that declares a short max_op_ms: the floor (core §4.4) stays under the quick wait.
        l.max_op_ms = Some(1);
        let t = std::time::Instant::now();
        assert!(l.call(call()).unwrap().succeeded());
        assert_eq!((l.resends, l.speed_fallbacks), (1, 0));
        let half = u64::from(timing::PORT_SPEED_IDLE_MS / 2);
        assert!(
            t.elapsed() < Duration::from_millis(half + 500),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(l.baud, Some(500_000));
    }

    #[test]
    fn no_wait_is_shorter_than_the_core_floor() {
        // A run-like op with 1000 ms of argument time: its floor is 1000 + host_wait_add_ms (and
        // the transfer), so even the quick first wait at a raised speed is not 1.5 s.
        let mut l = lossy(0, 1);
        l.set_timeout(Duration::from_millis(400));
        l.base_baud = Some(115_200);
        l.baud = Some(500_000);
        l.arg_time.insert((2, 5), ArgTime::U32At(0));
        l.max_op_ms = Some(1);
        let mut c = call();
        c.payload = 1000u32.to_le_bytes().to_vec();
        let t = std::time::Instant::now();
        assert!(l.call(c).unwrap().succeeded());
        assert_eq!(l.resends, 1);
        // max_op_ms (1) + the argument's 1000 + host_wait_add_ms.
        let floor = Duration::from_millis(1 + 1000 + u64::from(timing::HOST_WAIT_ADD_MS));
        assert!(t.elapsed() >= floor, "{:?}", t.elapsed());
    }

    /// The time ran out while this process was stopped, and the answer had come meanwhile.
    #[test]
    fn an_answer_already_there_is_taken_after_the_deadline() {
        let mut l = link(0);
        let req = Request {
            corr: 9,
            func: 2,
            op: 5,
            session: Some(7),
            payload: Vec::new(),
        };
        l.stream.write_all(&serial_frame(&req.encode())).unwrap();
        assert!(l.wait_result(9, Duration::ZERO).unwrap().succeeded());
        // Nothing there: over at once.
        let t = std::time::Instant::now();
        assert!(matches!(
            l.wait_result(10, Duration::ZERO),
            Err(LinkError::Timeout(_))
        ));
        assert!(t.elapsed() < Duration::from_millis(300));
    }
}
