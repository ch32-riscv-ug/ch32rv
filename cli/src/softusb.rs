//! en: The serial of a board's own USB done in software (V003 soft USB, ArduinoCore-CH32RV): 64-byte
//! HID feature reports carrying dmseq-like frames. PROTOTYPE - the frame layout follows the
//! ArduinoCore-CH32RV prototype (libraries/SerialSoftUSB) and is not a contract yet.
//!
//! Frame (both directions, 64 bytes, no report ID):
//!   byte0  bit6 D, bit5 S (this frame's number), bit4 A (the last number taken from the other
//!          side), bit3 SYN, bit2 CMD (reserved); the host sends D = SYN = 0
//!   byte1  len (0..=59; more is invalid)
//!   byte2  the device: room in its receive buffer (the most the host may send next); the host: 0
//!   byte3..62  payload
//!   byte62..64 CRC-16 (USB's: poly 0xA001 reflected, init 0xFFFF, inverted) over bytes 0..62, LE
//!
//! A poll is SET_REPORT(feature) (the host's frame: its payload and its ack) then GET_REPORT
//! (feature). Only a SET moves the device on; a GET answers the same frame until it is acked, so a
//! failed GET is just tried again.
//! ja: board 自身の USB をソフトで行うシリアル(V003 ソフト USB)。64 byte の HID feature 報告で dmseq
//! に似たフレームを運ぶ。試作(配置は ArduinoCore-CH32RV の試作に合わせる。まだ約束ではない)。

use std::time::{Duration, Instant};

use ch32rv_contract::ErrorKind;

use crate::args::Cli;
use crate::cmd_probe::fail;
use crate::source::{self, Sink};

pub(crate) const REPORT: usize = 64;
const PAYLOAD: usize = 59;
const BIT_D: u8 = 1 << 6;
const BIT_S: u8 = 1 << 5;
const BIT_A: u8 = 1 << 4;
const BIT_SYN: u8 = 1 << 3;
/// The prototype's usage page / usage ("CH32" / "R").
const USAGE_PAGE: u16 = 0xFF32;
const USAGE: u16 = 0x52;

pub(crate) fn crc16(b: &[u8]) -> u16 {
    let mut crc: u16 = 0xffff;
    for &x in b {
        crc ^= u16::from(x);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xa001
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A device frame that passed its checks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DevFrame<'a> {
    pub s: bool,
    pub a: bool,
    pub d: bool,
    pub syn: bool,
    pub room: usize,
    pub payload: &'a [u8],
}

pub(crate) fn parse(f: &[u8]) -> Option<DevFrame<'_>> {
    if f.len() != REPORT {
        return None;
    }
    let len = usize::from(f[1]);
    if len > PAYLOAD || crc16(&f[..62]) != u16::from_le_bytes([f[62], f[63]]) {
        return None;
    }
    Some(DevFrame {
        s: f[0] & BIT_S != 0,
        a: f[0] & BIT_A != 0,
        d: f[0] & BIT_D != 0,
        syn: f[0] & BIT_SYN != 0,
        room: usize::from(f[2]).min(PAYLOAD),
        payload: &f[3..3 + len],
    })
}

/// What one valid device frame gave.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Taken {
    /// The device discarded output before this payload (D on a new frame).
    pub discarded: bool,
    pub data: Vec<u8>,
}

/// en: The host's side, the dmseq host rules over a 1-bit number each way.
/// ja: host 側。dmseq の host の規則を、向きごとの 1 bit の番号で行う。
#[derive(Debug, Default)]
pub(crate) struct Host {
    synced: bool,
    /// The S of the last device frame taken (sent back as A).
    last_s: bool,
    last_syn: bool,
    /// This host's frame number; the frame is delivered once the device's A equals it.
    s: bool,
    pending: Vec<u8>,
    /// en: What the device last said it can take. It only grows until the device takes a frame
    /// (it reads its buffer, nothing else fills it), so a frame of this size always fits whole.
    /// ja: device が最後に知らせた受けの空き。フレームを取るまでは増える一方なので、この大きさなら丸ごと入る。
    room: usize,
    /// en: A pending payload given back on a resync: the restarted device may have less room.
    /// ja: 再同期で戻した送りかけ(再起動した device の空きは小さいかもしれない)。
    requeue: Vec<u8>,
}

impl Host {
    /// The frame to SET now: the unacked payload (or the next one from `out`), and the ack.
    pub(crate) fn frame(&mut self, out: &mut Vec<u8>) -> [u8; REPORT] {
        if !self.requeue.is_empty() {
            out.splice(..0, self.requeue.drain(..));
        }
        if self.pending.is_empty() && self.synced {
            let n = out.len().min(self.room);
            self.pending = out.drain(..n).collect();
        }
        let mut f = [0u8; REPORT];
        f[0] = if self.s { BIT_S } else { 0 } | if self.last_s { BIT_A } else { 0 };
        f[1] = self.pending.len() as u8;
        f[3..3 + self.pending.len()].copy_from_slice(&self.pending);
        let crc = crc16(&f[..62]);
        f[62..].copy_from_slice(&crc.to_le_bytes());
        f
    }

    /// en: Whether the host may SET yet: before the first valid GET its numbers are unknown, and
    /// a SET with stale numbers is taken as a duplicate (or acks a frame never read).
    /// ja: SET してよいか。最初の有効な GET の前は番号が分からない。
    pub(crate) fn synced(&self) -> bool {
        self.synced
    }

    /// A valid device frame from a GET.
    pub(crate) fn take(&mut self, f: &DevFrame<'_>) -> Taken {
        let dup = self.synced && f.s == self.last_s && (!f.syn || self.last_syn);
        if !dup && (!self.synced || f.syn) {
            // en: Resync (dmseq host rule 3): count this frame as new; our next frame must not
            // look like the one the device last took, and what we had pending is sent again
            // (split anew to the room the device has now).
            // ja: 再同期。このフレームを新しいものとし、host の番号は device の A の反対にする。
            self.last_s = !f.s;
            self.s = !f.a;
            self.synced = true;
            self.requeue = std::mem::take(&mut self.pending);
        }
        let mut t = Taken::default();
        if f.s != self.last_s {
            t.discarded = f.d && !f.payload.is_empty();
            t.data = f.payload.to_vec();
            self.last_s = f.s;
            self.last_syn = f.syn;
        }
        if !self.pending.is_empty() && f.a == self.s {
            self.pending.clear();
            self.s = !self.s;
        }
        self.room = f.room;
        t
    }
}

/// en: Find the device: by `usb_id` when given, else by the serial's usage page / usage.
/// ja: device を探す。`usb_id` があればそれで、無ければ usage page / usage で。
fn open(usb_id: Option<(u16, u16)>) -> Result<hidapi::HidDevice, String> {
    let api = hidapi::HidApi::new().map_err(|e| e.to_string())?;
    let found = api.device_list().find(|d| match usb_id {
        Some((v, p)) => d.vendor_id() == v && d.product_id() == p,
        None => d.usage_page() == USAGE_PAGE && d.usage() == USAGE,
    });
    match found {
        Some(d) => d.open_device(&api).map_err(|e| e.to_string()),
        None => Err(match usb_id {
            Some((v, p)) => format!("no HID device {v:04x}:{p:04x}"),
            None => format!("no HID device with usage page {USAGE_PAGE:#06x} / usage {USAGE:#04x}"),
        }),
    }
}

/// en: `monitor --softusb[=VID:PID]` (hidden while the frames are a prototype).
/// ja: `monitor --softusb[=VID:PID]`(試作の間は隠す)。
pub(crate) fn run(cli: &Cli, usb_id: Option<(u16, u16)>, deadline: Option<Instant>) -> ExitCode {
    const CMD: &str = "monitor";
    let dev = match open(usb_id) {
        Ok(d) => d,
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceNotFound, e, None),
    };
    if !cli.json {
        eprintln!("monitor: soft USB serial (HID feature reports) (Ctrl-C to stop)");
    }
    let mut sink = Sink::new(cli, "softusb");
    let input = source::spawn_reader(std::io::stdin());
    let mut out = Vec::new();
    let mut host = Host::default();
    let mut mid_line = false;
    let (mut polls, mut set_err, mut get_err, mut bad) = (0u64, 0u64, 0u64, 0u64);
    let started = Instant::now();
    let trace = std::env::var_os("CH32RV_SOFTUSB_TRACE").is_some();
    let mut last_ok = Instant::now();
    loop {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            break;
        }
        source::drain_input(&input, &mut out);
        polls += 1;
        if host.synced() {
            let mut buf = [0u8; REPORT + 1];
            buf[1..].copy_from_slice(&host.frame(&mut out));
            let r = dev.send_feature_report(&buf);
            if trace {
                eprintln!(
                    "SET {} {}",
                    if r.is_ok() { "ok" } else { "err" },
                    hex(&buf[1..])
                );
            }
            if r.is_err() {
                set_err += 1;
            }
        }
        let mut buf = [0u8; REPORT + 1];
        let r = dev.get_feature_report(&mut buf);
        if trace {
            match &r {
                Ok(n) => eprintln!(
                    "GET {n} {} {}",
                    started.elapsed().as_millis(),
                    hex(&buf[1..])
                ),
                Err(_) => eprintln!("GET err"),
            }
        }
        match r {
            Ok(n) if n == REPORT + 1 => match parse(&buf[1..]) {
                Some(f) => {
                    last_ok = Instant::now();
                    let t = host.take(&f);
                    if t.discarded && mid_line {
                        sink.write(b"\n");
                    }
                    if let Some(&last) = t.data.last() {
                        mid_line = last != b'\n';
                    }
                    sink.write(&t.data);
                }
                None => bad += 1,
            },
            Ok(_) => bad += 1,
            Err(_) => get_err += 1,
        }
        if last_ok.elapsed() > Duration::from_secs(3) {
            sink.finish();
            return fail(
                cli,
                CMD,
                ErrorKind::TransferFailed,
                "the soft USB serial stopped answering for 3 s",
                None,
            );
        }
        // en: A poll with nothing either way leaves time for the device's own work.
        // ja: どちらにも何も無い poll の後は少し待つ。
        if out.is_empty() && !mid_line {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    sink.finish();
    if std::env::var_os("CH32RV_SOFTUSB_STATS").is_some() {
        eprintln!(
            "softusb: {polls} polls in {:.1} s, SET errors {set_err}, GET errors {get_err}, bad frames {bad}",
            started.elapsed().as_secs_f64()
        );
    }
    ExitCode::SUCCESS
}

use std::process::ExitCode;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const BIT_CMD: u8 = 1 << 2;

/// en: The frame that asks the application to enter its bootloader (CMD with payload 'B'), numbered
/// as a resync from the device frame `f`: S = not its A, A = not its S, so the device takes it
/// as new whatever it last took.
/// ja: bootloader へ入れと頼むフレーム(CMD、中身 'B')。番号は `f` からの再同期(S は A の反対、
/// A は S の反対)なので、device は直前に何を取っていても新しいものとして受ける。
pub(crate) fn boot_command(f: &DevFrame<'_>) -> [u8; REPORT] {
    let mut out = [0u8; REPORT];
    out[0] = BIT_CMD | if f.a { 0 } else { BIT_S } | if f.s { 0 } else { BIT_A };
    out[1] = 1;
    out[3] = b'B';
    let crc = crc16(&out[..62]);
    out[62..].copy_from_slice(&crc.to_le_bytes());
    out
}

/// en: Ask the one application with the soft USB serial (usage page / usage) to enter its
/// bootloader: GET to learn its numbers, SET the CMD 'B' frame, then one more GET (the application
/// reboots on it when the SET's status-stage ACK was lost). An application with a bootloader that
/// knows the RAM mark (ArduinoCore-CH32RV's) shows up as 1209:b803 0.3-0.6 s later; a factory
/// bootloader does not stay, so the caller keeps its RESET hint. `Ok(false)`: none (or more than
/// one) to ask. Replay never asks.
/// ja: soft USB シリアルのアプリ(1 台だけ)に bootloader へ入れと頼む。GET で番号を知り、CMD 'B'
/// を SET、もう 1 回 GET(SET のステータス段の ACK が失われたときはそれで再起動する)。RAM の印を
/// 知る bootloader なら 0.3〜0.6 秒で 1209:b803 が出る。出荷時の bootloader は留まらない。
pub(crate) fn request_bootloader() -> Result<bool, String> {
    if ch32rv_usb::replay::active() {
        return Ok(false);
    }
    let api = hidapi::HidApi::new().map_err(|e| e.to_string())?;
    let mut found = api
        .device_list()
        .filter(|d| d.usage_page() == USAGE_PAGE && d.usage() == USAGE);
    let (Some(info), None) = (found.next(), found.next()) else {
        return Ok(false);
    };
    match info.open_device(&api) {
        Ok(dev) => exchange(
            || {
                let mut b = [0u8; REPORT + 1];
                match dev.get_feature_report(&mut b) {
                    Ok(n) if n == REPORT + 1 => b[1..].try_into().ok(),
                    _ => None,
                }
            },
            |f| {
                let mut b = [0u8; REPORT + 1];
                b[1..].copy_from_slice(f);
                dev.send_feature_report(&b).map_err(|e| e.to_string())
            },
        ),
        // en: Linux with no udev rule for its hidraw node (a test VID:PID such as 1209:0001): its
        // USB node may still open. ja: hidraw は開けないが USB ノードは開けることがある(Linux)。
        Err(hid_err) => {
            // en: The USB device that owns this hidraw node (one VID:PID may be on several): the
            // deepest one listing it, as the hubs above it list it too.
            // ja: この hidraw の USB device(上のハブも配下として持つので、いちばん深いもの)。
            let node = info.path().to_string_lossy().into_owned();
            let number = u8::try_from(info.interface_number()).unwrap_or(0);
            let devs = ch32rv_usb::device::enumerate().map_err(|e| e.to_string())?;
            let Some(dev) = devs
                .iter()
                .filter(|d| d.hidraw_nodes().contains(&node))
                .max_by_key(|d| d.topology().len())
            else {
                return Err(format!("opening the soft USB serial failed: {hid_err}"));
            };
            let hid = ch32rv_usb::hid::HidControl::open(dev, number)
                .map_err(|e| format!("opening the soft USB serial failed: {hid_err}; {e}"))?;
            exchange(
                || {
                    hid.get_feature(REPORT as u16)
                        .ok()
                        .and_then(|v| v.as_slice().try_into().ok())
                },
                |f| hid.set_feature(f).map_err(|e| e.to_string()),
            )
        }
    }
}

/// en: GET until a valid frame, SET the CMD 'B' frame numbered from it, one more GET.
/// ja: 有効なフレームまで GET、それから番号を合わせた CMD 'B' を SET、もう 1 回 GET。
fn exchange(
    mut get: impl FnMut() -> Option<[u8; REPORT]>,
    mut set: impl FnMut(&[u8; REPORT]) -> Result<(), String>,
) -> Result<bool, String> {
    let cmd = (0..5)
        .find_map(|_| get().and_then(|g| parse(&g).map(|f| boot_command(&f))))
        .ok_or_else(|| "the soft USB serial gave no valid frame".to_owned())?;
    let mut last = Ok(());
    for _ in 0..5 {
        last = set(&cmd);
        if last.is_ok() {
            break;
        }
    }
    last.map_err(|e| format!("sending the bootloader request failed: {e}"))?;
    let _ = get();
    Ok(true)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn boot_command_resyncs_from_the_device_frame() {
        for (s, a) in [(false, false), (false, true), (true, false), (true, true)] {
            let d = dev(s, a, false, false, b"");
            let f = parse(&d).expect("valid");
            let c = boot_command(&f);
            // [core]'s bootcmd.py: byte0 = 0x04 | (!A << 5) | (!S << 4), len 1, 'B'.
            assert_eq!(c[0], 0x04 | u8::from(!a) << 5 | u8::from(!s) << 4);
            assert_eq!((c[1], c[2], c[3]), (1, 0, b'B'));
            assert_eq!(crc16(&c[..62]), u16::from_le_bytes([c[62], c[63]]));
            assert!(c[4..62].iter().all(|&b| b == 0));
        }
    }

    fn dev(s: bool, a: bool, d: bool, syn: bool, payload: &[u8]) -> [u8; REPORT] {
        let mut f = [0u8; REPORT];
        f[0] = u8::from(d) << 6 | u8::from(s) << 5 | u8::from(a) << 4 | u8::from(syn) << 3;
        f[1] = payload.len() as u8;
        f[2] = 28;
        f[3..3 + payload.len()].copy_from_slice(payload);
        let crc = crc16(&f[..62]);
        f[62..].copy_from_slice(&crc.to_le_bytes());
        f
    }

    fn take(h: &mut Host, f: [u8; REPORT]) -> Taken {
        let p = parse(&f).expect("valid frame");
        h.take(&p)
    }

    #[test]
    fn crc_is_usbs() {
        // CRC-16/USB check value
        assert_eq!(crc16(b"123456789"), 0xb4c8);
    }

    #[test]
    fn invalid_frames_are_refused() {
        let mut f = dev(false, false, false, false, b"hi");
        f[5] ^= 1;
        assert!(parse(&f).is_none());
        let mut f = dev(false, false, false, false, b"");
        f[1] = 60;
        let crc = crc16(&f[..62]);
        f[62..].copy_from_slice(&crc.to_le_bytes());
        assert!(parse(&f).is_none());
        assert!(parse(&[0xff; REPORT]).is_none());
    }

    #[test]
    fn the_first_frame_is_taken_and_numbers_follow_the_device() {
        let mut h = Host::default();
        assert!(!h.synced());
        // a frame left from an earlier connection: taken, not dropped as a duplicate
        assert_eq!(
            take(&mut h, dev(true, true, false, false, b"abc")).data,
            b"abc"
        );
        let mut out = b"xy".to_vec();
        let f = h.frame(&mut out);
        // our S is the device's A inverted (not a duplicate), our A acks its S
        assert_eq!(f[0], BIT_A);
        assert_eq!(&f[1..5], &[2, 0, b'x', b'y']);
        // a GET before the device saw the SET: same frame, a duplicate
        assert!(
            take(&mut h, dev(true, true, false, false, b"abc"))
                .data
                .is_empty()
        );
        // the next frame acks ours (A = 0)
        assert_eq!(
            take(&mut h, dev(false, false, false, false, b"d")).data,
            b"d"
        );
        let f = h.frame(&mut out);
        assert_eq!(f[0] & BIT_S, BIT_S);
        assert_eq!(f[1], 0);
    }

    #[test]
    fn an_unacked_frame_is_sent_again() {
        let mut h = Host::default();
        take(&mut h, dev(false, true, false, false, b""));
        let mut out = b"0123456789012345678901234567890123".to_vec();
        let f1 = h.frame(&mut out);
        assert_eq!(f1[1], 28);
        take(&mut h, dev(false, true, false, false, b""));
        assert_eq!(h.frame(&mut out), f1);
        take(&mut h, dev(true, false, false, false, b""));
        let f2 = h.frame(&mut out);
        assert_eq!(&f2[3..9], b"890123");
    }

    #[test]
    fn d_marks_a_discard_on_a_new_data_frame() {
        let mut h = Host::default();
        take(&mut h, dev(false, false, false, false, b"a"));
        let t = take(&mut h, dev(true, false, true, false, b"b"));
        assert!(t.discarded);
        // a resent frame keeps its D but is a duplicate
        assert_eq!(
            take(&mut h, dev(true, false, true, false, b"b")),
            Taken::default()
        );
    }

    #[test]
    fn a_device_restart_resyncs_and_sends_pending_again() {
        let mut h = Host::default();
        take(&mut h, dev(false, false, false, false, b""));
        let mut out = b"q".to_vec();
        let f = h.frame(&mut out);
        assert_eq!(f[0] & BIT_S, BIT_S);
        // the device restarted (SYN) without taking it; its A happens to differ from our S
        assert_eq!(
            take(&mut h, dev(false, false, false, true, b"hello")).data,
            b"hello"
        );
        let f = h.frame(&mut out);
        assert_eq!(f[0] & BIT_S, BIT_S);
        assert_eq!(&f[1..4], &[1, 0, b'q']);
        // its SYN resent: a duplicate
        assert!(
            take(&mut h, dev(false, false, false, true, b"hello"))
                .data
                .is_empty()
        );
    }
}
