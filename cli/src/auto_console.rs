//! en: The `auto` monitor source: whatever the target talks on, read at once and merged into one
//! stream - the UART group (a serial port's / a WCH-Link CDC's `uart`, an OEP probe's
//! `fixture-uart`) and one mailbox console (dmseq, sdi or dmdata, whichever the sketch uses). RTT
//! is not looked for: on a CH32 the probe reads memory only with the hart halted, so a scan and
//! every poll stop the sketch (7-15 ms each, measured 2026-12-01); `--source rtt` still reads it.
//! What the user types goes to the path the sketch's output
//! last came from (sdi carries nothing back, so then to the UART; before any output, to the
//! UART), in order and never dropped, except at a target restart.
//!
//! On a WCH-Link the target is attached and reset only on the families whose attach overwrites a
//! register; one reader tells the mailbox framings apart by the word's shape. An OEP probe's target is not reset; its console mechanisms are tried in turn
//! (dmseq, sdi, dmdata) until one carries data.
//!
//! ja: monitor の `auto`。target が使う経路を全部同時に読み、1 本にまとめる: UART 系(serial の口 /
//! WCH-Link の CDC の uart、OEP の fixture-uart)、郵便受けの console 1 つ(dmseq / sdi / dmdata の
//! sketch が使うもの)。RTT は探さない(CH32 では hart を止めないとメモリを読めず、探すのも読むのも
//! sketch を止める。`--source rtt` では読む)。入力は sketch の出力が最後に来た経路へ送る
//! (sdi は返せないので UART。出力の前も UART)。順を保ち、落とさない(target の再起動では捨てる)。
//! WCH-Link は attach し、レジスタを壊す系列だけ reset する。郵便受けは 1 つの読み手が語の形で見分ける。OEP は reset せず、方式を順に試す。

use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use ch32rv_contract::Warning;
use ch32rv_contract::policy::MonitorSource;
use ch32rv_dmi::MailboxShape;
use serialport::SerialPort;

use crate::cmd_probe::Entry;
use crate::oep::NotOpen;
use crate::session::Session;
use crate::source::DmiSource;

/// en: How long a word that fits both dmseq and dmdata may stay before it is taken as dmseq (a
/// target waiting for an answer leaves its word; dmseq is the safer guess: answered as dmdata, a
/// dmseq target only waits, while a dmdata target answered as dmseq stops until looked at again).
/// ja: dmseq と dmdata の両方に合う語が変わらないとき、dmseq とみなすまでの時間。
const AMBIGUOUS_STAYS: Duration = Duration::from_secs(1);

/// en: Whether DATA0 has the dmdata frame's shape: bit 7 set and a count field (low 6 bits) of
/// 4..=11. ja: DATA0 が dmdata のフレームの形か(bit 7 と数の欄 4..=11)。
fn dmdata_shaped(d0: u32) -> bool {
    d0 & 0x80 != 0 && (4..=11).contains(&(d0 & 0x3f))
}

/// Unknown words in a row before an unattended mailbox is emptied (what attach / flash left).
const LEFTOVER_READS: u8 = 3;

/// What one look at the mailbox says about the sketch's console framing.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Not decided yet.
    Wait,
    /// A word no framing has (what attach / flash left) stayed: empty the mailbox.
    Clear,
    Found(MonitorSource),
}

/// en: Tells the mailbox framings apart from the words a target posts, without answering (one
/// rule for a WCH-Link and an OEP probe): sdi has bit 7 clear and a count of 1..=7, dmseq passes
/// its CRC, dmdata has a count field of 4..=11. A word that fits both dmseq and dmdata waits for
/// the next, different word, or is taken as dmseq when it stays (see [`AMBIGUOUS_STAYS`]).
/// ja: target の置いた語から郵便受けの framing を見分ける(答えない。WCH-Link と OEP で同じ規則)。
#[derive(Default)]
struct Vote {
    ambiguous: Option<(u32, u32, Instant)>,
    other_run: u8,
}

impl Vote {
    fn feed(&mut self, d0: u32, d1: u32) -> Verdict {
        let found = match ch32rv_dmi::mailbox_shape(d0, d1) {
            MailboxShape::Empty => return Verdict::Wait,
            MailboxShape::Sdi => MonitorSource::Sdi,
            MailboxShape::Dmseq if dmdata_shaped(d0) => match self.ambiguous {
                Some((a0, a1, _)) if (a0, a1) != (d0, d1) => MonitorSource::Dmseq,
                Some((_, _, since)) if since.elapsed() >= AMBIGUOUS_STAYS => MonitorSource::Dmseq,
                Some(_) => return Verdict::Wait,
                None => {
                    self.ambiguous = Some((d0, d1, Instant::now()));
                    return Verdict::Wait;
                }
            },
            MailboxShape::Dmseq => MonitorSource::Dmseq,
            MailboxShape::Dmdata => MonitorSource::Dmdata,
            MailboxShape::Other => {
                self.other_run += 1;
                if self.other_run >= LEFTOVER_READS {
                    self.other_run = 0;
                    return Verdict::Clear;
                }
                return Verdict::Wait;
            }
        };
        *self = Vote::default();
        Verdict::Found(found)
    }
}

/// Where a byte came from / goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    Uart,
    Mail,
}

/// The paths behind one `auto` monitor.
enum Kind {
    /// A serial port with no debug probe behind it (or one not to be touched): the UART only.
    Uart,
    Wch(Box<Wch>),
    Oep(Box<Oep>),
}

struct Wch {
    entry: Entry,
    speed: ch32rv_wchlink::Speed,
    chip: Option<String>,
    /// None while another ch32rv has the Link ([`Wch::hold_link`]).
    session: Option<Session>,
    /// When the Link was last looked at for another's request, or for its return.
    looked: Instant,
    away: Away,
    /// The mailbox console once its framing is known.
    mail: Option<DmiSource>,
    /// The framing being told apart while none is known.
    vote: Vote,
    /// dmseq restarts seen.
    restarts: u64,
    /// When DMSTATUS was last looked at for a reset.
    reset_checked: Instant,
    /// `allresumeack` was set by our resume request, so its falling means a reset.
    armed: bool,
}

/// The time without the Link.
#[derive(Default)]
struct Away {
    since: Option<Instant>,
    /// The user has been told.
    said: bool,
    /// Since when the Link, free again, could not be attached through.
    failing: Option<Instant>,
}

/// How often the monitor looks whether another ch32rv asks for the Link, or has let go of it.
const LINK_CHECK: Duration = Duration::from_millis(50);
/// An upload is over by then: a longer pause of the console is said.
const SAY_AWAY_AFTER: Duration = Duration::from_secs(4);
/// How long the attach after another's use may fail (the target restarting, the Link coming back).
const ATTACH_AGAIN_WITHIN: Duration = Duration::from_secs(10);

/// DMSTATUS `allresumeack`.
const ALLRESUMEACK: u32 = 1 << 17;

/// en: Set `allresumeack` by halting the hart for a moment and resuming it (WCH's Debug Module
/// acks no resume request to a hart already running, measured on a CH32V307), so that a reset
/// shows as its falling. Whether it is set now. The mailbox is untouched by a halt.
/// ja: hart を一瞬止めて走らせ、`allresumeack` を立てる(WCH の DM は走っている hart への resume を
/// ack しない。V307 で実測)。立ったかを返す。止めても郵便受けは変わらない。
fn arm_restart_watch(session: &mut Session) -> bool {
    let _ = session.dm().halt();
    let _ = session.dm().resume();
    session.dm().dmstatus().is_ok_and(|s| s & ALLRESUMEACK != 0)
}

/// en: How often a WCH-Link target's DMSTATUS is read for `anyhavereset`: a sketch that restarts
/// itself (and may come up with another console) is seen within this.
/// ja: WCH-Link の target の DMSTATUS の `anyhavereset` を見る間隔(sketch の再起動に気づく)。
const RESET_CHECK: Duration = Duration::from_millis(50);
/// DMSTATUS `anyhavereset`.
const ANYHAVERESET: u32 = 1 << 18;
/// en: How long an OEP console that was decided may stay silent before the mechanisms are tried
/// again (an OEP target's restart is not seen otherwise; a sketch that now uses another console
/// would leave the decided one silent).
/// ja: 決まった OEP の console が黙ってよい時間。過ぎたら方式を試し直す(OEP では target の再起動が
/// 見えないため)。
const OEP_QUIET: Duration = Duration::from_secs(5);

struct Oep {
    addr: crate::oep::OepAddr,
    chip: Option<String>,
    speed: Option<u32>,
    fixture: Option<crate::oep::ConsoleSession>,
    /// The console, once the framing is known, and which one it is.
    mail: Option<(crate::oep::ConsoleSession, MonitorSource)>,
    /// When the console last carried data.
    heard: Instant,
    /// en: The framing being told apart on a thread of its own (reading the mailbox, then
    /// opening the console): done in the round, an open held the fixture UART back (3.2 s of a
    /// CH32V203's lines came out at once, 2026-11-30). ja: 別 thread で見分けて console を開く。
    finding: Option<Finding>,
    /// The user has been told that another session holds the probe.
    held_said: bool,
}

/// A framing being told apart: its answer, and the flag that stops it.
struct Finding {
    rx: Receiver<Result<(crate::oep::ConsoleSession, MonitorSource), NotOpen>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Finding {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// en: Read the target's mailbox through the probe until the framing is known (see [`Vote`]),
/// then open the probe's console with it, on a thread of its own.
/// ja: 郵便受けを読んで framing を決め(別 thread)、その方式で console を開く。
fn find_console(addr: &crate::oep::OepAddr, chip: Option<&str>, speed: Option<u32>) -> Finding {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let addr = addr.clone();
    let chip = chip.map(str::to_owned);
    std::thread::spawn(move || {
        let found = (|| {
            let mut peek = crate::oep::MailboxPeek::open(&addr, chip.as_deref(), speed)?;
            let mut vote = Vote::default();
            let source = loop {
                if flag.load(Ordering::Relaxed) {
                    return Err(NotOpen::from("stopped"));
                }
                let (d0, d1) = peek.words()?;
                match vote.feed(d0, d1) {
                    Verdict::Found(src) => break src,
                    Verdict::Clear => peek.clear(),
                    Verdict::Wait => std::thread::sleep(Duration::from_millis(5)),
                }
            };
            drop(peek);
            let mech = match source {
                MonitorSource::Sdi => ch32rv_oep::stream::Mechanism::Sdi,
                MonitorSource::Dmdata => ch32rv_oep::stream::Mechanism::Dmdata,
                _ => ch32rv_oep::stream::Mechanism::Dmseq,
            };
            let s = crate::oep::ConsoleSession::open(
                &addr,
                crate::oep::StreamWanted::Console(mech),
                chip.as_deref(),
                speed,
            )?;
            Ok((s, source))
        })();
        let _ = tx.send(found);
    });
    Finding { rx, stop }
}

pub(crate) struct Auto {
    kind: Kind,
    /// What did not arrive, not yet taken by the monitor ([`Auto::take_losses`]).
    losses: Vec<(&'static str, String)>,
    uart: Option<Box<dyn SerialPort>>,
    /// The path the sketch's output last came from (None: nothing yet).
    last: Option<Path>,
    q_uart: Vec<u8>,
    q_mail: Vec<u8>,
    /// The status line last said.
    said: String,
    /// Lines for the user, given out with the next poll.
    notes: Vec<u8>,
    /// The path that gave out the last bytes, and whether they ended a line.
    out_path: Option<usize>,
    at_line_start: bool,
    /// Each path's output, merged a line at a time (uart, mailbox).
    lines: [Lines; 2],
    pub(crate) warnings: Vec<Warning>,
}

/// en: How long a path's unfinished line (a prompt, say) waits for the rest before it is given
/// out as it is.
/// ja: 経路の途中の行(プロンプトなど)が続きを待つ時間。過ぎたらそのまま出す。
const LINE_WAIT: Duration = Duration::from_millis(150);
/// en: The longest an unfinished line is held even while it keeps growing.
/// ja: 伸び続けていても、途中の行を持つのはここまで。
const LINE_HOLD_MAX: Duration = Duration::from_secs(1);

/// en: One path's output, given out a line at a time so that two paths do not cut into each
/// other's lines (measured: a DMSeq and a UART line of one TICK came out interleaved).
/// ja: 1 つの経路の出力を行ごとに出す(2 つの経路の行が混ざらないように)。
#[derive(Default)]
struct Lines {
    buf: Vec<u8>,
    /// When the unfinished line began, and when it last grew.
    since: Option<Instant>,
    grew: Option<Instant>,
}

impl Lines {
    fn push(&mut self, data: &[u8], out: &mut Vec<u8>) {
        if data.is_empty() {
            return;
        }
        self.buf.extend_from_slice(data);
        if let Some(i) = self.buf.iter().rposition(|&b| b == b'\n') {
            out.extend(self.buf.drain(..=i));
            self.since = None;
            self.grew = None;
        }
        if !self.buf.is_empty() {
            // en: A slow path (dmdata: 7 bytes a round trip, the sketch printing a prefix and the
            // text apart) keeps a line growing for longer than a fixed wait: it is held while it
            // grows (measured: a UART line cut into a DMDATA one on a CH32V307 with a fixed 100 ms).
            // ja: 遅い経路は行が長く伸びるので、伸びている間は持つ(V307 の DMDATA で固定 100 ms
            // のとき UART の行が割り込んだ)。
            self.since.get_or_insert_with(Instant::now);
            self.grew = Some(Instant::now());
        }
    }

    /// Move the held line's clocks forward by `d` (time in which it could not grow).
    fn postpone(&mut self, d: Duration) {
        self.since = self.since.map(|t| t + d);
        self.grew = self.grew.map(|t| t + d);
    }

    fn flush_old(&mut self, out: &mut Vec<u8>) {
        let quiet = self.grew.is_some_and(|t| t.elapsed() >= LINE_WAIT);
        let long = self.since.is_some_and(|t| t.elapsed() >= LINE_HOLD_MAX);
        if quiet || long {
            out.append(&mut self.buf);
            self.since = None;
            self.grew = None;
        }
    }
}

pub(crate) fn note(text: &str) -> Vec<u8> {
    format!("\r\n[ch32rv monitor] {text}\r\n").into_bytes()
}

impl Auto {
    /// en: Only a serial port (no debug probe): `uart` as it is.
    /// ja: serial の口だけ(debug の probe なし)。
    pub(crate) fn open_uart(port: Box<dyn SerialPort>) -> Self {
        let mut a = Auto::new(Kind::Uart, Some(port));
        a.say();
        a
    }

    /// en: A probe's serial port whose debug paths could not be opened (`why`): the UART alone,
    /// with a warning line naming the cause, rather than no monitor at all (measured: a Linux
    /// host without the udev rules failed the whole OPEN on the WCH-Link's USB access).
    /// ja: デバッグの経路が開けなかった probe の serial の口。開かないよりも、UART だけで開き、
    /// 原因を warning の行で言う(udev のルールの無い Linux で、Link の USB が開けず OPEN ごと
    /// 失敗した実例)。
    pub(crate) fn open_uart_only(port: Box<dyn SerialPort>, why: &str) -> Self {
        let mut a = Auto::open_uart(port);
        a.notes.extend(note(&format!(
            "warning: reading the UART only; the debug paths did not open: {why}"
        )));
        a
    }

    /// en: A WCH-Link: its CDC (`uart`, if it has one), then attach, empty the mailbox, and reset
    /// only on the families whose attach overwrites a register. The CDC is opened first so that the sketch's first lines are not missed.
    /// ja: WCH-Link。CDC(あれば)を先に開き、attach → 郵便受けを空に →(レジスタを壊す系列だけ)reset。
    pub(crate) fn open_wch(
        entry: &Entry,
        port: Option<Box<dyn SerialPort>>,
        speed: ch32rv_wchlink::Speed,
        lock_timeout: Duration,
        chip: Option<&str>,
    ) -> Result<Self, String> {
        // en: What the LinkE kept while nobody read its CDC is not the sketch's output now: lines
        // of a sketch written over earlier, and bytes of the flash's boot came out at the open
        // ("gap 9 loops 1261078 alive 1" of the sketch before, "H\u{fffd}A\u{fffd}", CH32V307,
        // 2026-12-01; the reset on every open used to hide it). A change of line rate makes the
        // LinkE drop what it holds (see `monitor sdi off`); the OS's buffer is emptied after it.
        // ja: 誰も CDC を読んでいない間に LinkE が溜めた分は、今の sketch の出力ではない(前の
        // sketch の行や書き込み時のバイトが開いた直後に出た)。line rate を一度変えると LinkE は
        // 溜めた分を捨てる。そのあと OS の buffer も空にする。
        let mut port = port;
        if let Some(p) = port.as_mut()
            && let Ok(baud) = p.baud_rate()
        {
            let other = if baud == 9600 { 115_200 } else { 9600 };
            if p.set_baud_rate(other).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
                let _ = p.set_baud_rate(baud);
            }
            let _ = p.clear(serialport::ClearBuffer::Input);
        }
        crate::oep::link_no_longer_asked();
        let mut warnings = Vec::new();
        let wch = crate::oep::OepAddr::Wch(crate::broker::BrokerTarget::wch(entry));
        // en: A gdb session holds the Link: no use waiting `--lock-timeout` for it. In use for this
        // or another reason, the monitor opens all the same and takes the Link when it is free.
        // ja: gdb が持っていれば `--lock-timeout` は待たない。使用中なら、開いておいて空いたら使う。
        let opened = match crate::oep::gdb_holder(&wch) {
            Some(pid) => Err(NotOpen::Busy(crate::oep::gdb_busy_text(&pid))),
            None => attach_wch(
                entry,
                speed,
                lock_timeout,
                chip,
                port.as_mut(),
                &mut warnings,
            ),
        };
        let now = Instant::now();
        let (session, armed, busy) = match opened {
            Ok((s, armed)) => (Some(s), armed, None),
            Err(NotOpen::Busy(why)) => (None, false, Some(why)),
            Err(NotOpen::Failed(why)) => return Err(why),
        };
        let mut a = Auto::new(
            Kind::Wch(Box::new(Wch {
                entry: entry.clone(),
                speed,
                chip: chip.map(str::to_owned),
                session,
                looked: now,
                away: Away {
                    since: busy.is_some().then_some(now),
                    said: busy.is_some(),
                    failing: None,
                },
                mail: None,
                vote: Vote::default(),
                restarts: 0,
                reset_checked: now,
                armed,
            })),
            port,
        );
        a.warnings = warnings;
        a.say();
        if let Some(why) = busy {
            let meanwhile = if a.uart.is_some() {
                " (the UART is read meanwhile)"
            } else {
                ""
            };
            a.notes.extend(note(&format!(
                "link-in-use: {why}; the debug console is read when it is done{meanwhile}"
            )));
        }
        Ok(a)
    }

    /// en: An OEP probe: its fixture UART when the port's labels give one, and the console whose
    /// framing the mailbox shows (read without answering, then opened). The target is not reset
    /// (an OEP attach changes nothing on it). A probe that cannot be reached is an error: with
    /// neither path there is nothing to read (it opened all the same, and stayed silent).
    /// ja: OEP の probe。口のラベルに rx/tx があれば fixture の UART、console は郵便受けの形で方式を
    /// 決めて開く(読むだけで答えない)。reset しない。probe に届かなければ error(どちらの経路も無いまま
    /// 開いて、黙っていた)。
    pub(crate) fn open_oep(
        addr: &crate::oep::OepAddr,
        chip: Option<&str>,
        speed: Option<u32>,
        baud: u32,
    ) -> Result<Self, NotOpen> {
        crate::oep::monitor_reaches(addr)?;
        let fixture = match crate::oep::ConsoleSession::open(
            addr,
            crate::oep::StreamWanted::FixtureUart(baud),
            chip,
            speed,
        ) {
            Ok(f) => Some(f),
            // Taken between the two.
            Err(e @ NotOpen::Busy(_)) => return Err(e),
            // No pins labelled for it, or no such interface.
            Err(NotOpen::Failed(_)) => None,
        };
        let oep = Oep {
            addr: addr.clone(),
            chip: chip.map(str::to_owned),
            speed,
            fixture,
            mail: None,
            heard: Instant::now(),
            finding: Some(find_console(addr, chip, speed)),
            held_said: false,
        };
        let mut a = Auto::new(Kind::Oep(Box::new(oep)), None);
        a.say();
        Ok(a)
    }

    fn new(kind: Kind, uart: Option<Box<dyn SerialPort>>) -> Self {
        Auto {
            kind,
            losses: Vec::new(),
            uart,
            last: None,
            q_uart: Vec::new(),
            q_mail: Vec::new(),
            said: String::new(),
            notes: Vec::new(),
            lines: Default::default(),
            out_path: None,
            at_line_start: true,
            warnings: Vec::new(),
        }
    }

    /// en: The paths open now, as the status line names them.
    /// ja: 今開いている経路(状態の行の名前)。
    pub(crate) fn status(&self) -> (String, Option<String>) {
        let mut parts: Vec<String> = Vec::new();
        let mut looking: Vec<&str> = Vec::new();
        match &self.kind {
            Kind::Uart => parts.push("uart".to_owned()),
            Kind::Wch(w) => {
                if self.uart.is_some() {
                    parts.push("uart".to_owned());
                }
                match &w.mail {
                    Some(m) => parts.push(m.name().to_owned()),
                    None => looking.push("dmseq / sdi / dmdata"),
                }
            }
            Kind::Oep(o) => {
                if o.fixture.is_some() {
                    parts.push("fixture-uart".to_owned());
                }
                match &o.mail {
                    Some((_, src)) => parts.push(src.as_str().to_owned()),
                    None => looking.push("dmseq / sdi / dmdata"),
                }
            }
        }
        let read = if parts.is_empty() {
            "auto: (nothing yet)".to_owned()
        } else {
            format!("auto: {}", parts.join(" + "))
        };
        let looking =
            (!looking.is_empty()).then(|| format!("; looking for {}", looking.join(", ")));
        (read, looking)
    }

    /// Queue the status line when it changed.
    /// en: The first line only, right after the open, with what is still looked for: it shows that
    /// `auto` is in effect. Later finds, given-up searches and restarts are not said: `auto` does
    /// not tell its paths apart, and a path's output in the window already shows it is read.
    /// Problems come as warnings.
    /// ja: 開いた直後の 1 行だけ(探しているものも添える)。`auto` が効いていることが分かる。その後の
    /// 見つかった・探すのをやめた・再起動は言わない(経路を区別しない作りで、出力が見えれば読めている)。
    /// 問題は warning で知らせる。
    fn say(&mut self) {
        if self.said.is_empty() {
            let (read, looking) = self.status();
            self.notes
                .extend(note(&format!("{read}{}", looking.unwrap_or_default())));
            self.said = read;
        }
    }

    /// en: What the user typed: to the path the output last came from (the UART before any).
    /// ja: 入力。出力が最後に来た経路へ(何も来ていなければ UART)。
    pub(crate) fn input(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let q = match self.last {
            Some(Path::Mail) => &mut self.q_mail,
            Some(Path::Uart) | None => &mut self.q_uart,
        };
        q.extend_from_slice(data);
    }

    /// A target restart: what was typed and not yet sent is dropped.
    fn restarted(&mut self) {
        self.q_uart.clear();
        self.q_mail.clear();
        self.last = None;
    }

    /// The UART's line settings, as the IDE changes them.
    pub(crate) fn set_line(&mut self, baud: u32, dtr: bool, rts: bool) -> Result<(), String> {
        if let Some(p) = self.uart.as_mut() {
            let _ = p.set_baud_rate(baud);
            let _ = p.write_data_terminal_ready(dtr);
            let _ = p.write_request_to_send(rts);
        }
        if let Kind::Oep(o) = &mut self.kind
            && let Some(f) = o.fixture.as_mut()
        {
            f.set_baud(baud)?;
        }
        Ok(())
    }

    /// What of the target's output did not arrive, on any path ([`crate::source::Losses`]).
    pub(crate) fn take_losses(&mut self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.losses)
    }

    /// en: One round over every path: send what is queued, read what came. The bytes returned are
    /// the target's output, merged, and the status lines.
    /// ja: 全経路を 1 周: 溜まった入力を送り、来たものを読む。返すのは target の出力と状態の行。
    pub(crate) fn poll(&mut self) -> Result<Vec<u8>, String> {
        let mut out = std::mem::take(&mut self.notes);
        if !out.is_empty() {
            // A note ends its own line.
            self.at_line_start = true;
            self.out_path = None;
        }
        let mut from_uart = Vec::new();
        // The UART group.
        if let Some(p) = self.uart.as_mut() {
            if !self.q_uart.is_empty() {
                p.write_all(&self.q_uart)
                    .map_err(|e| format!("serial port write failed: {e}"))?;
                self.q_uart.clear();
            }
            let mut buf = [0u8; 512];
            match p.read(&mut buf) {
                Ok(n) if n > 0 => {
                    from_uart.extend_from_slice(&buf[..n]);
                    self.last = Some(Path::Uart);
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(format!("serial port read failed: {e}")),
            }
        }
        let round = Instant::now();
        let got = match &mut self.kind {
            Kind::Uart => Got::default(),
            Kind::Wch(w) => match w.poll(&mut self.q_mail) {
                // The Link did not come back after another's use: the UART still reads.
                Err(why) if w.session.is_none() && self.uart.is_some() => {
                    self.kind = Kind::Uart;
                    self.notes.extend(note(&format!(
                        "warning: reading the UART only from here; the debug paths did not open again: {why}"
                    )));
                    Got::default()
                }
                r => r?,
            },
            Kind::Oep(o) => o.poll(&mut self.q_uart, &mut self.q_mail)?,
        };
        // en: A long round (a slow transfer) is time in which no path could grow its line: it
        // does not count toward a held line's wait (measured: a DMDATA and an SDI line were cut by
        // a UART one right after a long round on a CH32V307).
        // ja: 長い 1 周の間は、どの経路も行を伸ばせない。その分は持っている行の待ちに数えない。
        let took = round.elapsed();
        if took >= Duration::from_millis(20) {
            for l in &mut self.lines {
                l.postpone(took);
            }
        }
        if got.restarted {
            self.restarted();
        }
        for (path, bytes) in [(Path::Uart, got.uart), (Path::Mail, got.mail)] {
            let merged = if path == Path::Uart {
                // The WCH-Link's CDC and an OEP fixture UART are one path.
                from_uart.extend_from_slice(&bytes);
                &from_uart
            } else {
                &bytes
            };
            let mut whole = Vec::new();
            self.lines[path as usize].push(merged, &mut whole);
            self.emit(path as usize, &whole, &mut out);
            if !merged.is_empty() {
                // sdi carries nothing back: its output leaves the UART the way back.
                self.last = Some(if path == Path::Mail && got.mail_is_sdi {
                    Path::Uart
                } else {
                    path
                });
            }
        }
        // en: With no UART to send to (an OEP port without rx / tx labels, a Link without a CDC),
        // what was typed before any output waits for the first path that can take it.
        // ja: UART が無いとき、出力の前に打った分は、受け取れる最初の経路を待つ。
        if !self.has_uart() && !self.q_uart.is_empty() && self.last == Some(Path::Mail) {
            self.q_mail.append(&mut self.q_uart);
        }
        self.losses.extend(got.losses);
        for (code, msg) in got.notices {
            self.notes.extend(note(&format!("{code}: {msg}")));
        }
        for i in 0..self.lines.len() {
            let mut part = Vec::new();
            self.lines[i].flush_old(&mut part);
            self.emit(i, &part, &mut out);
        }
        self.say();
        if !self.notes.is_empty() {
            out.append(&mut self.notes);
            self.at_line_start = true;
            self.out_path = None;
        }
        Ok(out)
    }

    /// en: Give out a path's bytes; when the last bytes out were another path's unfinished line
    /// (held past its wait), start a new line first so the two do not share one.
    /// ja: 経路の出力を出す。直前に別の経路の途中の行を出していたら、先に改行する。
    fn emit(&mut self, path: usize, data: &[u8], out: &mut Vec<u8>) {
        if data.is_empty() {
            return;
        }
        if !self.at_line_start && self.out_path != Some(path) {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(data);
        self.out_path = Some(path);
        self.at_line_start = data.ends_with(b"\n");
    }

    fn has_uart(&self) -> bool {
        self.uart.is_some() || matches!(&self.kind, Kind::Oep(o) if o.fixture.is_some())
    }

    /// How long to wait after a round in which nothing came.
    pub(crate) fn idle(&self) -> Duration {
        Duration::from_millis(2)
    }
}

/// What one round over the debug paths brought.
#[derive(Default)]
struct Got {
    /// What of the target's output did not arrive.
    losses: Vec<(&'static str, String)>,
    uart: Vec<u8>,
    mail: Vec<u8>,
    mail_is_sdi: bool,
    restarted: bool,
    notices: Vec<(&'static str, String)>,
}

/// en: After the reset of a CH32H417 running a V5F build, core 1 runs the sketch and core 0 waits:
/// the session follows core 1 (memory reads through core 0 return the console's words there).
/// ja: V5F のビルドの H417 は reset の後 core 1 が sketch を走らせる。session を core 1 に向ける。
fn follow_running_hart(session: &mut Session) {
    if session.attach.family_byte != 0xc6 {
        return;
    }
    std::thread::sleep(Duration::from_millis(50));
    let family = session.attach.family_byte;
    let ran = crate::session::harts_that_ran(session.link(), family);
    if ran[1] {
        let _ = session.select_core(1);
    }
}

/// en: Attach for the `auto` monitor: empty the mailbox of what is no frame, reset only on the
/// families whose attach overwrites a register (`port`: the CDC, emptied before that reset), and
/// watch for restarts. The session, and whether `allresumeack` was set for the watch.
/// ja: `auto` の monitor のための attach。フレームでない語を消し、レジスタを壊す系列だけ reset し、
/// 再起動を見張る。
fn attach_wch(
    entry: &Entry,
    speed: ch32rv_wchlink::Speed,
    lock_timeout: Duration,
    chip: Option<&str>,
    port: Option<&mut Box<dyn SerialPort>>,
    warnings: &mut Vec<Warning>,
) -> Result<(Session, bool), NotOpen> {
    let mut session = Session::attach(
        entry,
        speed,
        Duration::from_millis(1000),
        lock_timeout,
        chip,
        None,
        warnings,
    )?;
    // en: A word attach left in DATA0 would keep an SDI_Printf target waiting and make a dmdata
    // target read input nobody typed; 0 is silence to all three framings. A frame the running
    // sketch has posted is left for the reader: cleared, a dmseq frame came out again with a
    // piece of the line before it ("gap gap 1 ...", CH32V307, 2026-12-01).
    // ja: attach が DATA0 に残した語は消す(0 はどの framing にも無音)。走っているスケッチが置いた
    // フレームは読み手に残す(消すと dmseq で前の行のかけらが付いた)。
    let (d0, d1) = session
        .dm()
        .mailbox_words()
        .map_err(|e| NotOpen::Failed(format!("reading the target's debug mailbox failed: {e}")))?;
    if matches!(
        ch32rv_dmi::mailbox_shape(d0, d1),
        ch32rv_dmi::MailboxShape::Other
    ) {
        session.dm().dmdata_clear().map_err(|e| {
            NotOpen::Failed(format!("reading the target's debug mailbox failed: {e}"))
        })?;
    }
    // en: Reset only when the attach overwrote a register the running sketch cannot survive
    // (CH32V103 s1, CH32V205 / M030 s0, CH32H417 a0): opening a monitor should not restart the
    // sketch (it did, on every open, measured on a CH32V307: its millis() started from 0).
    // The clock the attach may have reprogrammed is put back by ArduinoCore-CH32RV itself,
    // within a millisecond (its SysTick handler re-runs SystemInit when the clock is not its
    // own). What the UART had before a reset is not the restarted sketch's (cleared before
    // it: after it, the sketch's first byte may already be in).
    // ja: attach が走っているスケッチの耐えられないレジスタを上書きしたときだけ reset する
    // (V103 の s1、V205 / M030 の s0、H417 の a0)。モニタを開いただけでスケッチを再起動しない
    // (以前は毎回 reset し、V307 で millis() が 0 から始まった)。attach が変えたかもしれない
    // クロックは、ArduinoCore-CH32RV が自分で 1 ms 以内に戻す(SysTick の割り込みが SystemInit を
    // やり直す)。
    let must_reset = warnings.iter().any(|w| {
        matches!(
            w.code.as_str(),
            "attach-corrupts-register" | "attach-may-corrupt-register"
        )
    });
    if must_reset {
        if let Some(p) = port {
            let _ = p.clear(serialport::ClearBuffer::Input);
        }
        crate::cmd_flash::soft_reset_and_run(&mut session).map_err(NotOpen::Failed)?;
    }
    follow_running_hart(&mut session);
    let armed = arm_restart_watch(&mut session);
    // The attach's own warnings (re-clocking, corrupted registers) no longer apply.
    warnings.retain(|w| {
        !matches!(
            w.code.as_str(),
            "attach-reclocks-target" | "attach-corrupts-register" | "attach-may-corrupt-register"
        )
    });
    Ok((session, armed))
}

impl Wch {
    /// en: Let go of the Link when another ch32rv asks for it (an upload, a debugger, another
    /// monitor), and attach again once it is free. An error: free, but no attach within
    /// [`ATTACH_AGAIN_WITHIN`].
    /// ja: ほかの ch32rv(書き込み・debugger・別の monitor)に頼まれたら Link を手放し、空いたらまた
    /// attach する。空いたのに attach できないまま時間が過ぎたらエラー。
    fn hold_link(&mut self, notices: &mut Vec<(&'static str, String)>) -> Result<(), String> {
        if self.looked.elapsed() < LINK_CHECK {
            return Ok(());
        }
        self.looked = Instant::now();
        let wanted = ch32rv_usb::DeviceLock::wanted(&self.entry.lock_key());
        if self.session.is_some() {
            if wanted {
                self.session = None;
                self.mail = None;
                self.vote = Vote::default();
                self.away = Away {
                    since: Some(Instant::now()),
                    ..Away::default()
                };
            }
            return Ok(());
        }
        if wanted {
            self.away.failing = None;
        } else {
            match attach_wch(
                &self.entry,
                self.speed,
                Duration::ZERO,
                self.chip.as_deref(),
                None,
                &mut Vec::new(),
            ) {
                Ok((session, armed)) => {
                    self.session = Some(session);
                    self.armed = armed;
                    self.reset_checked = Instant::now();
                    self.away = Away::default();
                    return Ok(());
                }
                Err(NotOpen::Busy(_)) => self.away.failing = None,
                Err(NotOpen::Failed(why)) => {
                    let since = *self.away.failing.get_or_insert_with(Instant::now);
                    if since.elapsed() >= ATTACH_AGAIN_WITHIN {
                        return Err(why);
                    }
                    // The Link may have come back at another address (its firmware was updated).
                    let key = self.entry.lock_key();
                    if let Some(e) = crate::cmd_probe::wch_devices()
                        .ok()
                        .and_then(|l| l.into_iter().find(|e| e.lock_key() == key))
                    {
                        self.entry = e;
                    }
                    self.looked = Instant::now() + Duration::from_millis(300);
                }
            }
        }
        if !self.away.said
            && self
                .away
                .since
                .is_some_and(|t| t.elapsed() >= SAY_AWAY_AFTER)
        {
            self.away.said = true;
            notices.push((
                "link-in-use",
                "another ch32rv (an upload, a debugger or a monitor) is using the WCH-Link; the debug console goes on when it is done".to_owned(),
            ));
        }
        Ok(())
    }

    fn poll(&mut self, q_mail: &mut Vec<u8>) -> Result<Got, String> {
        let mut got = Got::default();
        self.hold_link(&mut got.notices)?;
        let Some(session) = self.session.as_mut() else {
            return Ok(got);
        };
        // en: A reset of any kind (the sketch restarting itself, the board's button) latches
        // `anyhavereset`: the sketch may now use another console, so it is decided again, and what
        // was typed and not sent is dropped.
        // ja: どんな reset でも `anyhavereset` が立つ。console を決め直し、送っていない入力を捨てる。
        if self.reset_checked.elapsed() >= RESET_CHECK {
            self.reset_checked = Instant::now();
            let status = session
                .dm()
                .dmstatus()
                .map_err(|e| format!("reading the target's debug status (DMSTATUS) failed: {e}"))?;
            // en: WCH's Debug Module does not latch `anyhavereset` for a sketch's own restart
            // (CH32RV.restart(), measured on a CH32V307: DMSTATUS 0x00030c82 -> 0x00000c82), but
            // the reset clears `allresumeack`, which a resume request sets again: armed that way,
            // its falling is the restart.
            // ja: WCH の DM は sketch 自身の再起動で `anyhavereset` を立てない(V307 で実測)が、
            // reset で `allresumeack` が落ちる。resume 要求で立て直しておき、落ちたら再起動とする。
            let resumeack_fell = self.armed && status & ALLRESUMEACK == 0;
            if status & ANYHAVERESET != 0 || resumeack_fell {
                let _ = session.dm().ack_have_reset();
                // The ack selects hart 0: follow the sketch's hart again (H417).
                follow_running_hart(session);
                self.armed = arm_restart_watch(session);
                self.mail = None;
                self.vote = Vote::default();
                got.restarted = true;
            }
        }
        match &mut self.mail {
            None => {
                let (d0, d1) = session
                    .dm()
                    .mailbox_words()
                    .map_err(|e| format!("reading the target's debug mailbox failed: {e}"))?;
                let source = match self.vote.feed(d0, d1) {
                    Verdict::Found(src) => Some(src),
                    Verdict::Clear => {
                        // Clears only a word that is no framing's.
                        let _ = session.dm().sdi_prepare();
                        None
                    }
                    Verdict::Wait => None,
                };
                if let Some(source) = source {
                    // dmdata: no clearing here (the frame just seen is the sketch's output).
                    self.mail = Some(if source == MonitorSource::Dmdata {
                        DmiSource::Dmdata
                    } else {
                        DmiSource::open(session, source, &mut Vec::new()).map_err(|e| {
                            format!(
                                "opening the target's {} console failed: {e}",
                                source.as_str()
                            )
                        })?
                    });
                }
            }
            Some(m) => {
                let is_sdi = m.name() == "sdi";
                let mut none = Vec::new();
                let q = if is_sdi { &mut none } else { q_mail };
                got.mail = m
                    .poll(session, q)
                    .map_err(|e| format!("{} failed: {e}", m.name()))?;
                got.mail_is_sdi = is_sdi;
                // A framing that turns out not to be this sketch's: look again.
                let notices = m.take_notices();
                got.losses.extend(
                    notices
                        .iter()
                        .filter(|(c, _)| c.starts_with("output-"))
                        .cloned(),
                );
                if notices
                    .iter()
                    .any(|(code, _)| code.ends_with("-no-console"))
                {
                    self.mail = None;
                } else if m.restarts() > self.restarts {
                    self.restarts = m.restarts();
                    got.restarted = true;
                }
            }
        }
        Ok(got)
    }
}

impl Oep {
    fn poll(&mut self, q_uart: &mut Vec<u8>, q_mail: &mut Vec<u8>) -> Result<Got, String> {
        let mut got = Got::default();
        if let Some(f) = self.fixture.as_mut() {
            if !q_uart.is_empty() {
                let n = f.write(q_uart)?;
                q_uart.drain(..n.min(q_uart.len()));
            }
            got.uart = f.poll()?;
            got.losses.extend(f.take_losses(false));
        }
        if let Some(f) = &self.finding {
            match f.rx.try_recv() {
                Ok(Ok(found)) => {
                    self.mail = Some(found);
                    self.heard = Instant::now();
                    self.finding = None;
                    self.held_said = false;
                }
                // en: Another session took the probe while no path of ours was open: say so once,
                // and go on looking. ja: こちらの経路が 1 つも開いていない間に取られた。一度だけ
                // 言って、探し続ける。
                Ok(Err(NotOpen::Busy(why))) => {
                    if !self.held_said {
                        self.held_said = true;
                        got.notices.push((
                            "probe-in-use",
                            format!("{why}; the console is read when it lets go"),
                        ));
                    }
                    self.finding = Some(find_console(&self.addr, self.chip.as_deref(), self.speed));
                }
                Ok(Err(NotOpen::Failed(e))) => {
                    got.notices.push(("console-not-found", e));
                    self.finding = None;
                }
                Err(TryRecvError::Disconnected) => self.finding = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some((m, src)) = self.mail.as_mut() {
            let is_sdi = *src == MonitorSource::Sdi;
            if !is_sdi && !q_mail.is_empty() {
                let n = m.write(q_mail)?;
                q_mail.drain(..n.min(q_mail.len()));
            }
            got.mail = m.poll()?;
            got.losses.extend(m.take_losses(false));
            got.mail_is_sdi = is_sdi;
            if !got.mail.is_empty() {
                self.heard = Instant::now();
            }
        }
        if self.mail.is_some() && self.heard.elapsed() >= OEP_QUIET {
            // Silent too long: the sketch may have restarted with another console.
            self.mail = None;
            self.finding = Some(find_console(&self.addr, self.chip.as_deref(), self.speed));
        }
        Ok(got)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dmseq target word (S / A / SYN as given), with its CRC.
    fn dmseq_word(status: u8, payload: &[u8]) -> (u32, u32) {
        let mut b = [0u8; 8];
        b[0] = 0x80 | status | payload.len() as u8;
        b[1..1 + payload.len()].copy_from_slice(payload);
        b[1 + payload.len()] = ch32rv_dmi::dmseq::crc8(&b[..1 + payload.len()]);
        (
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        )
    }

    #[test]
    fn each_framing_is_told_from_one_word() {
        assert_eq!(
            Vote::default().feed(0x0063_6202, 0),
            Verdict::Found(MonitorSource::Sdi)
        );
        // An empty SYN frame (S = 0, A = 1): bit 3 and bit 4 set, so not dmdata-shaped.
        let (d0, d1) = dmseq_word(0x18, &[]);
        assert_eq!(
            Vote::default().feed(d0, d1),
            Verdict::Found(MonitorSource::Dmseq)
        );
        // dmdata's empty invitation.
        assert_eq!(
            Vote::default().feed(0x84, 0),
            Verdict::Found(MonitorSource::Dmdata)
        );
        assert_eq!(Vote::default().feed(0, 0), Verdict::Wait);
    }

    #[test]
    fn a_word_fitting_dmseq_and_dmdata_waits_for_the_next() {
        // S = A = SYN = 0 and N = 4: a valid dmseq frame whose low 6 bits read as a dmdata count.
        let (d0, d1) = dmseq_word(0, b"tick");
        assert!(dmdata_shaped(d0));
        let mut v = Vote::default();
        assert_eq!(v.feed(d0, d1), Verdict::Wait);
        assert_eq!(
            v.feed(d0, d1),
            Verdict::Wait,
            "the same word decides nothing"
        );
        let (e0, e1) = dmseq_word(0x20, b" 1");
        assert_eq!(v.feed(e0, e1), Verdict::Found(MonitorSource::Dmseq));
    }

    #[test]
    fn a_leftover_word_is_cleared_after_three_reads() {
        let mut v = Vote::default();
        assert_eq!(v.feed(0xe339_e339, 0x1fff_f7f0), Verdict::Wait);
        assert_eq!(v.feed(0xe339_e339, 0x1fff_f7f0), Verdict::Wait);
        assert_eq!(v.feed(0xe339_e339, 0x1fff_f7f0), Verdict::Clear);
    }
}
