//! en: The HID serial (`monitor --source hid`): a serial over the board's own USB as 64-byte HID
//! feature reports carrying dmseq-like frames, found by usage page 0xFF32 / usage 0x52. The device
//! side may be USB done in software (ArduinoCore-CH32RV's SerialSoftUSB on a V003) or a USB
//! peripheral; the host sees the same frames. The convention is ArduinoCore-CH32RV's "HID Serial"
//! (docs/hid-serial.md).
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
//! ja: HID のシリアル(`monitor --source hid`)。board 自身の USB の 64 byte の HID feature 報告で dmseq
//! に似たフレームを運ぶ。usage page 0xFF32 / usage 0x52 で探す。device 側はソフトの USB(V003 の
//! SerialSoftUSB)でも USB の周辺でもよく、host からは同じ。約束事は ArduinoCore-CH32RV の「HID シリアル」(docs/hid-serial.ja.md)。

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

/// en: The serial's HID feature reports: through hidraw (hidapi), or - Linux, where the hidraw node
/// does not open (no udev rule for it) - as class control requests on the USB node.
/// ja: シリアルの HID feature 報告。hidraw(hidapi)か、hidraw が開けない Linux では USB ノードの
/// class の制御要求で。
enum Port {
    Hid(hidapi::HidDevice),
    Usb(ch32rv_usb::hid::HidControl),
}

impl Port {
    /// One GET and the length the OS gave (hidraw / hidapi: with the report-ID byte).
    fn get_sized(&self) -> Result<(usize, Option<[u8; REPORT]>), String> {
        match self {
            Port::Hid(d) => {
                let mut b = [0u8; REPORT + 1];
                let n = d.get_feature_report(&mut b).map_err(|e| e.to_string())?;
                Ok((
                    n,
                    if n == REPORT + 1 {
                        b[1..].try_into().ok()
                    } else {
                        None
                    },
                ))
            }
            Port::Usb(h) => {
                let v = h.get_feature(REPORT as u16).map_err(|e| e.to_string())?;
                Ok((v.len(), v.as_slice().try_into().ok()))
            }
        }
    }

    fn set(&self, f: &[u8; REPORT]) -> Result<(), String> {
        match self {
            Port::Hid(d) => {
                let mut b = [0u8; REPORT + 1];
                b[1..].copy_from_slice(f);
                d.send_feature_report(&b).map_err(|e| e.to_string())
            }
            Port::Usb(h) => h.set_feature(f).map_err(|e| e.to_string()),
        }
    }
}

/// How `monitor --source hid` picks the device.
pub(crate) enum Which {
    /// The one with the serial's usage page / usage.
    Usage,
    /// `--port VID:PID` (the first listed).
    UsbId(u16, u16),
    /// `--port <path>` as hidapi lists it.
    Path(String),
    /// The one at a USB position (`ch32rv-hid://<topology>`).
    At(String),
}

impl std::fmt::Display for Which {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Which::Usage => write!(
                f,
                "no board with the HID serial is connected, or more than one is (usage page {USAGE_PAGE:#06x} / usage {USAGE:#04x})"
            ),
            Which::UsbId(v, p) => write!(f, "no HID device {v:04x}:{p:04x}"),
            Which::Path(p) => write!(f, "no HID device at {p}"),
            Which::At(t) => write!(f, "no HID serial at USB position {t}"),
        }
    }
}

/// What a listed HID interface is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An application with the HID serial (usage page 0xFF32 / usage 0x52).
    App,
    /// An rv003usb-style HID bootloader, by its report descriptor
    /// (`ch32rv_boot::is_bootloader_descriptor`).
    Bootloader,
}

/// A HID serial or HID bootloader as listed: where it is and what it is.
pub(crate) struct Found {
    pub path: String,
    pub vid: u16,
    pub pid: u16,
    pub kind: Kind,
    /// Its USB position, where it can be told (see [`list`]).
    pub topology: Option<String>,
    /// Why there is no position (for `monitor list`).
    pub why_no_position: Option<String>,
    /// Its HID usage page / usage, as hidapi reports them.
    pub usage: (u16, u16),
}

/// en: The HID serials (usage page / usage) and the HID bootloaders known by their report
/// descriptor connected, each with its USB position: on Linux the USB device whose sysfs holds
/// its hidraw node (the deepest, as the hubs above list it too); elsewhere the one USB device with
/// its VID:PID when exactly one listed interface has that VID:PID (two alike boards cannot be
/// told apart there).
/// ja: 接続された HID シリアル(usage で)と、記述子で分かる HID bootloader、その USB の位置。Linux は
/// hidraw を持つ USB device(いちばん深いもの)、ほかの OS は同じ VID:PID のものが 1 台ずつのときだけ。
pub(crate) fn list() -> Vec<Found> {
    if ch32rv_usb::replay::active() {
        return Vec::new();
    }
    listed()
}

/// en: From sysfs alone: hidapi's list and the search for each one's USB device took 0.3 s to over
/// 1 s on a machine with ~200 USB nodes, and a listing (the IDE's ports) runs this every second.
/// ja: sysfs だけから。hidapi の一覧と USB device の照合は、USB の node が約 200 の PC で 0.3〜1 秒超
/// かかり、IDE のポートの一覧は毎秒これを呼ぶ。
#[cfg(target_os = "linux")]
fn listed() -> Vec<Found> {
    ch32rv_usb::hidraw::all()
        .into_iter()
        .filter_map(|(topology, n)| {
            let (kind, usage) = if n.usages().contains(&(USAGE_PAGE, USAGE)) {
                (Kind::App, (USAGE_PAGE, USAGE))
            } else if ch32rv_boot::is_bootloader_node(&n) {
                (Kind::Bootloader, ch32rv_boot::BOOTLOADER_USAGE)
            } else {
                return None;
            };
            let why_no_position = topology
                .is_none()
                .then(|| format!("{} is not on USB", n.path));
            Some(Found {
                path: n.path,
                vid: n.vid,
                pid: n.pid,
                kind,
                topology,
                why_no_position,
                usage,
            })
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn listed() -> Vec<Found> {
    let Ok(api) = hidapi::HidApi::new() else {
        return Vec::new();
    };
    let mut found: Vec<Found> = api
        .device_list()
        .filter_map(|d| {
            let kind = if d.usage_page() == USAGE_PAGE && d.usage() == USAGE {
                Kind::App
            } else if ch32rv_boot::is_bootloader_descriptor(d.usage_page(), d.usage(), d.path()) {
                Kind::Bootloader
            } else {
                return None;
            };
            Some(Found {
                path: d.path().to_string_lossy().into_owned(),
                vid: d.vendor_id(),
                pid: d.product_id(),
                kind,
                topology: None,
                why_no_position: None,
                usage: (d.usage_page(), d.usage()),
            })
        })
        .collect();
    let devs = ch32rv_usb::device::enumerate().unwrap_or_default();
    let ids: Vec<(u16, u16)> = found.iter().map(|f| (f.vid, f.pid)).collect();
    for f in &mut found {
        // en: The OS's own link from the HID interface to its USB device (Linux sysfs, Windows
        // devnode parents); failing that, the one USB device with its VID:PID when exactly one
        // listed interface has that VID:PID.
        // ja: OS の対応(Linux の sysfs、Windows の devnode の親)。無ければ VID:PID が 1 台ずつのとき。
        match ch32rv_usb::device_of_hid(&devs, &f.path) {
            Ok(d) => f.topology = Some(d.topology()),
            Err(e) => {
                let usb: Vec<_> = devs
                    .iter()
                    .filter(|d| (d.vid(), d.pid()) == (f.vid, f.pid))
                    .collect();
                let hids = ids.iter().filter(|&&i| i == (f.vid, f.pid)).count();
                match usb.as_slice() {
                    [d] if hids == 1 => f.topology = Some(d.topology()),
                    _ => {
                        f.why_no_position = Some(format!(
                            "{e}; {} USB device(s) and {hids} such HID interface(s) are {:04x}:{:04x}",
                            usb.len(),
                            f.vid,
                            f.pid
                        ));
                    }
                }
            }
        }
    }
    found
}

/// en: Open the one device `which` names. `Ok(None)`: none (or, by usage, more than one).
/// ja: `which` の device を開く。`Ok(None)`: 無い(usage では 2 台以上も)。
fn open(which: &Which) -> Result<Option<Port>, String> {
    #[cfg(target_os = "linux")]
    if let Which::At(t) = which {
        return open_linux_at(t);
    }
    let api = hidapi::HidApi::new().map_err(|e| e.to_string())?;
    let at_path = match which {
        Which::At(t) => match list()
            .into_iter()
            .find(|f| f.kind == Kind::App && f.topology.as_deref() == Some(t))
        {
            Some(f) => Some(f.path),
            None => return Ok(None),
        },
        _ => None,
    };
    let mut found = api.device_list().filter(|d| match which {
        Which::Usage => d.usage_page() == USAGE_PAGE && d.usage() == USAGE,
        Which::UsbId(v, p) => d.vendor_id() == *v && d.product_id() == *p,
        Which::Path(p) => d.path().to_string_lossy() == p.as_str(),
        Which::At(_) => Some(d.path().to_string_lossy().into_owned()) == at_path,
    });
    let info = match (found.next(), found.next(), which) {
        (Some(i), None, _) => i,
        (Some(i), Some(_), Which::UsbId(..) | Which::Path(_) | Which::At(_)) => i,
        _ => return Ok(None),
    };
    let hid_err = match info.open_device(&api) {
        Ok(d) => return Ok(Some(Port::Hid(d))),
        Err(e) => e,
    };
    // en: The USB device that owns this hidraw node (one VID:PID may be on several): the deepest
    // one listing it, as the hubs above it list it too.
    // ja: この hidraw の USB device(上のハブも配下として持つので、いちばん深いもの)。
    let node = info.path().to_string_lossy().into_owned();
    let number = u8::try_from(info.interface_number()).unwrap_or(0);
    let devs = ch32rv_usb::device::enumerate().map_err(|e| e.to_string())?;
    let Some(dev) = devs
        .iter()
        .filter(|d| d.hidraw_nodes().contains(&node))
        .max_by_key(|d| d.topology().len())
    else {
        return Err(format!("opening the HID serial failed: {hid_err}"));
    };
    ch32rv_usb::hid::HidControl::open(dev, number)
        .map(|h| Some(Port::Usb(h)))
        .map_err(|e| format!("opening the HID serial failed: {hid_err}; {e}"))
}

/// en: Linux: the HID serial at a USB position, from that device's own sysfs
/// ([`ch32rv_usb::hidraw`]); through its USB node when the hidraw one does not open.
/// ja: Linux: その位置の HID シリアル(その device の sysfs だけを見る)。hidraw が開けなければ USB ノードで。
#[cfg(target_os = "linux")]
fn open_linux_at(topology: &str) -> Result<Option<Port>, String> {
    if ch32rv_usb::replay::active() {
        return Ok(None);
    }
    let is_serial = |n: &ch32rv_usb::hidraw::HidNode| n.usages().contains(&(USAGE_PAGE, USAGE));
    let (node, hid_err) = match ch32rv_boot::open_hid_at(topology, is_serial) {
        None => return Ok(None),
        Some((_, Ok(d))) => return Ok(Some(Port::Hid(d))),
        Some((node, Err(e))) => (node, e),
    };
    let devs = ch32rv_usb::device::enumerate().map_err(|e| e.to_string())?;
    let Some(dev) = devs.iter().find(|d| d.topology() == topology) else {
        return Err(format!("opening the HID serial failed: {hid_err}"));
    };
    ch32rv_usb::hid::HidControl::open(dev, node.interface)
        .map(|h| Some(Port::Usb(h)))
        .map_err(|e| format!("opening the HID serial failed: {hid_err}; {e}"))
}

/// What one poll gave.
pub(crate) struct Step {
    /// What the device sent (a newline first where it discarded output mid-line).
    pub data: Vec<u8>,
    /// Nothing either way: the caller may wait a little before the next poll.
    pub idle: bool,
}

/// en: An open HID serial: the port and the host's side of the frames, polled one SET + GET at a
/// time (the CLI's monitor and the IDE's alike).
/// ja: 開いた HID シリアル。1 回の poll(SET と GET)ずつ進める(CLI と IDE の monitor が共に使う)。
pub(crate) struct Link {
    port: Port,
    host: Host,
    mid_line: bool,
    losses: source::Losses,
    last_ok: Instant,
    /// Polls since the last valid frame.
    misses: u32,
    trace: bool,
    started: Instant,
    polls: u64,
    set_err: u64,
    get_err: u64,
    bad: u64,
    /// The slowest SET / GET, and how many took 50 ms or more.
    set_max: Duration,
    get_max: Duration,
    slow: u64,
}

/// How long a HID serial may give no valid frame before it counts as gone.
const SILENT_LIMIT: Duration = Duration::from_secs(3);
/// en: ... and over at least this many polls: one transfer the OS gives up on after its own
/// timeout (Windows: a GET_REPORT that never answered came back after 5 s, and the next ones
/// went through) is not a device that has gone.
/// ja: ...かつ、この回数以上の poll で。OS が自分の時間切れであきらめた 1 回(Windows で 5 秒かかって
/// 返った GET。次からは通った)は、居なくなったデバイスではない。
const SILENT_POLLS: u32 = 3;

impl Link {
    pub(crate) fn open(which: &Which) -> Result<Option<Link>, String> {
        Ok(open(which)?.map(|port| Link {
            port,
            host: Host::default(),
            mid_line: false,
            losses: Default::default(),
            last_ok: Instant::now(),
            misses: 0,
            trace: std::env::var_os("CH32RV_HID_TRACE").is_some(),
            started: Instant::now(),
            polls: 0,
            set_err: 0,
            get_err: 0,
            bad: 0,
            set_max: Duration::ZERO,
            get_max: Duration::ZERO,
            slow: 0,
        }))
    }

    /// Over the USB node (the kernel's HID driver detached until this is dropped).
    pub(crate) fn over_usb_node(&self) -> bool {
        matches!(self.port, Port::Usb(_))
    }

    /// en: One poll: SET what `out` holds (as much as the device has room for), GET. `Err` once
    /// the device has given no valid frame for [`SILENT_LIMIT`].
    /// ja: 1 回の poll。`out` から(device の空きだけ)SET して GET。有効なフレームが 3 秒無ければ `Err`。
    pub(crate) fn step(&mut self, out: &mut Vec<u8>) -> Result<Step, String> {
        self.polls += 1;
        // en: The trace gives each SET / GET its start (ms since open), how long it took and,
        // for a failure, what the OS said - what a host that sends little (Windows) needs.
        // ja: トレースは SET / GET ごとに開始時刻(開いてからの ms)、かかった時間、失敗なら OS の言葉。
        if self.host.synced() {
            let f = self.host.frame(out);
            let at = self.started.elapsed();
            let t0 = Instant::now();
            let r = self.port.set(&f);
            let took = t0.elapsed();
            self.note(took, true);
            if self.trace {
                match &r {
                    Ok(()) => eprintln!(
                        "{:>8.1} SET ok {:.1} ms {}",
                        at.as_secs_f64() * 1e3,
                        took.as_secs_f64() * 1e3,
                        hex(&f)
                    ),
                    Err(e) => eprintln!(
                        "{:>8.1} SET error {:.1} ms: {e}",
                        at.as_secs_f64() * 1e3,
                        took.as_secs_f64() * 1e3
                    ),
                }
            }
            if r.is_err() {
                self.set_err += 1;
            }
        }
        let at = self.started.elapsed();
        let t0 = Instant::now();
        let sized = self.port.get_sized();
        let took = t0.elapsed();
        self.note(took, false);
        if self.trace {
            let (ms, d) = (at.as_secs_f64() * 1e3, took.as_secs_f64() * 1e3);
            match &sized {
                Ok((_, Some(b))) => eprintln!("{ms:>8.1} GET ok {d:.1} ms {}", hex(b)),
                Ok((n, None)) => {
                    eprintln!("{ms:>8.1} GET length {n} (not {}) {d:.1} ms", REPORT + 1)
                }
                Err(e) => eprintln!("{ms:>8.1} GET error {d:.1} ms: {e}"),
            }
        }
        let r = sized.map(|(_, f)| f);
        let mut data = Vec::new();
        // Counted as missed until a valid frame resets it below.
        self.misses += 1;
        match r {
            Ok(Some(buf)) => match parse(&buf) {
                Some(f) => {
                    self.last_ok = Instant::now();
                    self.misses = 0;
                    let t = self.host.take(&f);
                    if t.discarded {
                        self.losses.discarded();
                        if self.mid_line {
                            data.push(b'\n');
                        }
                    }
                    if let Some(&last) = t.data.last() {
                        self.losses.heard();
                        self.mid_line = last != b'\n';
                    }
                    data.extend_from_slice(&t.data);
                }
                None => self.bad += 1,
            },
            Ok(None) => self.bad += 1,
            Err(_) => self.get_err += 1,
        }
        if self.last_ok.elapsed() > SILENT_LIMIT && self.misses >= SILENT_POLLS {
            return Err("the HID serial stopped answering for 3 s".to_owned());
        }
        // en: Only a poll with nothing either way leaves time for the device's own work: data that
        // came in, or still to go out (pending, unacked), polls again at once.
        // ja: どちらにも何も無い poll の後だけ待ってよい。受けたばかり・送りかけがあればすぐ次を poll する。
        let idle = data.is_empty()
            && out.is_empty()
            && self.host.pending.is_empty()
            && self.host.requeue.is_empty();
        Ok(Step { data, idle })
    }

    /// What of the device's output did not arrive ([`source::Losses::take`]).
    pub(crate) fn take_losses(&mut self, last: bool) -> Vec<(&'static str, String)> {
        self.losses.take(last)
    }

    fn note(&mut self, took: Duration, set: bool) {
        let max = if set {
            &mut self.set_max
        } else {
            &mut self.get_max
        };
        *max = (*max).max(took);
        if took >= Duration::from_millis(50) {
            self.slow += 1;
        }
    }

    fn stats(&self) -> String {
        format!(
            "hid: {} polls in {:.1} s, SET errors {}, GET errors {}, bad frames {}; slowest SET {:.1} ms, GET {:.1} ms, {} call(s) of 50 ms or more",
            self.polls,
            self.started.elapsed().as_secs_f64(),
            self.set_err,
            self.get_err,
            self.bad,
            self.set_max.as_secs_f64() * 1e3,
            self.get_max.as_secs_f64() * 1e3,
            self.slow
        )
    }
}

/// en: `monitor --source hid [--port VID:PID|<path>]`.
/// ja: `monitor --source hid [--port VID:PID|<path>]`。
pub(crate) fn run(cli: &Cli, which: Which, deadline: Option<Instant>) -> ExitCode {
    const CMD: &str = "monitor";
    let mut link = match Link::open(&which) {
        Ok(Some(d)) => d,
        Ok(None) => {
            let hint = matches!(which, Which::Usage)
                .then_some("is the sketch running? name one with --port VID:PID or its HID path");
            return fail(cli, CMD, ErrorKind::DeviceNotFound, which.to_string(), hint);
        }
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceNotFound, e, None),
    };
    if !cli.json {
        eprintln!("monitor: HID serial (feature reports) (Ctrl-C to stop)");
    }
    let mut sink = Sink::new(cli, "hid");
    let input = source::spawn_reader(std::io::stdin());
    let mut out = Vec::new();
    // en: Over the USB node the kernel's HID driver is detached while we run and put back when
    // the port is dropped; a Ctrl-C (or SIGTERM) that killed the process would leave the device
    // without its hidraw node - and this command unable to find it again until it is re-plugged.
    // So both end the loop instead.
    // ja: USB ノード経由ではカーネルの HID ドライバを外して走り、port を落とすと戻す。Ctrl-C で
    // プロセスが死ぬと hidraw が無いまま残り(挿し直すまで次の monitor が見つけられない)ので、
    // Ctrl-C / SIGTERM はループを終えるだけにする。
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if link.over_usb_node() {
        let s = std::sync::Arc::clone(&stop);
        let _ = ctrlc::set_handler(move || s.store(true, std::sync::atomic::Ordering::Relaxed));
    }
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed)
            || deadline.is_some_and(|dl| Instant::now() >= dl)
        {
            break;
        }
        source::drain_input(&input, &mut out);
        match link.step(&mut out) {
            Ok(st) => {
                sink.warn_all(link.take_losses(false));
                sink.write(&st.data);
                if st.idle {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Err(e) => {
                sink.finish();
                return fail(cli, CMD, ErrorKind::TransferFailed, e, None);
            }
        }
    }
    sink.warn_all(link.take_losses(true));
    sink.finish();
    if std::env::var_os("CH32RV_HID_STATS").is_some() {
        eprintln!("{}", link.stats());
    }
    ExitCode::SUCCESS
}

use std::process::ExitCode;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const BIT_CMD: u8 = 1 << 2;

/// en: The frame that asks the application to enter its bootloader (CMD with payload 'B'),
/// numbered as a resync from the device frame `f`: S = not its A, A = not its S, so the device
/// takes it as new whatever it last took.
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

/// en: Ask the application with the HID serial (usage page / usage) at `at` - or the only one
/// when no position is named - to enter its bootloader: GET to learn its numbers, then SET the CMD
/// 'B' frame (tried again on a failed SET: rv003usb misses some). ArduinoCore-CH32RV's
/// SerialSoftUSB reboots into its bootloader once the SET's status stage is done and sends no
/// reply frame. `Ok(false)`: none (or more than one) to ask. Replay never asks.
/// ja: その位置の(位置が無ければ唯一の)HID シリアルのアプリに bootloader へ入れと頼む。GET で
/// 番号を知り、CMD 'B' を SET(rv003usb は SET を取りこぼすので、失敗なら送り直す)。SerialSoftUSB
/// は SET の status stage を終えてから bootloader へ再起動し、返事のフレームは無い。
pub(crate) fn request_bootloader(at: Option<&str>) -> Result<bool, String> {
    if ch32rv_usb::replay::active() {
        return Ok(false);
    }
    let which = at.map_or(Which::Usage, |t| Which::At(t.to_owned()));
    let Some(port) = open(&which)? else {
        return Ok(false);
    };
    exchange(
        || port.get_sized().ok().and_then(|(_, f)| f),
        |f| port.set(f),
    )
}

/// en: GET until a valid frame, then SET the CMD 'B' frame numbered from it.
/// ja: 有効なフレームまで GET、それから番号を合わせた CMD 'B' を SET。
fn exchange(
    mut get: impl FnMut() -> Option<[u8; REPORT]>,
    mut set: impl FnMut(&[u8; REPORT]) -> Result<(), String>,
) -> Result<bool, String> {
    let cmd = (0..5)
        .find_map(|_| get().and_then(|g| parse(&g).map(|f| boot_command(&f))))
        .ok_or_else(|| "the HID serial gave no valid frame".to_owned())?;
    let mut last = Ok(());
    for _ in 0..5 {
        last = set(&cmd);
        if last.is_ok() {
            break;
        }
    }
    last.map_err(|e| format!("sending the bootloader request failed: {e}"))?;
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

    #[test]
    fn exchange_sets_once_and_retries_a_failed_set() {
        let d = dev(true, false, false, false, b"");
        let mut sets = 0;
        let r = exchange(
            || Some(d),
            |c| {
                sets += 1;
                assert_eq!(c[3], b'B');
                if sets < 3 {
                    Err("EPIPE".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(r, Ok(true));
        assert_eq!(sets, 3);
        assert!(exchange(|| None, |_| Ok(())).is_err());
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
