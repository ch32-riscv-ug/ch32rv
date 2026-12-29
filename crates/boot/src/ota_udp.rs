//! en: ArduinoCore-CH32RV's UDP upload ("CHO1"): the running sketch takes an image into the free
//! part of its flash, checks it and restarts into it. The host drives; every request is answered,
//! and one that got no answer is sent again. Little endian, one UDP socket for a whole upload.
//!
//! ```text
//! request "CHO1" op tag ...          answer "CHO1" op|0x80 tag status ...
//! 0 HELLO                            capacity u32, flags u8 (1: password), name\0, series/part\0,
//!                                    then as far as the board's core goes: start u32, limit u32,
//!                                    len u32, crc u32, state u8, rollback u8, window u8
//! 1 BEGIN size crc32 sha256 [mac]    NEED_AUTH nonce[32], or OK next-offset u32
//! 2 DATA  offset u32, 1..1024 bytes  OK next-offset u32
//! 3 END                              OK: restarts about 300 ms later
//! ```
//!
//! ja: ArduinoCore-CH32RV の UDP 方式の書き込み。走っているスケッチが空きフラッシュに像を受け、
//! 確かめてから再起動で入れ替える。PC が進め、返事の無い要求は送り直す。

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const DEFAULT_PORT: u16 = 3232;
/// The most image bytes one DATA carries.
pub const CHUNK: usize = 1024;
/// The most DATA requests in flight.
const WINDOW: usize = 3;
/// The most in flight whatever the board says it takes.
const WINDOW_MOST: usize = 8;
/// en: The most after a first loss, for the rest of the upload: a board whose receive buffers hold
/// three frames (CH32V208 / V203RB, 10M MAC) overflows now and then with three, never with two, in
/// the same time (2026-12-24).
/// ja: 一度欠けたら、その転送の残りはここまで。受信バッファが 3 フレーム分のボードは 3 個だと時々
/// あふれ、2 個ならあふれない。
const WINDOW_AFTER_LOSS: usize = 2;
/// How many pieces have to go through after a loss before one more is let in flight.
const WIDEN_AFTER: u32 = 4;
const MAGIC: &[u8; 4] = b"CHO1";
const HELLO: u8 = 0;
const BEGIN: u8 = 1;
const DATA: u8 = 2;
const END: u8 = 3;

/// The silence after which DATA is sent again before any piece has been timed, and the longest after silences in a row.
const WAIT_UNTIMED: Duration = Duration::from_secs(1);

/// The least a piece is taken to need. The first few go fast (5 ms on a CH32V307), and with three in
/// flight its answers were up to 319 ms apart with nothing lost (2026-12-24).
const PIECE_MIN: Duration = Duration::from_millis(75);

/// en: How long to wait for an answer with `flying` pieces sent, when a piece takes the board
/// `piece`: twice the time for all of them. Its flash sets that time (a CH32V307: about 100 ms, and
/// up to 335 ms to the answer with two in flight, nothing lost), so no fixed wait fits.
/// ja: 送ってある個数ぶんの時間の 2 倍待つ。1 個の時間はボードのフラッシュで決まる。
fn data_wait(piece: Option<Duration>, flying: usize) -> Duration {
    piece.map_or(WAIT_UNTIMED, |p| {
        p.max(PIECE_MIN) * 2 * flying.max(1) as u32
    })
}

/// How long DATA may go unanswered in all before the upload is given up.
const DATA_SILENCE: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    NeedAuth,
    Denied,
    Bad,
    Flash,
    Other(u8),
}

impl From<u8> for Status {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::NeedAuth,
            2 => Self::Denied,
            3 => Self::Bad,
            4 => Self::Flash,
            n => Self::Other(n),
        }
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OtaError {
    #[error("network: {0}")]
    Io(#[from] io::Error),
    /// Nothing answered HELLO.
    #[error("no answer from {0}")]
    NoBoard(SocketAddr),
    /// The answers stopped after the upload had begun.
    #[error("the board stopped answering ({0})")]
    Silent(&'static str),
    /// Every byte was taken, and the answer to END never came: it may have been installed.
    #[error("the board took the whole image but did not confirm it")]
    Unconfirmed,
    #[error("the board asks for a password")]
    NeedPassword,
    #[error("the board refused the password")]
    WrongPassword,
    /// END found the image other than BEGIN said.
    #[error("the board's check of the image failed")]
    BadImage,
    #[error("the board could not erase or write its flash ({0})")]
    Flash(&'static str),
    #[error("the board refused the request ({step}: {status:?})")]
    Refused { step: &'static str, status: Status },
}

/// What HELLO says of a board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub addr: SocketAddr,
    /// The largest image it can take now.
    pub capacity: u32,
    pub password: bool,
    pub name: String,
    /// `CH32V407` of `CH32V407/CH32V407WEU6`.
    pub series: String,
    /// `CH32V407WEU6`.
    pub part: String,
    /// Where the sketch begins in an image for this board (the size of the loader before it).
    pub start: u32,
    /// The largest sketch (from `start` on); `None` when the board does not say.
    pub limit: Option<u32>,
    /// The sketch it runs; `None` from a core that does not say.
    pub running: Option<Running>,
    /// How many DATA it takes in flight; `None` when it does not say.
    pub window: Option<u8>,
}

/// The sketch a board runs, as its HELLO says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Running {
    pub len: u32,
    /// [`crc32`] of its `len` bytes.
    pub crc: u32,
    pub state: State,
    /// The sketch before it can be put back.
    pub can_rollback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Confirmed,
    /// Put back to the one before unless it confirms itself.
    Trial,
    /// No record: no loader, or written by a debug probe.
    Unrecorded,
    Other(u8),
}

impl Board {
    /// Whether the board runs the sketch `image` holds.
    pub fn runs(&self, image: &[u8]) -> bool {
        self.running.is_some_and(|r| {
            image
                .get(self.start as usize..)
                .is_some_and(|s| !s.is_empty() && s.len() == r.len as usize && crc32(s) == r.crc)
        })
    }
}

/// What a board answers after an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    /// It runs the new sketch.
    New(Board),
    /// It runs another one: the new one did not start, or was put back.
    Old(Board),
    /// It did not answer in time, or does not say what it runs.
    Unknown,
}

/// CRC-32/MPEG-2 (the core's `ch32rv_crc32()`; not zlib's).
pub fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0xffff_ffff, |c, b| {
        (0..8).fold(c ^ (u32::from(*b) << 24), |c, _| {
            if c >> 31 != 0 {
                (c << 1) ^ 0x04c1_1db7
            } else {
                c << 1
            }
        })
    })
}

fn packet(op: u8, tag: u8, body: &[&[u8]]) -> Vec<u8> {
    let mut p = MAGIC.to_vec();
    p.extend([op, tag]);
    for b in body {
        p.extend_from_slice(b);
    }
    p
}

/// An answer to `op`: its tag, status and what follows.
fn answer(p: &[u8], op: u8) -> Option<(u8, Status, &[u8])> {
    let rest = p.strip_prefix(MAGIC)?;
    match rest {
        [o, tag, status, body @ ..] if *o == op | 0x80 => Some((*tag, (*status).into(), body)),
        _ => None,
    }
}

fn offset(body: &[u8]) -> Option<usize> {
    let b: [u8; 4] = body.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b) as usize)
}

fn parse_hello(addr: SocketAddr, body: &[u8]) -> Option<Board> {
    let capacity = offset(body)? as u32;
    let flags = *body.get(4)?;
    let mut fields = body.get(5..)?.splitn(3, |b| *b == 0);
    let (names, more) = ([fields.next(), fields.next()], fields.next());
    let mut text = names
        .into_iter()
        .flatten()
        // What a board says of itself goes to a terminal: no control characters.
        .map(|t| {
            String::from_utf8_lossy(t)
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
        });
    let name = text.next()?;
    let chip = text.next().unwrap_or_default();
    let (series, part) = chip.split_once('/').unwrap_or((&chip, ""));
    // Only as much as came: a core adds to the end.
    let more = more.unwrap_or_default();
    let word = |at: usize| more.get(at..).and_then(offset).map(|v| v as u32);
    let running = match (word(8), word(12), more.get(16), more.get(17)) {
        (Some(len), Some(crc), Some(state), Some(back)) => Some(Running {
            len,
            crc,
            state: match state {
                0 => State::Confirmed,
                1 => State::Trial,
                0xff => State::Unrecorded,
                n => State::Other(*n),
            },
            can_rollback: *back == 1,
        }),
        _ => None,
    };
    Some(Board {
        addr,
        capacity,
        password: flags & 1 != 0,
        name,
        series: series.to_owned(),
        part: part.to_owned(),
        start: word(0).unwrap_or(0),
        limit: word(4).filter(|n| *n != 0),
        running,
        window: more.get(18).copied().filter(|n| *n != 0),
    })
}

/// en: Broadcast HELLO out of every IPv4 interface (to its subnet's broadcast address and to
/// 255.255.255.255, twice) and gather the boards that answer within `wait`. No network is an
/// empty list. `to` names one place instead (a test's responder).
/// ja: 全 IPv4 の口から HELLO をブロードキャストし、`wait` の間に答えたボードを集める。
pub fn find(port: u16, to: Option<SocketAddr>, wait: Duration) -> Vec<Board> {
    let mut socks: Vec<(UdpSocket, Vec<SocketAddr>)> = Vec::new();
    let mut open = |from: Ipv4Addr, to: Vec<SocketAddr>| {
        if let Ok(s) = UdpSocket::bind((from, 0))
            && s.set_broadcast(true).is_ok()
            && s.set_nonblocking(true).is_ok()
        {
            socks.push((s, to));
        }
    };
    if let Some(to) = to {
        open(Ipv4Addr::UNSPECIFIED, vec![to]);
    } else {
        for i in if_addrs::get_if_addrs().unwrap_or_default() {
            if let if_addrs::IfAddr::V4(a) = &i.addr
                && !a.ip.is_loopback()
                && let Some(b) = a.broadcast
            {
                open(
                    a.ip,
                    vec![(b, port).into(), (Ipv4Addr::BROADCAST, port).into()],
                );
            }
        }
    }
    let mut found: Vec<Board> = Vec::new();
    if socks.is_empty() {
        return found;
    }
    let start = Instant::now();
    let mut sent = 0;
    let mut buf = [0u8; 256];
    while start.elapsed() < wait {
        if sent < 2 && start.elapsed() >= wait * sent / 3 {
            sent += 1;
            for (s, to) in &socks {
                for t in to {
                    let _ = s.send_to(&packet(HELLO, sent as u8, &[]), t);
                }
            }
        }
        for (s, _) in &socks {
            // A bounded number: a flood does not hold the listing past `wait`.
            for _ in 0..64 {
                let Ok((n, from)) = s.recv_from(&mut buf) else {
                    break;
                };
                if let Some((_, Status::Ok, body)) = answer(&buf[..n], HELLO)
                    && let Some(b) = parse_hello(from, body)
                    && !found.iter().any(|f| f.addr == from)
                {
                    found.push(b);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    found.sort_by_key(|b| b.addr);
    found
}

/// One board, on the one socket the board knows the upload by.
pub struct Client {
    sock: UdpSocket,
    addr: SocketAddr,
    tag: u8,
    resent: u32,
    /// The most DATA in flight: what the board said it takes, or [`WINDOW`].
    window: usize,
}

impl Client {
    pub fn open(addr: SocketAddr) -> Result<Self, OtaError> {
        let any: IpAddr = if addr.is_ipv4() {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            std::net::Ipv6Addr::UNSPECIFIED.into()
        };
        let sock = UdpSocket::bind((any, 0))?;
        sock.connect(addr)?;
        Ok(Self {
            sock,
            addr,
            tag: 0,
            resent: 0,
            window: WINDOW,
        })
    }

    /// Requests sent again so far.
    pub fn resent(&self) -> u32 {
        self.resent
    }

    /// The next answer to `op` (with `tag`, if given) within `wait`. A network error (the port
    /// closed, the board restarting) is no answer.
    fn receive(&self, op: u8, tag: Option<u8>, wait: Duration) -> Option<(u8, Status, Vec<u8>)> {
        let deadline = Instant::now() + wait;
        let mut buf = [0u8; 256];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.sock.set_read_timeout(Some(left)).is_err() {
                return None;
            }
            match self.sock.recv(&mut buf) {
                Ok(n) => {
                    if let Some((t, status, body)) = answer(&buf[..n], op)
                        && tag.is_none_or(|want| want == t)
                    {
                        return Some((t, status, body.to_vec()));
                    }
                }
                Err(_) => std::thread::sleep(left.min(Duration::from_millis(5))),
            }
        }
    }

    /// Send one request until it is answered.
    fn ask(
        &mut self,
        op: u8,
        body: &[&[u8]],
        every: Duration,
        tries: u32,
    ) -> Option<(Status, Vec<u8>)> {
        self.tag = self.tag.wrapping_add(1);
        let p = packet(op, self.tag, body);
        for i in 0..tries {
            self.resent += u32::from(i > 0);
            let _ = self.sock.send(&p);
            if let Some((_, status, body)) = self.receive(op, Some(self.tag), every) {
                return Some((status, body));
            }
        }
        None
    }

    pub fn hello(&mut self) -> Result<Board, OtaError> {
        let (status, body) = self
            .ask(HELLO, &[], Duration::from_millis(300), 10)
            .ok_or(OtaError::NoBoard(self.addr))?;
        let board = parse_hello(self.addr, &body)
            .filter(|_| status == Status::Ok)
            .ok_or(OtaError::Refused {
                step: "HELLO",
                status,
            })?;
        self.window = board
            .window
            .map_or(WINDOW, |n| usize::from(n).min(WINDOW_MOST));
        Ok(board)
    }

    /// en: After [`Self::upload`]: what the board runs once it has restarted, waited for up to
    /// `wait`. The old sketch still answers until it restarts (300 ms after END), so another
    /// sketch counts only from `settle` on.
    /// ja: 書いた後、再起動したボードが何を走らせているか。再起動までは元のスケッチが答えるので、
    /// 違うスケッチの答えは `settle` を過ぎてから採る。
    pub fn after(&mut self, image: &[u8], settle: Duration, wait: Duration) -> After {
        let start = Instant::now();
        let resent = self.resent;
        let mut last = After::Unknown;
        while start.elapsed() < wait {
            let asked = start.elapsed();
            let Some((Status::Ok, body)) = self.ask(HELLO, &[], Duration::from_millis(500), 1)
            else {
                continue;
            };
            match parse_hello(self.addr, &body) {
                Some(b) if b.runs(image) => {
                    last = After::New(b);
                    break;
                }
                Some(b) if asked >= settle => {
                    // A sketch built with an older core does not say which one it is.
                    if b.running.is_some() {
                        last = After::Old(b);
                    }
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        self.resent = resent;
        last
    }

    /// en: Send `image` and have the board restart into it. `progress` gets the bytes taken.
    /// ja: 像を送り、ボードを新しい像で再起動させる。
    pub fn upload(
        &mut self,
        image: &[u8],
        password: Option<&str>,
        progress: &mut dyn FnMut(usize),
    ) -> Result<(), OtaError> {
        let mut head = [0u8; 40];
        head[..4].copy_from_slice(&(image.len() as u32).to_le_bytes());
        head[4..8].copy_from_slice(&crc32(image).to_le_bytes());
        head[8..].copy_from_slice(&Sha256::digest(image));
        let slow = Duration::from_millis(300);
        let mut r = self.ask(BEGIN, &[&head], slow, 20);
        if let Some((Status::NeedAuth, nonce)) = &r {
            let password = password.ok_or(OtaError::NeedPassword)?;
            let mac = begin_mac(password, nonce.get(..32).unwrap_or(nonce), &head);
            r = self.ask(BEGIN, &[&head, &mac], slow, 20);
        }
        let (status, body) = r.ok_or(OtaError::Silent("BEGIN"))?;
        match status {
            Status::Ok => {}
            Status::NeedAuth | Status::Denied => return Err(OtaError::WrongPassword),
            Status::Flash => return Err(OtaError::Flash("BEGIN")),
            status => {
                return Err(OtaError::Refused {
                    step: "BEGIN",
                    status,
                });
            }
        }
        self.data(image, offset(&body).unwrap_or(0), progress)?;
        // The board answers END again only until it restarts, 300 ms after the first one.
        match self.ask(END, &[], Duration::from_millis(80), 25) {
            None => Err(OtaError::Unconfirmed),
            Some((Status::Ok, _)) => Ok(()),
            Some((Status::Bad, _)) => Err(OtaError::BadImage),
            Some((Status::Flash, _)) => Err(OtaError::Flash("END")),
            Some((status, _)) => Err(OtaError::Refused {
                step: "END",
                status,
            }),
        }
    }

    /// en: DATA with `self.window` requests in flight. The board writes only the piece that is next
    /// and answers every one with the offset it wants: an answer to a later piece that still wants
    /// an earlier one tells of a loss at once, a silence tells of it later; either way, go
    /// back, and one piece at a time until some have gone through: a board busy with its flash has
    /// room for few packets, and a window sent again at once keeps it full of pieces that are not
    /// next (45 KB took a CH32V307 135 s).
    /// ja: 窓つきの DATA。ボードは次の 1 個だけ書き、いつも欲しい offset を返す。後の個への返事が
    /// 前の offset のままなら、その場で欠落と分かる。欠落の後は、いくつか通るまで 1 個ずつ送る
    /// (フラッシュを書いているボードの短い待ち行列を、次でない個で埋め続けないように)。
    fn data(
        &mut self,
        image: &[u8],
        begun: usize,
        progress: &mut dyn FnMut(usize),
    ) -> Result<(), OtaError> {
        let mut acked = begun.min(image.len());
        let mut sent = acked;
        let mut heard = Instant::now();
        // The time a piece takes the board: the longest lately, let down slowly, as an erase may
        // come only with every fourth or eighth piece.
        let mut piece_time: Option<Duration> = None;
        let mut moved = Instant::now();
        let mut silences = 0;
        let (mut window, mut through, mut most) = (self.window, 0, self.window);
        // The requests sent since the last going back: tag, offset and when.
        let mut flying: Vec<(u8, usize, Instant)> = Vec::new();
        while acked < image.len() {
            while sent < image.len() && sent < acked + window * CHUNK {
                let piece = &image[sent..image.len().min(sent + CHUNK)];
                self.tag = self.tag.wrapping_add(1);
                let p = packet(DATA, self.tag, &[&(sent as u32).to_le_bytes(), piece]);
                let _ = self.sock.send(&p);
                flying.push((self.tag, sent, Instant::now()));
                sent += piece.len();
            }
            let base = data_wait(piece_time, (sent - acked).div_ceil(CHUNK));
            let wait = (base * (1 << silences)).min(base.max(WAIT_UNTIMED));
            match self.receive(DATA, None, wait) {
                None => {
                    if heard.elapsed() > DATA_SILENCE {
                        return Err(OtaError::Silent("DATA"));
                    }
                    self.resent += 1;
                    silences = (silences + 1).min(3);
                    sent = acked;
                    flying.clear();
                    (window, through, most) = (1, 0, most.min(WINDOW_AFTER_LOSS));
                }
                Some((tag, Status::Ok, body)) => {
                    heard = Instant::now();
                    silences = 0;
                    let next = offset(&body).unwrap_or(0).min(image.len());
                    if next > acked {
                        // The board began this piece when it came, or when it was done with the
                        // one before.
                        if let Some((_, _, at)) = flying.iter().rfind(|(_, o, _)| *o < next) {
                            let took = heard.saturating_duration_since(moved.max(*at))
                                / (next - acked).div_ceil(CHUNK) as u32;
                            piece_time = Some(piece_time.map_or(took, |p| took.max(p * 15 / 16)));
                        }
                        moved = heard;
                        acked = next;
                        sent = sent.max(acked);
                        flying.retain(|(_, at, _)| *at >= acked);
                        progress(acked);
                        through += 1;
                        if through >= WIDEN_AFTER && window < most {
                            (window, through) = (window + 1, 0);
                        }
                    } else if flying.iter().any(|(t, at, _)| *t == tag && *at > acked) {
                        self.resent += 1;
                        sent = acked;
                        flying.clear();
                        (window, through, most) = (1, 0, most.min(WINDOW_AFTER_LOSS));
                    }
                }
                Some((_, Status::Flash, _)) => return Err(OtaError::Flash("DATA")),
                Some((_, status, _)) => {
                    return Err(OtaError::Refused {
                        step: "DATA",
                        status,
                    });
                }
            }
        }
        Ok(())
    }
}

/// HMAC-SHA256(password, nonce | size | crc32 | sha256).
fn begin_mac(password: &str, nonce: &[u8], head: &[u8; 40]) -> [u8; 32] {
    // An HMAC key of any length is taken: `new_from_slice` cannot fail.
    let Ok(mut m) = Hmac::<Sha256>::new_from_slice(password.as_bytes()) else {
        return [0; 32];
    };
    m.update(nonce);
    m.update(head);
    m.finalize().into_bytes().into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn crc32_is_mpeg2() {
        assert_eq!(crc32(b"123456789"), 0x0376_e6e7);
    }

    #[test]
    fn hello_text() {
        let a: SocketAddr = "192.0.2.1:3232".parse().unwrap();
        let b = parse_hello(
            a,
            b"\x00\x00\x02\x00\x01my\x1bboard\0CH32V407/CH32V407WEU6\0",
        )
        .unwrap();
        assert_eq!((b.capacity, b.password), (0x20000, true));
        assert_eq!(b.name, "myboard");
        assert_eq!(
            (b.series.as_str(), b.part.as_str()),
            ("CH32V407", "CH32V407WEU6")
        );
        assert!(parse_hello(a, b"\x00\x00").is_none());
        assert_eq!(
            (b.start, b.limit, b.running, b.window),
            (0, None, None, None)
        );
    }

    /// What a newer core adds, read as far as it came.
    #[test]
    fn hello_says_what_runs() {
        let a: SocketAddr = "192.0.2.1:3232".parse().unwrap();
        let mut p = b"\x00\x00\x02\x00\x00b\0CH32V307/CH32V307VCT6\0".to_vec();
        let old = p.len();
        let image = [&[0u8; 16][..], b"123456789"].concat();
        for w in [16u32, 1000, 9, 0x0376_e6e7] {
            p.extend(w.to_le_bytes());
        }
        p.extend([1, 1, 2]);
        let b = parse_hello(a, &p).unwrap();
        assert_eq!((b.start, b.limit, b.window), (16, Some(1000), Some(2)));
        let r = b.running.unwrap();
        assert_eq!((r.state, r.can_rollback), (State::Trial, true));
        assert!(b.runs(&image));
        assert!(!b.runs(&image[..24]) && !b.runs(&image[..8]));
        for n in old..p.len() {
            let b = parse_hello(a, &p[..n]).unwrap();
            assert_eq!(b.part, "CH32V307VCT6");
            assert_eq!(b.running.is_some(), n >= old + 18, "{n}");
            assert_eq!(b.window, None);
        }
        // Unknown, by the board's own word.
        p[old + 4..old + 8].fill(0);
        p[old + 18] = 0;
        let b = parse_hello(a, &p).unwrap();
        assert_eq!((b.limit, b.window), (None, None));
    }

    #[derive(Clone, Copy, Default)]
    struct Fake {
        password: Option<&'static str>,
        /// Every n-th packet is lost, each way.
        lose: usize,
        corrupt: bool,
        mute_end: bool,
        /// Milliseconds a DATA takes to write, while at most `queue` packets wait; of more, the
        /// new ones are lost, or with `newest` the ones waiting longest.
        slow: u64,
        queue: usize,
        newest: bool,
        /// Milliseconds more for the first piece of every 4 KiB (its erase).
        erase: u64,
    }

    /// The receiver of the core's prototype (OtaUdp.cpp), as far as an upload sees it. Sends the
    /// image it installed.
    fn board(f: Fake) -> (SocketAddr, mpsc::Receiver<Vec<u8>>) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        let addr = s.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let nonce = [7u8; 32];
            let (mut head, mut got, mut asked, mut done) = ([0u8; 40], Vec::new(), false, false);
            let mut open = false;
            let mut n = 0usize;
            let mut buf = [0u8; 2048];
            let mut waiting = std::collections::VecDeque::new();
            loop {
                if f.queue != 0 {
                    // The sketch's loop comes round only now and then.
                    std::thread::sleep(Duration::from_millis(1));
                    s.set_nonblocking(true).unwrap();
                    while let Ok((l, from)) = s.recv_from(&mut buf) {
                        if waiting.len() == f.queue {
                            if !f.newest {
                                continue;
                            }
                            waiting.pop_front();
                        }
                        waiting.push_back((buf[..l].to_vec(), from));
                    }
                    s.set_nonblocking(false).unwrap();
                }
                let (l, from) = match waiting.pop_front() {
                    Some((p, from)) => {
                        buf[..p.len()].copy_from_slice(&p);
                        (p.len(), from)
                    }
                    None => match s.recv_from(&mut buf) {
                        Ok(r) => r,
                        Err(_) => return,
                    },
                };
                n += 1;
                if f.lose != 0 && n.is_multiple_of(f.lose) {
                    continue;
                }
                let (op, tag, p) = (buf[4], buf[5], &buf[6..l]);
                let next = |g: &Vec<u8>| (g.len() as u32).to_le_bytes().to_vec();
                let (status, body) = match op {
                    HELLO => (
                        0,
                        [
                            &100_000u32.to_le_bytes()[..],
                            &[u8::from(f.password.is_some())],
                            b"t\0CH32V407/CH32V407WEU6\0",
                        ]
                        .concat(),
                    ),
                    BEGIN if open && p[..8] == head[..8] => (0, next(&got)),
                    BEGIN => {
                        let ok = match f.password {
                            None => 0,
                            Some(_) if p.len() < 72 => 1,
                            Some(pw) => {
                                let h: [u8; 40] = p[..40].try_into().unwrap();
                                let good = asked && p[40..72] == begin_mac(pw, &nonce, &h);
                                asked = false;
                                if good { 0 } else { 2 }
                            }
                        };
                        match ok {
                            0 => {
                                head = p[..40].try_into().unwrap();
                                got.clear();
                                open = true;
                                (0, next(&got))
                            }
                            1 => {
                                asked = true;
                                (1, nonce.to_vec())
                            }
                            x => (x, vec![]),
                        }
                    }
                    DATA => {
                        if offset(p) == Some(got.len()) && !done {
                            let erase = if got.len().is_multiple_of(4096) {
                                f.erase
                            } else {
                                0
                            };
                            std::thread::sleep(Duration::from_millis(f.slow + erase));
                            got.extend_from_slice(&p[4..]);
                        }
                        (0, next(&got))
                    }
                    END if f.mute_end => continue,
                    END => {
                        if f.corrupt {
                            got[0] ^= 1;
                        }
                        let good = crc32(&got).to_le_bytes() == head[4..8];
                        if good && !done {
                            tx.send(got.clone()).unwrap();
                        }
                        done |= good;
                        (if good { 0 } else { 3 }, vec![])
                    }
                    _ => (3, vec![]),
                };
                n += 1;
                if f.lose != 0 && n.is_multiple_of(f.lose) {
                    continue;
                }
                s.send_to(&packet(op | 0x80, tag, &[&[status], &body]), from)
                    .unwrap();
            }
        });
        (addr, rx)
    }

    fn image() -> Vec<u8> {
        (0..43_512u32).map(|i| (i * 7 / 3) as u8).collect()
    }

    fn run(f: Fake, password: Option<&str>) -> (Result<(), OtaError>, Option<Vec<u8>>) {
        let (addr, rx) = board(f);
        let mut c = Client::open(addr).unwrap();
        let mut last = 0;
        let r = c.upload(&image(), password, &mut |n| {
            assert!(n > last);
            last = n;
        });
        let got = rx.recv_timeout(Duration::from_millis(200)).ok();
        if r.is_ok() {
            assert_eq!(last, image().len());
        }
        (r, got)
    }

    #[test]
    fn uploads() {
        for (lose, password) in [
            (0, None),
            (7, None),
            (0, Some("secret")),
            (7, Some("secret")),
        ] {
            let f = Fake {
                lose,
                password,
                ..Default::default()
            };
            let (r, got) = run(f, password);
            r.unwrap();
            assert_eq!(got.unwrap(), image());
        }
    }

    /// en: A board slower than the host, with room for few packets (a CH32V307 writing its flash):
    /// sending again at once must not keep its queue full of what it cannot use (77885 requests
    /// and 135 s for 45 KB, 2026-12-23).
    /// ja: 受信の待ち行列の短い遅いボードを、送り直しで埋め続けない。
    #[test]
    fn a_slow_board_is_not_flooded() {
        for (slow, queue, newest) in [
            (0, 1, false),
            (3, 1, false),
            (3, 2, false),
            (20, 2, false),
            (0, 1, true),
            (3, 1, true),
            (3, 2, true),
            (20, 2, true),
        ] {
            let (addr, rx) = board(Fake {
                slow,
                queue,
                newest,
                ..Default::default()
            });
            let mut c = Client::open(addr).unwrap();
            let t = Instant::now();
            c.upload(&image(), None, &mut |_| {}).unwrap();
            println!(
                "slow {slow} queue {queue} {newest}: resent {} in {:?}",
                c.resent(),
                t.elapsed()
            );
            assert_eq!(rx.recv().unwrap(), image());
            assert!(
                c.resent() <= 43,
                "slow {slow}, queue {queue}: {}",
                c.resent()
            );
        }
    }

    /// en: No loss, only a flash that keeps the board silent for longer than a fixed wait of 150 ms:
    /// nothing is sent again (0.67.0 sent 9 to 10 of a CH32V307's 93 again, 2026-12-24).
    /// ja: 欠落が無く、フラッシュが遅いだけのときは送り直さない。
    #[test]
    fn a_slow_flash_is_no_loss() {
        for (slow, erase) in [(100, 0), (30, 200), (170, 0)] {
            let (addr, rx) = board(Fake {
                slow,
                erase,
                queue: 8,
                ..Default::default()
            });
            let mut c = Client::open(addr).unwrap();
            c.upload(&image(), None, &mut |_| {}).unwrap();
            assert_eq!(rx.recv().unwrap(), image());
            // One is a busy test machine holding the fake board up; the fault sent about 1 in 10.
            let n = c.resent();
            assert!(n <= 1, "slow {slow}, erase {erase}: {n}");
        }
    }

    /// A board with room for two packets: three in flight overflow it once, two do not (going back
    /// to three each time lost 5 to 6).
    #[test]
    fn a_loss_narrows_the_rest_of_the_upload() {
        let (addr, rx) = board(Fake {
            slow: 20,
            queue: 2,
            ..Default::default()
        });
        let mut c = Client::open(addr).unwrap();
        c.upload(&image(), None, &mut |_| {}).unwrap();
        assert_eq!(rx.recv().unwrap(), image());
        assert!(c.resent() <= 2, "{}", c.resent());
    }

    #[test]
    fn refusals() {
        let locked = Fake {
            password: Some("secret"),
            ..Default::default()
        };
        assert!(matches!(run(locked, None).0, Err(OtaError::NeedPassword)));
        assert!(matches!(
            run(locked, Some("nope")).0,
            Err(OtaError::WrongPassword)
        ));
        let corrupt = Fake {
            corrupt: true,
            ..Default::default()
        };
        assert!(matches!(run(corrupt, None).0, Err(OtaError::BadImage)));
        let mute = Fake {
            mute_end: true,
            ..Default::default()
        };
        assert!(matches!(run(mute, None).0, Err(OtaError::Unconfirmed)));
    }

    #[test]
    fn finds_a_board() {
        let (addr, _rx) = board(Fake {
            password: Some("x"),
            ..Default::default()
        });
        let found = find(DEFAULT_PORT, Some(addr), Duration::from_millis(200));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].part, "CH32V407WEU6");
        assert!(found[0].password);
        assert_eq!(Client::open(addr).unwrap().hello().unwrap(), found[0]);
    }
}
