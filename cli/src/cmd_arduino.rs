//! en: `arduino discovery` / `arduino monitor` (docs/cli.ja.md §4.11): the Arduino Pluggable
//! Discovery and Monitor protocols (line-based stdio JSON). Discovery exposes each WCH probe as a
//! `wchlink://<serial>` port; Monitor serves the IDE's Serial Monitor from the probe's CDC (uart /
//! sdi) or the DMI sources (dmdata / dmseq / rtt), both ways (what the user types reaches the
//! sketch). Machine-facing: never mixes human text onto stdout.
//! ja: `arduino discovery`/`monitor`。Arduino の Pluggable Discovery/Monitor プロトコル(行単位の
//! stdio JSON)。discovery は各 WCH probe を `wchlink://<serial>` port として公開、monitor は DMI
//! IDE の Serial Monitor を probe の CDC(uart / sdi)か DMI の source(dmdata / dmseq / rtt)で
//! 双方向に提供する。

use std::io::{BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

use crate::args::Cli;

/// `arduino discovery`: the Pluggable Discovery protocol over stdio.
pub fn discovery(_cli: &Cli) -> ExitCode {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let say = |v: &Value| {
        if let Ok(mut o) = out.lock() {
            emit(&mut *o, v);
        }
    };
    // The sync watcher's stop flag. Not joined: a round may be reading a probe for a few seconds,
    // and the answer to STOP / QUIT must not wait for it; the round checks the flag before it
    // says anything.
    let mut sync: Option<Arc<AtomicBool>> = None;
    let stop_sync = |sync: &mut Option<Arc<AtomicBool>>| {
        if let Some(stop) = sync.take() {
            stop.store(true, Ordering::SeqCst);
        }
    };
    for line in stdin_lines_or_exit() {
        let word = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        match word.as_str() {
            "" => {}
            "HELLO" => say(&json!({"eventType":"hello","protocolVersion":1,"message":"OK"})),
            "START" => say(&json!({"eventType":"start","message":"OK"})),
            "STOP" => {
                stop_sync(&mut sync);
                say(&json!({"eventType":"stop","message":"OK"}));
            }
            "LIST" => say(&json!({"eventType":"list","ports": list_ports()})),
            "START_SYNC" => {
                stop_sync(&mut sync);
                say(&json!({"eventType":"start_sync","message":"OK"}));
                let stop = Arc::new(AtomicBool::new(false));
                let (o, s) = (out.clone(), stop.clone());
                std::thread::spawn(move || sync_watch(o, s));
                sync = Some(stop);
            }
            "QUIT" => {
                stop_sync(&mut sync);
                say(&json!({"eventType":"quit","message":"OK"}));
                return ExitCode::SUCCESS;
            }
            other => say(
                &json!({"eventType": other.to_ascii_lowercase(), "error": true, "message": format!("unknown command {other}")}),
            ),
        }
    }
    ExitCode::SUCCESS
}

/// en: How long one command may still run after stdin closed before the process ends anyway.
/// A LIST over many probes takes seconds (6 s on the bench); a stuck one never ends.
/// ja: stdin が閉じた後、1 つのコマンドをどれだけ待ってから終えるか。
/// en: `hid` is the board's own USB, not something a probe's port serves.
/// ja: `hid` は board 自身の USB で、probe の口が出すものではない。
const HID_NOT_A_PROBE: &str =
    "hid is the board's own USB, not a probe's source: use `ch32rv monitor --source hid`";

const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// en: stdin's lines, read on a thread of their own, so that stdin closing (arduino-cli quit or
/// died) is seen even while a command is stuck - a LIST waiting on a probe or on USB. The lines
/// already read are still answered; but when one command is still running [`ORPHAN_GRACE`] after
/// stdin closed, the process ends, so a discovery never outlives its IDE holding a port.
/// ja: stdin の行を別の thread で読む。stdin が閉じても読んだ行には答えるが、閉じた後 1 つの
/// コマンドが 30 秒を超えて終わらなければプロセスを終える(IDE より長く port を持って残らない)。
struct StdinLines {
    rx: std::sync::mpsc::Receiver<String>,
    /// Milliseconds since `epoch` when the command now running started; 0 while waiting.
    busy_since: std::sync::Arc<std::sync::atomic::AtomicU64>,
    epoch: std::time::Instant,
}

impl Iterator for StdinLines {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        use std::sync::atomic::Ordering;
        self.busy_since.store(0, Ordering::Relaxed);
        let line = self.rx.recv().ok()?;
        let now = (self.epoch.elapsed().as_millis() as u64).max(1);
        self.busy_since.store(now, Ordering::Relaxed);
        Some(line)
    }
}

fn stdin_lines_or_exit() -> StdinLines {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (tx, rx) = std::sync::mpsc::channel();
    let busy_since = std::sync::Arc::new(AtomicU64::new(0));
    let epoch = std::time::Instant::now();
    let busy = busy_since.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                return;
            }
        }
        drop(tx);
        // stdin closed: the lines read are answered, a command stuck past the grace is not.
        let closed = epoch.elapsed();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let since = busy.load(Ordering::Relaxed);
            if since == 0 {
                continue;
            }
            let started = std::time::Duration::from_millis(since).max(closed);
            if epoch.elapsed().saturating_sub(started) > ORPHAN_GRACE {
                std::process::exit(0);
            }
        }
    });
    StdinLines {
        rx,
        busy_since,
        epoch,
    }
}

/// Enumerate WCH probes as Pluggable-Discovery ports (from USB descriptors only - no AttachChip,
/// so it never disturbs an in-flight upload/monitor on the same probe).
pub(crate) fn list_ports() -> Vec<Value> {
    // One USB enumeration for the whole listing (it asked for 49, 6-30 s on a bench of ~200
    // devices, past arduino-cli's 10 s for a LIST). ja: 一覧全体で USB の列挙を 1 回に。
    ch32rv_usb::with_one_enumeration(|| {
        let mut ports = wchlink_ports();
        ports.extend(oep_ports());
        ports.extend(crate::cmd_ota::ota_ports());
        ports.extend(hid_ports());
        ports.extend(isp_route_ports());
        ports.extend(crate::cmd_iap::iap_ports());
        ports.push(waiting_port());
        ports
    })
}

/// en: The port that is always listed (docs/freeze-decisions.ja.md §2): uploading through it waits
/// for the board's own USB bootloader - the factory ISP, or the HID bootloader on a board that has
/// one (boards.txt picks the tool) - which the user brings up after pressing Upload. It is there
/// with nothing connected, so the IDE can keep it selected; a probe is never written through it.
/// ja: いつも一覧にある待つポート。押してから BOOT で入れたボードのブートローダーに書く。
fn waiting_port() -> Value {
    json!({
        "address": format!("{}{}", crate::cmd_isp::BOOTLOADER_SCHEME, crate::cmd_isp::WAIT_FOR_BOOT),
        "label": "USB bootloader (waits for BOOT)",
        "protocol": "ch32rv-bootloader",
        "protocolLabel": "CH32RV USB bootloader",
        "properties": {},
    })
}

/// en: OEP probes (`crate::oep::is_oep_device`) as one `oep://<probe>[/<port>]` port per port its
/// labels name. The labels are read lock-free - through the probe's broker when one runs (never started
/// here), else on its serial port opened briefly - and when the probe cannot be read (another tool
/// holds the port), its last listing stands in for a short while. Plain serial ports are never opened.
/// ja: OEP の probe を、ラベルが名指すポートごとに `oep://<probe>[/<port>]` で出す。ラベルは lock 無しで読む
/// (ブローカーが動いていればそこ経由、ここでは起動しない。無ければ serial port を短く開く)。読めなければ
/// 少しの間だけ前回の一覧。普通の serial port は開かない。
/// en: Whether this user may not read and write the serial port `path` (checked without opening
/// it: an open would toggle its modem lines).
/// ja: この利用者が serial port `path` を読み書きできないか(開かずに調べる。開くと modem 線が動く)。
#[cfg(unix)]
fn no_access(path: &str) -> bool {
    use rustix::fs::{Access, access};
    matches!(
        access(path, Access::READ_OK | Access::WRITE_OK),
        Err(e) if e == rustix::io::Errno::ACCESS || e == rustix::io::Errno::PERM
    )
}

#[cfg(not(unix))]
fn no_access(_path: &str) -> bool {
    false
}

fn oep_ports() -> Vec<Value> {
    let mut out = Vec::new();
    let devices = crate::oep::oep_devices();
    let on_usb: Vec<String> = devices.iter().map(crate::oep::probe_id).collect();
    // All at once: one after another, 13 probes took over 14 s on a busy machine.
    let reads: Vec<_> = devices
        .into_iter()
        .map(|dev| with_this_enumeration(move || oep_device_ports(dev)))
        .collect();
    for r in reads {
        out.extend(r.join().unwrap_or_default());
    }
    out.extend(net_oep_ports(&on_usb));
    out
}

/// `f` on a thread of its own, with this thread's enumeration ([`ch32rv_usb::with_one_enumeration`]).
fn with_this_enumeration<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let snapshot = ch32rv_usb::current_enumeration();
    std::thread::spawn(move || match snapshot {
        Some(devs) => ch32rv_usb::with_enumeration(devs, f),
        None => f(),
    })
}

/// One USB OEP probe's ports (its labels read), or the unit when this user may not open it.
fn oep_device_ports(dev: ch32rv_usb::UsbDeviceInfo) -> Vec<Value> {
    let mut out = Vec::new();
    // A probe without a CDC (vendor bulk / HID only) is listed too, without a serial port.
    let path = crate::oep::oep_port(&dev);
    let id = crate::oep::probe_id(&dev);
    let denied = path.as_deref().is_some_and(no_access);
    let read = if denied {
        None
    } else {
        read_oep_listing_within(dev.clone(), path.clone(), OEP_LISTING_WITHIN)
    };
    let listed = listing_or_recent(read, &id);
    // en: A probe this user may not open (no udev rule) is still shown, as the unit, with the
    // reason in its label: its ports cannot be read, and leaving it out made the probe look
    // absent with nothing saying why. Opening it fails with the exact fix.
    // ja: 開く権限の無い probe(udev のルールが無い)も、unit として理由を label に添えて出す。
    // 口は読めず、出さないと probe が無いように見えて理由も分からなかった。開けば直し方が出る。
    if listed.is_empty() && denied {
        out.push(json!({
            "address": format!("oep://{id}"),
            "label": format!("OEP probe {id} (no permission: udev rules missing)"),
            "protocol": "oep",
            "protocolLabel": "OEP probe",
            "hardwareId": id,
            "properties": {
                "vid": format!("0x{:04x}", dev.vid()),
                "pid": format!("0x{:04x}", dev.pid()),
                "port": path,
                "error": "permission",
                "fix": crate::session::access_denied_fix(),
            },
        }));
    }
    out.extend(listed);
    out
}

/// en: How often sync mode looks at USB again, and how often it browses the network for OEP probes
/// (a browse takes 600 ms).
/// ja: sync mode が USB を見直す間隔と、ネットワークの OEP の probe を探す間隔(1 回 600 ms)。
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
const SYNC_NET_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// en: How often sync mode asks the network for boards that take the UDP upload (a few small
/// broadcasts), and how many times in a row one may stay silent before its port goes: a board
/// restarts for some 4 s after an upload, and a broadcast may be lost.
/// ja: UDP で書けるボードを探す間隔と、続けて何回答えなければ port を消すか(書き込みの後の
/// 再起動は約 4 秒で、ブロードキャストは失われることもある)。
const SYNC_OTA_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
const OTA_MISSES: u32 = 3;

#[derive(Default)]
struct OtaView {
    /// Each port and how many rounds it has been silent.
    known: Vec<(Value, u32)>,
}

impl OtaView {
    fn heard(&mut self, now: Vec<Value>) {
        for (_, misses) in &mut self.known {
            *misses += 1;
        }
        for p in now {
            match self
                .known
                .iter_mut()
                .find(|(k, _)| k["address"] == p["address"])
            {
                Some(k) => *k = (p, 0),
                None => self.known.push((p, 0)),
            }
        }
        self.known.retain(|(_, misses)| *misses < OTA_MISSES);
    }
}

/// What a thread of sync mode found.
enum Heard {
    /// A USB OEP probe's ports, by its id.
    Oep(String, Vec<Value>),
    Net(Vec<Value>),
    Ota(Vec<Value>),
}

/// en: How long a USB OEP probe that gave no ports is left alone before it is read again (another
/// tool had it, or it was slow on a busy machine). ja: 口を返さなかった OEP の probe を読み直すまで。
const SYNC_OEP_AGAIN: std::time::Duration = std::time::Duration::from_secs(30);

/// en: How many USB OEP probes sync mode reads at a time. Linux opens one hidraw node at a time and
/// takes 50 ms for each, and what is written to the open ones waits meanwhile: with 13 probes at
/// once none was known before the last had been opened. Two, so that one that hangs does not stop
/// the rest. ja: sync mode が同時に読む USB の OEP の probe の数。Linux は hidraw を 1 つずつ、
/// 1 つ 50 ms で開き、その間は開いてあるものへの書き込みも待つ(13 台を同時に始めると、最後の 1 台を
/// 開くまで 1 台も分からなかった)。1 台が止まっても残りが進むように 2。
const SYNC_OEP_READERS: usize = 2;

/// en: Sync mode's view of the ports. USB is enumerated every round (it opens nothing), and what
/// that alone tells - WCH-Links, HID / ISP bootloaders, CH32RV applications, the waiting port - is
/// said first, so that a port is known within arduino-cli's 1 s wait at an upload (one not yet
/// known goes out with the protocol `serial`, or fails with `port not found`). Everything slower
/// has a thread of its own and is said when it comes: a USB OEP probe's labels, read once when it
/// appears (a read opens its serial port) and kept while it stays; the network's OEP probes and
/// the boards that take the UDP upload, asked now and then.
/// ja: sync mode の一覧。USB は毎回列挙し(何も開かない)、それだけで分かるものを先に出す(書き込みの
/// 時の arduino-cli の待ちは 1 秒。まだ知らない port は protocol `serial` になるか `port not found`
/// になる)。遅いものは別々の thread で調べ、分かったものから出す: USB の OEP の probe のラベル(現れた
/// ときに 1 回だけ読み、居る間は覚えておく。serial port を開くので)、ネットワークの OEP の probe と
/// UDP で書けるボード(時々探す)。
struct SyncView {
    /// The ports the last enumeration told.
    quick: Vec<Value>,
    /// The USB OEP probes there by the last enumeration.
    on_usb: Vec<String>,
    oep: std::collections::HashMap<String, (Vec<Value>, std::time::Instant)>,
    reading: Vec<String>,
    net: Vec<Value>,
    ota: OtaView,
    /// When the network was last asked; none is asked while one is out.
    net_at: Option<std::time::Instant>,
    ota_at: Option<std::time::Instant>,
    asking: (bool, bool),
    say: std::sync::mpsc::Sender<Heard>,
    hear: std::sync::mpsc::Receiver<Heard>,
}

impl SyncView {
    fn new() -> Self {
        let (say, hear) = std::sync::mpsc::channel();
        Self {
            quick: Vec::new(),
            on_usb: Vec::new(),
            oep: std::collections::HashMap::new(),
            reading: Vec::new(),
            net: Vec::new(),
            ota: OtaView::default(),
            net_at: None,
            ota_at: None,
            asking: (false, false),
            say,
            hear,
        }
    }

    /// en: One enumeration: the quick ports, told to `now` before the reads it leads to start (they
    /// compete for a busy machine). ja: 1 回の列挙。すぐ分かる port を `now` に渡してから、読み始める。
    fn look(&mut self, mut now: impl FnMut(&Self)) {
        ch32rv_usb::with_one_enumeration(|| {
            self.quick = wchlink_ports();
            self.quick.extend(hid_ports());
            self.quick.extend(isp_route_ports());
            self.quick.extend(crate::cmd_iap::iap_ports());
            self.quick.push(waiting_port());
            let devices = crate::oep::oep_devices();
            self.on_usb = devices.iter().map(crate::oep::probe_id).collect();
            let on_usb = &self.on_usb;
            self.oep.retain(|id, (ports, at)| {
                on_usb.contains(id) && (!ports.is_empty() || at.elapsed() < SYNC_OEP_AGAIN)
            });
            now(self);
            let mut unread = std::collections::VecDeque::new();
            for dev in devices {
                let id = crate::oep::probe_id(&dev);
                if !self.oep.contains_key(&id) && !self.reading.contains(&id) {
                    self.reading.push(id.clone());
                    unread.push_back((id, dev));
                }
            }
            let readers = unread.len().min(SYNC_OEP_READERS);
            let unread = std::sync::Arc::new(std::sync::Mutex::new(unread));
            for _ in 0..readers {
                let (say, unread) = (self.say.clone(), unread.clone());
                with_this_enumeration(move || {
                    let next = || unread.lock().ok()?.pop_front();
                    while let Some((id, dev)) = next() {
                        let _ = say.send(Heard::Oep(id, oep_device_ports(dev)));
                    }
                });
            }
        });
        if !self.asking.0 && self.net_at.is_none_or(|t| t.elapsed() >= SYNC_NET_EVERY) {
            self.asking.0 = true;
            let (say, on_usb) = (self.say.clone(), self.on_usb.clone());
            std::thread::spawn(move || say.send(Heard::Net(net_oep_ports(&on_usb))));
        }
        self.ask_ota();
    }

    /// Its answers are due within arduino-cli's 1 s too: also asked before the first look.
    fn ask_ota(&mut self) {
        if !self.asking.1 && self.ota_at.is_none_or(|t| t.elapsed() >= SYNC_OTA_EVERY) {
            self.asking.1 = true;
            let say = self.say.clone();
            std::thread::spawn(move || say.send(Heard::Ota(crate::cmd_ota::ota_ports())));
        }
    }

    /// Take what the threads found, waiting up to `within` for the first; whether anything came.
    fn listen(&mut self, within: std::time::Duration) -> bool {
        let mut next = self.hear.recv_timeout(within).ok();
        let any = next.is_some();
        while let Some(h) = next {
            self.heard(h);
            next = self.hear.try_recv().ok();
        }
        any
    }

    fn heard(&mut self, h: Heard) {
        let now = std::time::Instant::now();
        match h {
            Heard::Oep(id, ports) => {
                self.reading.retain(|r| *r != id);
                // Gone meanwhile: read again if it comes back.
                if self.on_usb.contains(&id) {
                    self.oep.insert(id, (ports, now));
                }
            }
            Heard::Net(ports) => {
                (self.net, self.net_at, self.asking.0) = (ports, Some(now), false);
            }
            Heard::Ota(ports) => {
                self.ota.heard(ports);
                (self.ota_at, self.asking.1) = (Some(now), false);
            }
        }
    }

    fn ports(&self) -> Vec<Value> {
        let mut ports = self.quick.clone();
        for id in &self.on_usb {
            if let Some((p, _)) = self.oep.get(id) {
                ports.extend(p.iter().cloned());
            }
        }
        ports.extend(self.net.iter().cloned());
        ports.extend(self.ota.known.iter().map(|(p, _)| p.clone()));
        ports
    }
}

/// en: The events that take the IDE from `known` to `now`: `remove` for a port gone or changed,
/// then `add` for a port new or changed. ja: `known` から `now` への event。
fn sync_events(known: &[Value], now: &[Value]) -> Vec<Value> {
    let same =
        |a: &Value, b: &Value| a["address"] == b["address"] && a["protocol"] == b["protocol"];
    let mut events = Vec::new();
    for old in known {
        match now.iter().find(|n| same(n, old)) {
            Some(n) if n == old => {}
            _ => events.push(json!({"eventType": "remove", "port": {
                "address": old["address"], "protocol": old["protocol"],
            }})),
        }
    }
    for new in now {
        if !known.iter().any(|o| o == new) {
            events.push(json!({"eventType": "add", "port": new}));
        }
    }
    events
}

/// en: Sync mode (START_SYNC): the ports now as `add` events, then every [`SYNC_EVERY`] the ports
/// that came (`add`) and went (`remove`; a port whose description changed is removed and added
/// again), until `stop` is set. arduino-cli and IDE 2 do not LIST again in sync mode: before this,
/// a device that appeared after the start (a bootloader brought up with BOOT, a probe plugged in)
/// never showed.
/// ja: sync mode。今のポートを `add` で出し、その後 [`SYNC_EVERY`] ごとに、来たもの(`add`)と
/// 消えたもの(`remove`。説明が変わったものは remove して add)を知らせる。arduino-cli と IDE 2 は
/// sync mode では LIST し直さないので、以前は開始の後に現れた device(BOOT で出した bootloader、
/// 挿した probe)が出なかった。
fn sync_watch(
    out: std::sync::Arc<std::sync::Mutex<std::io::Stdout>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    let stopped = || stop.load(Ordering::SeqCst);
    let mut known: Vec<Value> = Vec::new();
    // Said whenever something was found.
    let mut say = |view: &SyncView| {
        let now = view.ports();
        let events = sync_events(&known, &now);
        if !events.is_empty()
            && !stopped()
            && let Ok(mut o) = out.lock()
        {
            for e in &events {
                emit(&mut *o, e);
            }
        }
        known = now;
    };
    let mut view = SyncView::new();
    view.ask_ota();
    while !stopped() {
        view.look(&mut say);
        let until = std::time::Instant::now() + SYNC_EVERY;
        while std::time::Instant::now() < until {
            if stopped() {
                return;
            }
            if view.listen(std::time::Duration::from_millis(100)) {
                say(&view);
            }
        }
    }
}

/// en: How long one USB OEP probe may take to give its labels in a LIST (one takes well under 1 s on the
/// bench). A probe whose USB stalls can hold the open of its serial port in the kernel for about
/// a minute (an ESP32-P4 probe on the bench, 2026-11-20: 55 s), past arduino-cli's 10 s for
/// the whole LIST.
/// ja: LIST で USB の OEP の probe 1 台がラベルを返すまでの時間(台では 1 台 1 秒未満)。USB が
/// 止まった probe は serial port の open をカーネルの中で 1 分近く止める(台の ESP32-P4 の probe、
/// 2026-11-20、55 秒)。
const OEP_LISTING_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);

/// en: [`read_oep_listing`] on a thread of its own: a probe that has not answered `within` counts
/// as unreadable (its recent listing stands in), and its thread is left to finish or stay stuck on
/// its own. The thread uses this one's enumeration ([`ch32rv_usb::with_one_enumeration`]).
/// ja: [`read_oep_listing`] を別の thread で。`within` までに返らなければ読めないものとし(前回の
/// 一覧で代える)、その thread は待たずに放っておく。
fn read_oep_listing_within(
    dev: ch32rv_usb::UsbDeviceInfo,
    path: Option<String>,
    within: std::time::Duration,
) -> Option<Vec<Value>> {
    let snapshot = ch32rv_usb::current_enumeration();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = || read_oep_listing(&dev, path.as_deref());
        let _ = tx.send(match snapshot {
            Some(devs) => ch32rv_usb::with_enumeration(devs, read),
            None => read(),
        });
    });
    rx.recv_timeout(within).ok().flatten()
}

/// How long a probe's last listing stands in for it while it cannot be read (another tool holds
/// it): enough for a short tussle such as one upload, not for a probe that changed meanwhile.
const LISTING_LIFE: std::time::Duration = std::time::Duration::from_secs(30);

/// en: The probe's ports: `read` when it could be read (kept as its last listing, by unit id),
/// else that last listing while it is younger than [`LISTING_LIFE`], only its entries that name
/// a port of this very probe, or the probe itself, in today's form (`oep://<unit>[/<port>]`).
/// ja: 読めればそれ(unit id ごとに前回の一覧として残す)。読めなければ 30 秒以内の前回の一覧を、
/// 同じ probe の今の形のアドレスの分だけ。
fn listing_or_recent(read: Option<Vec<Value>>, unit: &str) -> Vec<Value> {
    let cache = crate::broker::listing_cache(&format!("oep-{}", unit.to_ascii_lowercase()));
    if let Some(ports) = read {
        let _ = ch32rv_usb::create_runtime_dir();
        let _ = std::fs::write(&cache, Value::Array(ports.clone()).to_string());
        return ports;
    }
    let fresh = std::fs::metadata(&cache)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < LISTING_LIFE);
    let Some(Value::Array(ports)) = fresh
        .then(|| std::fs::read_to_string(&cache).ok())
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
    else {
        return Vec::new();
    };
    let whole = format!("oep://{unit}");
    let prefix = format!("{whole}/");
    ports
        .into_iter()
        .filter(|p| {
            p["address"].as_str().is_some_and(|a| {
                a.eq_ignore_ascii_case(&whole)
                    || a.get(..prefix.len())
                        .is_some_and(|h| h.eq_ignore_ascii_case(&prefix))
                        && port_name_ok(&a[prefix.len()..])
            })
        })
        .collect()
}

/// A port name as an address carries it: the `S` of an `S.N` label.
fn port_name_ok(name: &str) -> bool {
    ch32rv_oep::config::port_line(&format!("{name}.x")).is_some()
}

fn read_oep_listing(dev: &ch32rv_usb::UsbDeviceInfo, path: Option<&str>) -> Option<Vec<Value>> {
    // A LIST must stay quick: a probe that does not answer (older firmware, another framing) costs
    // two short waits, not the usual reply timeout twice.
    let mut p = crate::oep::probe_for_listing(dev)?;
    let mut props = json!({
        "vid": format!("0x{:04x}", dev.vid()),
        "pid": format!("0x{:04x}", dev.pid()),
    });
    if let Some(path) = path {
        props["port"] = path.into();
    }
    port_entries(&mut p, &crate::oep::probe_id(dev), &props)
}

/// en: OEP probes on the local network that are not on USB (DNS-SD `_oep._tcp`, oep-spec
/// transports §3), listed like the USB ones: one `oep://<unit_id>[/<port>]` per port, read over TCP
/// (lock-free) after describe confirmed the unit id; its recent listing for a short while when it cannot be read.
/// ja: USB に無い、ネットワークの OEP の probe(DNS-SD)。USB のものと同じくポートごとに出す。
fn net_oep_ports(on_usb: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for f in crate::mdns::browse(std::time::Duration::from_millis(600)) {
        let (Some(unit), Some(addr)) = (f.unit_id.clone(), f.endpoint()) else {
            continue;
        };
        if on_usb.iter().any(|u| u.eq_ignore_ascii_case(&unit)) {
            continue;
        }
        // Through its broker when one runs (never started here), else a brief direct look.
        let target = crate::broker::BrokerTarget::Net {
            addr: addr.clone(),
            unit: unit.clone(),
            via: None,
        };
        let opened = match crate::broker::existing_link_for(&target) {
            Some(l) => ch32rv_oep::session::Probe::connect(l).map_err(|e| e.to_string()),
            None => crate::oep::open_net(&addr, &unit),
        };
        let read = opened.ok().and_then(|mut p| {
            p.link().set_timeout(std::time::Duration::from_millis(500));
            // Not on USB: `oep://` without `via` too (host guide §5.3: one line per place; the
            // address reaches it over the network whatever its IP).
            port_entries(
                &mut p,
                &unit,
                &json!({"tcp": addr, "instance": f.instance, "topology": "network"}),
            )
        });
        out.extend(listing_or_recent(read, &unit));
    }
    out
}

/// en: The probe's ports as discovery ports (host guide §5.3): one `oep://<id>/<port>` per port
/// its labels name (the `S` of the `S.N` labels, as written); a probe naming none is listed as
/// itself, `oep://<id>` (its pins then come from `--pins`). `props` added to each one's
/// properties. Read lock-free, without attaching: the target is not known until a tool attaches.
/// ja: probe の口を discovery の port として出す。ラベルが名指す口ごとに 1 つ。名前つきの口が
/// 無い probe は `oep://<id>` で出す。attach しないので target は分からない。
fn port_entries(p: &mut ch32rv_oep::session::Probe, id: &str, props: &Value) -> Option<Vec<Value>> {
    let labels = ch32rv_oep::config::labels(p).ok()?;
    let ports = ch32rv_oep::config::ports_named(&labels);
    let entry = |port: Option<&str>| {
        let mut properties = json!({ "port_name": port });
        if let (Some(m), Some(extra)) = (properties.as_object_mut(), props.as_object()) {
            for (k, v) in extra {
                m.insert(k.clone(), v.clone());
            }
        }
        let (address, label, hardware) = match port {
            Some(port) => (
                format!("oep://{id}/{port}"),
                format!("{port} on OEP probe {id}"),
                format!("{id}/{port}"),
            ),
            None => (
                format!("oep://{id}"),
                format!("OEP probe {id}"),
                id.to_owned(),
            ),
        };
        json!({
            "address": address,
            "label": label,
            "protocol": "oep",
            "protocolLabel": "OEP probe",
            "hardwareId": hardware,
            "properties": properties,
        })
    };
    if ports.is_empty() {
        return Some(vec![entry(None)]);
    }
    Some(ports.iter().map(|s| entry(Some(s))).collect())
}

/// WCH-Links as `wchlink://<serial>`, or `wchlink://usb-<bus>-<ports>` for one without a serial.
fn wchlink_ports() -> Vec<Value> {
    let entries = crate::cmd_probe::wch_devices().unwrap_or_default();
    entries
        .iter()
        // A Link with neither a serial nor a stable position has no address that would still name
        // it after a replug; it is left out (select it with --probe).
        .filter_map(|e| e.dev.port_id().map(|id| (e, id)))
        .map(|(e, id)| {
            // en: Still listed when its driver keeps ch32rv out (the user sees it and why), with
            // the driver named in the label and the properties.
            // ja: driver のために開けない Link も出す(見えて、理由が分かるように)。label と properties に
            // driver の名前。
            let driver = e.dev.foreign_driver();
            let label = match &driver {
                Some(d) => format!("WCH-Link {id} (cannot open: driver {d})"),
                None => format!("WCH-Link {id}"),
            };
            let mut v = json!({
                "address": format!("wchlink://{id}"),
                "label": label,
                "protocol": "wchlink",
                "protocolLabel": "WCH-Link (RISC-V debug)",
                "hardwareId": id,
                "properties": {
                    "serial": e.dev.serial(),
                    "vid": format!("0x{:04x}", e.dev.vid()),
                    "pid": format!("0x{:04x}", e.dev.pid()),
                    "mode": crate::cmd_probe::mode_str(e.mode),
                },
            });
            if let Some(d) = driver {
                v["properties"]["driver"] = json!(d);
            }
            v
        })
        .collect()
}

/// en: The board's own port on a software USB, by USB position: `ch32rv-hid://<topology>`,
/// protocol `ch32rv-hid`. While the sketch runs it is the application - one with a DFU run-time
/// interface named `CH32RV` at low speed (ArduinoCore-CH32RV's CH32RVSoftUsbDevice; an upload
/// sends it DFU_DETACH), or one with the HID serial (usage page 0xFF32 / usage 0x52; the
/// monitor's), labelled by its product name; while the board is in its bootloader the rv003usb / UIAPduino
/// HID bootloader (`1209:b803`, `1209:b003`, or one known by its report descriptor; label `HID
/// bootloader <topology>`). Both come up at the same position, so the port the IDE selected stays
/// while an upload swaps the one for the other. `properties.mode` is `app` or `bootloader`; `vid` /
/// `pid` are the device's now (boards.txt's `upload_port.N.vid/pid` name a board by them). The
/// application and a bootloader known by its USB ID are listed from the USB device list (nothing is
/// opened). ja: ソフトウェア USB の板の port を位置で `ch32rv-hid://<topology>` に出す。sketch の間は
/// アプリ(low speed で名前 `CH32RV` の DFU run-time を持つもの。書き込みで DFU_DETACH を送る。または
/// HID シリアルを持つもの)を製品名で、bootloader の間は HID bootloader を出す。同じ位置なので、書き
/// 込みで入れ替わっても IDE の選んだ port は残る。`mode` は `app` / `bootloader`。
fn hid_ports() -> Vec<Value> {
    use crate::hid_serial::Kind;
    let devs = ch32rv_usb::enumerate().unwrap_or_default();
    let port = |topology: &str, kind: Kind, vid: u16, pid: u16| {
        let product = devs
            .iter()
            .find(|d| d.topology() == topology)
            .and_then(|d| d.product().map(str::to_owned));
        let (label, mode) = match kind {
            Kind::App => (soft_usb_label(product.as_deref(), topology), "app"),
            Kind::Bootloader => (format!("HID bootloader {topology}"), "bootloader"),
        };
        json!({
            "address": format!("{}{topology}", crate::cmd_boot::HID_SCHEME),
            "label": label,
            "protocol": "ch32rv-hid",
            "protocolLabel": "CH32RV software USB (rv003usb)",
            "hardwareId": topology,
            "properties": {
                "vid": format!("0x{vid:04x}"),
                "pid": format!("0x{pid:04x}"),
                "topology": topology,
                "mode": mode,
            },
        })
    };
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for d in &devs {
        let kind = if ch32rv_boot::DEFAULT_HID_IDS.contains(&(d.vid(), d.pid())) {
            Kind::Bootloader
        } else if crate::cmd_isp::is_soft_usb_app(d) {
            Kind::App
        } else {
            continue;
        };
        let t = d.topology();
        out.push(port(&t, kind, d.vid(), d.pid()));
        seen.push(t);
    }
    for f in crate::hid_serial::list() {
        let Some(t) = f.topology else { continue };
        if !seen.contains(&t) {
            out.push(port(&t, f.kind, f.vid, f.pid));
            seen.push(t);
        }
    }
    out
}

/// en: A software-USB application's label: its product name and its USB position (a sketch with
/// no serial number has nothing else that tells two boards apart). ja: ソフトウェア USB のアプリの
/// 表示名。製品名と USB の位置。
fn soft_usb_label(product: Option<&str>, topology: &str) -> String {
    format!(
        "{} (USB {})",
        product.unwrap_or("CH32RV software USB"),
        short_position(topology)
    )
}

/// en: The factory ISP route's ports. A running CH32RV application (a DFU run-time interface named
/// `CH32RV`, ArduinoCore-CH32RV's default) as `ch32rv-app://<topology>`, also when it has a CDC
/// port - a serial port alone does not say the device is a CH32RV, so the application port is
/// the one to upload through, and its monitor opens that CDC port. A factory ISP bootloader
/// (`1a86:55e0`) as `ch32rv-isp://<topology>`, while it is up (it returns to the application
/// after ~10 s unattended). `4348:55e0` is not listed: a WCH-Link in IAP mode shares it. Nothing
/// is opened. ja: factory ISP 経路の port。CH32RV のアプリ(名前 `CH32RV` の DFU run-time)を
/// `ch32rv-app://`(CDC があっても。serial port だけでは CH32RV と分からない)、ISP bootloader
/// (`1a86:55e0`)を `ch32rv-isp://` で出す。`4348:55e0` は LinkE の IAP と同じなので出さない。
fn isp_route_ports() -> Vec<Value> {
    let devs = ch32rv_usb::enumerate().unwrap_or_default();
    let props = |d: &ch32rv_usb::UsbDeviceInfo| {
        json!({
            "vid": format!("0x{:04x}", d.vid()),
            "pid": format!("0x{:04x}", d.pid()),
            "serialNumber": d.serial().unwrap_or(""),
            "topology": d.topology(),
        })
    };
    // en: A software-USB application is `ch32rv-hid://`'s (see `hid_ports`). ja: ソフトウェア USB の
    // アプリは `ch32rv-hid://` の側。
    let is_app = |d: &ch32rv_usb::UsbDeviceInfo| {
        crate::cmd_isp::is_ch32rv_app(d) && !crate::cmd_isp::is_soft_usb_app(d)
    };
    let apps: Vec<ch32rv_usb::UsbDeviceInfo> = devs.iter().filter(|d| is_app(d)).cloned().collect();
    let mut ports = Vec::new();
    for d in &devs {
        let topology = d.topology();
        if is_app(d) {
            let id = crate::cmd_isp::app_id(d, &apps);
            ports.push(json!({
                "address": format!("{}{id}", crate::cmd_isp::APP_SCHEME),
                "label": app_label(d.product(), &id, d.serial_ports().first().map(String::as_str)),
                "protocol": "ch32rv-app",
                "protocolLabel": "CH32RV application (USB)",
                "hardwareId": d.serial().filter(|s| !s.is_empty()).map_or_else(|| topology.clone(), str::to_owned),
                "properties": props(d),
            }));
        } else if (d.vid(), d.pid()) == (0x1a86, 0x55e0) {
            ports.push(json!({
                "address": format!("{}{topology}", crate::cmd_isp::ISP_SCHEME),
                "label": format!("WCH ISP bootloader (USB {})", short_position(&topology)),
                "protocol": "ch32rv-isp",
                "protocolLabel": "WCH factory ISP bootloader (USB)",
                "hardwareId": topology,
                "properties": props(d),
            }));
        }
    }
    ports
}

/// en: A CH32RV application's label in the IDE's port menu: its product name, its id and its serial
/// port, so that two boards running the same sketch (one product name) are told apart there; the
/// menu shows only the label. ja: IDE のポートのメニューに出るアプリの表示名。製品名・id・serial port
/// (同じスケッチの板が 2 台あっても見分けられるように。メニューは label しか出さない)。
fn app_label(product: Option<&str>, id: &str, port: Option<&str>) -> String {
    let name = product.unwrap_or("CH32RV application");
    match port {
        Some(p) => {
            // `/dev/ttyACM5` as `ttyACM5`; `COM6` as it is.
            let short = p.rsplit('/').next().unwrap_or(p);
            format!("{name} {id} ({short})")
        }
        None => format!("{name} {id}"),
    }
}

/// en: The tail of a USB position for a label: `1.3.2` of `PCIROOT(0)#PCI(1400)#USBROOT(0)-1.3.2`
/// (Windows) or of `3-1.3.2`. ja: 表示名のための USB の位置の末尾。
fn short_position(topology: &str) -> &str {
    topology.rsplit('-').next().unwrap_or(topology)
}

fn emit(out: &mut impl Write, v: &Value) {
    // One compact JSON object per line; flush so the IDE sees it immediately.
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

// ---- arduino size (recipe.advanced_size.pattern) ----

/// en: `arduino size <elf>`: what arduino-cli's `recipe.advanced_size.pattern` reads. The core's
/// linker script puts the used bytes and the limits into the ELF as absolute symbols; nothing is
/// worked out here. A failure (no such symbols) fails the build, so it says why on stderr.
/// ja: arduino-cli の `recipe.advanced_size.pattern` 用。使用量と上限は core の linker script が
/// 絶対シンボルで ELF に置き、ここでは計算しない。
pub fn size(cli: &Cli, elf: &std::path::Path, warn_data_percentage: u32) -> ExitCode {
    const CMD: &str = "arduino.size";
    let usage = |m: String, hint: Option<&str>| {
        crate::cmd_probe::fail(cli, CMD, ch32rv_contract::ErrorKind::Usage, m, hint)
    };
    let bytes = match std::fs::read(elf) {
        Ok(b) => b,
        Err(e) => return usage(format!("cannot read {}: {e}", elf.display()), None),
    };
    match ch32rv_flash::sketch_size(&bytes) {
        Ok(s) => {
            emit(
                &mut std::io::stdout(),
                &size_report(&s, warn_data_percentage),
            );
            ExitCode::SUCCESS
        }
        Err(why) => usage(
            format!("{}: {why}", elf.display()),
            Some("the sketch must be linked with an ArduinoCore-CH32RV that sets _ch32rv_size_*"),
        ),
    }
}

/// en: The answer, worded and judged as arduino-cli 1.5.1's own size check (sizer.go), which an
/// advanced recipe replaces. ja: arduino-cli 自身の大きさの検査と同じ文言・同じ判定の返事。
fn size_report(s: &ch32rv_flash::SketchSize, warn_data_percentage: u32) -> Value {
    let percent = |n: u32, max: u32| u64::from(n) * 100 / u64::from(max);
    let mut output = format!(
        "Sketch uses {} bytes ({}%) of program storage space. Maximum is {} bytes.\n\
         Global variables use {} bytes ({}%) of dynamic memory, leaving {} bytes for local \
         variables. Maximum is {} bytes.",
        s.program,
        percent(s.program, s.program_max),
        s.program_max,
        s.data,
        percent(s.data, s.data_max),
        i64::from(s.data_max) - i64::from(s.data),
        s.data_max
    );
    const TIPS: &str = "https://support.arduino.cc/hc/en-us/articles/360013825179";
    let mut error = None;
    let severity = if s.program > s.program_max {
        output += &format!("\nSketch too big; see {TIPS} for tips on reducing it.");
        error = Some("text section exceeds available space in board");
        "error"
    } else if s.data > s.data_max {
        output += &format!("\nNot enough memory; see {TIPS} for tips on reducing your footprint.");
        error = Some("data section exceeds available space in board");
        "error"
    } else if u64::from(s.data) > u64::from(s.data_max) * u64::from(warn_data_percentage) / 100 {
        output += "\nLow memory available, stability problems may occur.";
        "warning"
    } else {
        "info"
    };
    let mut v = json!({
        "output": output,
        "severity": severity,
        "sections": [
            {"name": "text", "size": s.program, "max_size": s.program_max},
            {"name": "data", "size": s.data, "max_size": s.data_max},
        ],
    });
    if let Some(e) = error {
        v["error"] = json!(e);
    }
    v
}

#[cfg(test)]
mod size_tests {
    use super::size_report;
    use ch32rv_flash::SketchSize;

    #[test]
    fn the_size_report_judges_as_arduino_cli() {
        let at = |program, data| {
            let s = SketchSize {
                program,
                program_max: 61440,
                data,
                data_max: 20480,
            };
            size_report(&s, 75)
        };
        let v = at(10728, 1234);
        assert_eq!(v["severity"], "info");
        assert_eq!(v.get("error"), None);
        assert_eq!(
            v["output"],
            "Sketch uses 10728 bytes (17%) of program storage space. Maximum is 61440 bytes.\n\
             Global variables use 1234 bytes (6%) of dynamic memory, leaving 19246 bytes for local \
             variables. Maximum is 20480 bytes."
        );
        assert_eq!(v["sections"][0]["max_size"], 61440);
        assert_eq!(v["sections"][1]["size"], 1234);
        // The limits themselves still fit; 75 % is not "more than" 75 %.
        assert_eq!(at(61440, 15360)["severity"], "info");
        assert_eq!(at(61440, 15361)["severity"], "warning");
        assert_eq!(at(61440, 20480)["severity"], "warning");
        let v = at(61441, 20481);
        assert_eq!(v["severity"], "error");
        assert_eq!(v["error"], "text section exceeds available space in board");
        let v = at(1, 20481);
        assert_eq!(v["error"], "data section exceeds available space in board");
        assert!(
            v["output"]
                .as_str()
                .is_some_and(|o| o.contains("leaving -1 bytes"))
        );
    }
}

// ---- arduino monitor (Pluggable Monitor protocol) ----

/// en: `CH32RV_MONITOR_LOG=<file>`: the monitor appends what it is told, what it answers and what
/// its session does, one timestamped line each - for "which command went unanswered" when an IDE
/// times out (arduino-cli shows a tool's stderr to nobody).
/// ja: `CH32RV_MONITOR_LOG=<file>` に、受けた命令・返事・session の出来事を時刻付きで追記する。
pub(crate) fn mlog(msg: std::fmt::Arguments<'_>) {
    static LOG: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| {
        let path = std::env::var_os("CH32RV_MONITOR_LOG")?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(Mutex::new)
    });
    if let Some(f) = log {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let mut f = match f.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let _ = writeln!(
            f,
            "{}.{:03} [{}] {msg}",
            now.as_secs(),
            now.subsec_millis(),
            std::process::id()
        );
    }
}

/// [`emit`] for the monitor: logged too.
fn memit(out: &mut impl Write, v: &Value) {
    mlog(format_args!("> {v}"));
    emit(out, v);
}

use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ch32rv_contract::ErrorKind;
use ch32rv_contract::policy::MonitorSource;
use serialport::SerialPort;

use crate::cmd_probe::Entry;
use crate::oep::NotOpen;
use crate::session::Session;
use crate::source::{self, DmiSource};

/// en: The sources a serial port offers, in the order the IDE lists them; the first (`uart`,
/// the port as it is) is the default. A plain serial port (no WCH probe behind it) can only do
/// `uart`, which is what the IDE would do anyway.
/// ja: serial port の source。先頭(`uart` = port をそのまま)が既定。WCH probe の無い素の serial
/// port は `uart` だけ。
const SERIAL_SOURCES: [MonitorSource; 7] = [
    MonitorSource::Auto,
    MonitorSource::Uart,
    MonitorSource::Sdi,
    MonitorSource::Dmdata,
    MonitorSource::Dmseq,
    MonitorSource::Rtt,
    MonitorSource::FixtureUart,
];

/// en: The sources an `oep://<probe>[/<port>]` port offers: the target's console (dmseq, the default,
/// dmdata, sdi), the probe's fixture UART, and RTT (run by ch32rv over the probe's riscv-dm).
/// ja: `oep://` の port の source。target の console(dmseq 既定 / dmdata / sdi)、fixture の UART、RTT
/// (ch32rv が probe の riscv-dm の上で行う)。
/// The board's own HID port (`ch32rv-hid://`): its HID serial only.
const HID_SOURCES: [MonitorSource; 1] = [MonitorSource::Hid];
const OEP_SOURCES: [MonitorSource; 6] = [
    MonitorSource::Auto,
    MonitorSource::Dmseq,
    MonitorSource::Dmdata,
    MonitorSource::Sdi,
    MonitorSource::FixtureUart,
    MonitorSource::Rtt,
];

/// en: The sources a `wchlink://` port offers. `uart` (the default) is the Link's CDC, found as
/// `probe list`'s `ports` finds it, opened as a serial port's `uart` is (no attach, no probe lock):
/// what the IDE picks for a `wchlink://` upload port then shows the sketch's `Serial` without
/// touching the target (an attach re-clocks it, and breaks a CH32V205's s0).
/// ja: `wchlink://` の source。既定の `uart` は Link の CDC(`probe list` の `ports` と同じに引く)を
/// serial の `uart` と同じに開く(attach しない、lock なし)。IDE が書き込みの `wchlink://` のまま
/// モニターを開いても、target に触れずにスケッチの `Serial` が見える(attach はクロックを組み替え、
/// CH32V205 の s0 を壊す)。
const WCHLINK_SOURCES: [MonitorSource; 6] = [
    MonitorSource::Auto,
    MonitorSource::Uart,
    MonitorSource::Dmdata,
    MonitorSource::Dmseq,
    MonitorSource::Sdi,
    MonitorSource::Rtt,
];

/// The builtin serial-monitor's baud list, so a board's `monitor_port.serial.baudrate` means the
/// same here.
const BAUDS: [u32; 20] = [
    300, 600, 750, 1200, 2400, 4800, 9600, 19200, 31250, 38400, 57600, 74880, 115200, 230400,
    250000, 460800, 500000, 921600, 1_000_000, 2_000_000,
];

/// How long a backend waits for data before it looks at `stop` / the settings again.
const TICK: Duration = Duration::from_millis(50);

/// en: How long an OEP console waits between empty reads (each read is one lock-free request
/// through the broker, about a millisecond): short, so the target's output shows up within a few
/// ms; the wait also ends at once when input comes.
/// ja: OEP の console の、空の読み出しの間の待ち(読み出し 1 回はブローカー越しの lock 無しの要求で
/// 約 1 ms)。短くして target の出力が数 ms で届くように。入力が来たらすぐ終わる。
const OEP_IDLE: Duration = Duration::from_millis(5);

/// en: The monitor's settings (the DESCRIBE parameters). `baudrate`, `dtr` and `rts` apply to
/// `uart` and are accepted (and ignored) with the other sources. `chip` is `--chip`: the board's
/// family (`monitor_port.serial.chip`), checked fail-closed against the target wherever the
/// source attaches anyway (`uart` does not attach, since a WCH-Link attach re-clocks the target).
/// ja: DESCRIBE の設定。`baudrate` / `dtr` / `rts` は `uart` 用で、他の source でも受けて無視する。
/// `chip` は `--chip` と同じ(板の家系)。source が attach するところで fail-closed に照合する
/// (`uart` は attach しない。WCH-Link の attach は target のクロックを組み替えるため)。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    sources: &'static [MonitorSource],
    source: MonitorSource,
    baud: u32,
    dtr: bool,
    rts: bool,
    chip: Option<String>,
    /// The debug speed (`--speed`'s values) the sources that attach use (wchlink / oep).
    speed: String,
}

impl Settings {
    fn new(protocol: &str, chip: Option<String>, speed: String) -> Self {
        let sources: &'static [MonitorSource] = match protocol {
            "wchlink" => &WCHLINK_SOURCES,
            "oep" => &OEP_SOURCES,
            "ch32rv-hid" => &HID_SOURCES,
            // serial / ch32rv-app and ch32rv-iap (their CDC) / ch32rv-isp / ch32rv-ota / ch32rv-bootloader: the
            // UART source only.
            _ => &SERIAL_SOURCES,
        };
        // Line settings default to the builtin serial-monitor's.
        Settings {
            sources,
            source: sources[0],
            baud: 9600,
            dtr: true,
            rts: true,
            chip,
            speed,
        }
    }

    /// Apply `CONFIGURE <key> <value>`; `Err` is the message the IDE shows.
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let on_off = |v: &str| match v {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(format!("{key} is on or off, not `{value}`")),
        };
        match key {
            "source" => {
                self.source = *self
                    .sources
                    .iter()
                    .find(|s| s.as_str() == value)
                    .ok_or_else(|| format!("unknown source `{value}`"))?;
            }
            "baudrate" => {
                self.baud = value
                    .parse()
                    .ok()
                    .filter(|b| BAUDS.contains(b))
                    .ok_or_else(|| format!("unsupported baudrate `{value}`"))?;
            }
            "dtr" => self.dtr = on_off(value)?,
            "rts" => self.rts = on_off(value)?,
            // en: No longer offered (0.35.1 and before did): IDE 2 keeps every setting it was once
            // offered in pluggable-monitor-settings.json and sends it back on each open, and a saved
            // part number made OPEN fail after the board's Part Number changed. Taken and ignored,
            // so such a file still opens; `--chip` / `--speed` on the command line still apply.
            // ja: もう出さない(0.35.1 までは出していた)。IDE 2 は一度出された設定を保存し、開くたびに
            // 送り返す。保存された型番は Part Number を変えた後の OPEN を失敗させた。受けて無視する
            // (そのファイルでも開ける)。コマンド行の `--chip` / `--speed` は効く。
            "chip" | "speed" => {}
            _ => return Err(format!("unknown setting `{key}`")),
        }
        Ok(())
    }

    fn describe(&self, protocol: &str) -> Value {
        let on_off = |b: bool| if b { "on" } else { "off" };
        // en: The HID serial has no line settings: only its source. (A baudrate / dtr / rts the
        // IDE saved earlier is still taken and ignored by `set`.)
        // ja: HID シリアルに線の設定は無い(source だけ)。保存済みの baudrate などは `set` が受けて無視。
        if self.sources == HID_SOURCES {
            return json!({
                "protocol": protocol,
                "configuration_parameters": {
                    "source": {
                        "label": "Monitor Source", "type": "enum",
                        "value": ["hid"], "selected": "hid",
                    },
                }
            });
        }
        json!({
            "protocol": protocol,
            "configuration_parameters": {
                "source": {
                    "label": "Monitor Source", "type": "enum",
                    "value": self.sources.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                    "selected": self.source.as_str(),
                },
                "baudrate": {
                    "label": "Baud Rate (UART)", "type": "enum",
                    "value": BAUDS.iter().map(u32::to_string).collect::<Vec<_>>(),
                    "selected": self.baud.to_string(),
                },
                "dtr": {
                    "label": "DTR (UART)", "type": "enum",
                    "value": ["on", "off"], "selected": on_off(self.dtr),
                },
                "rts": {
                    "label": "RTS (UART)", "type": "enum",
                    "value": ["on", "off"], "selected": on_off(self.rts),
                },
            }
        })
    }
}

/// What the backends need from the command line (the `Cli` itself stays on the main thread).
#[derive(Clone)]
struct Env {
    lock_timeout: Duration,
}

/// State shared between the protocol loop and the session thread.
struct Shared {
    settings: Mutex<Settings>,
    /// en: The session that may run (0: none). Each OPEN gets its own number; CLOSE / QUIT / EOF
    /// clear it. A session left behind while it was still opening sees another number and ends
    /// quietly, whatever the next OPEN does.
    /// ja: 走ってよい session の番号(0 は無し)。OPEN ごとに番号を振り、CLOSE / QUIT / EOF で消す。
    /// 開いている途中で置いていかれた session は番号が違うので、次の OPEN によらず黙って終わる。
    live: AtomicU64,
}

impl Shared {
    fn settings(&self) -> Settings {
        match self.settings.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Whether session `id` has been closed (or replaced).
    fn stopped(&self, id: u64) -> bool {
        self.live.load(Ordering::SeqCst) != id
    }
}

/// en: How long CLOSE / QUIT / EOF wait for the session thread. An open session leaves within a
/// `TICK`; one still opening (an OEP console through the broker took 7-20 s) is not waited for:
/// QUIT / EOF end the process at once, and arduino-cli starts the next monitor right after (a
/// session finishing its open 20 s later took the fixture UART from the next one, [core]
/// 2026-12-20).
/// ja: CLOSE / QUIT / EOF が session のスレッドを待つ時間。開いた session は TICK で抜ける。開いて
/// いる途中のもの(OEP の console は 7〜20 秒)は待たず、QUIT / EOF はすぐプロセスを終える。
const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// `arduino monitor`: the Pluggable Monitor protocol over stdio. OPEN resolves the port address
/// (a probe's serial port such as `/dev/ttyACM0` / `COM3`, or `wchlink://<serial>`), opens the
/// selected source, connects (TCP client) to the IDE-provided address and pipes the target's
/// output to it and the IDE's input back. The process ends when stdin closes (arduino-cli may die
/// without sending CLOSE / QUIT), and when the session fails after OPEN, having first sent the
/// reason as a data line (arduino-cli shows the tool's stderr to nobody).
pub fn monitor(cli: &Cli, protocol: &str) -> ExitCode {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let env = Env {
        lock_timeout: Duration::from_secs(cli.lock_timeout),
    };
    let shared = Arc::new(Shared {
        settings: Mutex::new(Settings::new(protocol, cli.chip.clone(), cli.speed.clone())),
        live: AtomicU64::new(0),
    });
    let mut running: Option<(JoinHandle<()>, TcpStream)> = None;
    let mut next_id: u64 = 0;

    // CLOSE / QUIT / EOF: stop the session thread and shut the socket so its blocked reads end.
    // Every backend waits in `TICK` steps, so an open session leaves at once; one still opening
    // is left behind (CLOSE_WAIT).
    let close = |running: &mut Option<(JoinHandle<()>, TcpStream)>| {
        shared.live.store(0, Ordering::SeqCst);
        if let Some((h, sock)) = running.take() {
            let _ = sock.shutdown(Shutdown::Both);
            let until = std::time::Instant::now() + CLOSE_WAIT;
            while !h.is_finished() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                mlog(format_args!(
                    "close: the session is still opening; not waited for"
                ));
            }
        }
    };

    // en: stdin is read on its own thread, so OPEN, while it waits for the source, still sees
    // arduino-cli leave (stdin closed) and the process ends at once instead of after the open
    // (a monitor closed 0.3 s after its start stayed 7.8 s, then up to 21 s). Lines that come
    // meanwhile are held for after the answer.
    // ja: stdin は別スレッドで読む(OPEN が source を待つ間も arduino-cli が去ったのが分かり、すぐ
    // 終われる)。その間に来た行は返事の後に回す。
    let (line_tx, lines) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut held: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    loop {
        let line = match held.pop_front() {
            Some(l) => l,
            None => match lines.recv() {
                Ok(l) => l,
                Err(_) => break,
            },
        };
        mlog(format_args!("< {line}"));
        let parts: Vec<&str> = line.split_whitespace().collect();
        let word = parts.first().copied().unwrap_or("").to_ascii_uppercase();
        match word.as_str() {
            "" => {}
            "HELLO" => memit(
                &mut out,
                &json!({"eventType":"hello","protocolVersion":1,"message":"OK"}),
            ),
            "DESCRIBE" => memit(
                &mut out,
                &json!({
                    "eventType":"describe","message":"OK",
                    "port_description": shared.settings().describe(protocol),
                }),
            ),
            "CONFIGURE" => {
                let result = match (parts.get(1), parts.get(2)) {
                    (Some(k), Some(v)) => match shared.settings.lock() {
                        Ok(mut g) => g.set(k, v),
                        Err(p) => p.into_inner().set(k, v),
                    },
                    _ => Err("CONFIGURE <key> <value>".to_owned()),
                };
                match result {
                    Ok(()) => memit(&mut out, &json!({"eventType":"configure","message":"OK"})),
                    Err(m) => memit(
                        &mut out,
                        &json!({"eventType":"configure","error":true,"message":m}),
                    ),
                }
            }
            "OPEN" => {
                // OPEN <client-host:port> <port-address>
                let (Some(&client), Some(&address)) = (parts.get(1), parts.get(2)) else {
                    memit(
                        &mut out,
                        &json!({"eventType":"open","error":true,"message":"OPEN needs <host:port> <port>"}),
                    );
                    continue;
                };
                if running.is_some() {
                    memit(
                        &mut out,
                        &json!({"eventType":"open","error":true,"message":"already open"}),
                    );
                    continue;
                }
                next_id += 1;
                let id = next_id;
                shared.live.store(id, Ordering::SeqCst);
                let slot: Arc<OpenSlot> = Arc::default();
                let (client, address) = (client.to_owned(), address.to_owned());
                let (shared2, env2, slot2) = (shared.clone(), env.clone(), slot.clone());
                let handle = std::thread::spawn(move || {
                    session(&client, &address, &shared2, id, &env2, &slot2);
                    // Whatever happened, the OPEN is not left waiting.
                    slot2.finish(Err("monitor session ended before it opened".to_owned()));
                });
                let gone = || loop {
                    match lines.try_recv() {
                        Ok(l) => held.push_back(l),
                        Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return true,
                    }
                };
                match slot.wait(OPEN_ANSWER_WITHIN, gone) {
                    Opened::Ready(sock) => {
                        running = Some((handle, sock));
                        memit(&mut out, &json!({"eventType":"open","message":"OK"}));
                    }
                    Opened::Still(mut sock) => {
                        mlog(format_args!("open: still opening, answered OK"));
                        let _ = write!(
                            sock,
                            "[ch32rv monitor] still connecting to the target; its output follows when it answers\r\n"
                        );
                        running = Some((handle, sock));
                        memit(&mut out, &json!({"eventType":"open","message":"OK"}));
                    }
                    Opened::Held(sock) => {
                        mlog(format_args!("open: waiting for the probe, answered OK"));
                        running = Some((handle, sock));
                        memit(&mut out, &json!({"eventType":"open","message":"OK"}));
                    }
                    Opened::Gone => {
                        mlog(format_args!("stdin closed while opening"));
                        shared.live.store(0, Ordering::SeqCst);
                        return ExitCode::SUCCESS;
                    }
                    Opened::Failed(m) => {
                        let _ = handle.join();
                        memit(
                            &mut out,
                            &json!({"eventType":"open","error":true,"message":m}),
                        );
                    }
                }
            }
            "CLOSE" => {
                close(&mut running);
                memit(&mut out, &json!({"eventType":"close","message":"OK"}));
            }
            "QUIT" => {
                // en: Answer first: arduino-cli waits 250 ms for it and then kills the process
                // whatever came back (internal/arduino/monitor/monitor.go, 1.3.1), so a session
                // still open (no CLOSE before) gets its clean-up only while it is not killed.
                // CLOSE, which arduino-cli waits 5 s for, is where the clean-up is done.
                // ja: 先に返事をする(arduino-cli は 250 ms 待ち、返事の有無によらず process を止める)。
                // 後始末は 5 秒待つ CLOSE で済ませる。
                memit(&mut out, &json!({"eventType":"quit","message":"OK"}));
                close(&mut running);
                return ExitCode::SUCCESS;
            }
            other => memit(
                &mut out,
                &json!({
                "eventType": other.to_ascii_lowercase(),"error":true,
                "message":format!("unknown command {other}")}),
            ),
        }
    }
    // stdin closed: arduino-cli is gone (or going). Never outlive it.
    mlog(format_args!("stdin closed"));
    close(&mut running);
    ExitCode::SUCCESS
}

/// A resolved port address: the WCH probe behind it (if any) and the serial port to use for
/// `uart` / `sdi` (if any).
struct Resolved {
    entry: Option<Entry>,
    port: Option<String>,
    /// An OEP probe's address (`oep://` or a serial port no WCH-Link owns).
    oep: Option<crate::oep::OepAddr>,
    /// `ch32rv-hid://<topology>`: the board's own HID port at that USB position.
    hid: Option<String>,
}

/// en: `wchlink://<serial>` names a probe (its first CDC serves uart / sdi). Anything else is a
/// serial port path: the WCH probe that owns it, if one does (found through `probe list`'s
/// `ports`, so a Link without a USB serial number is found by position), else a plain serial
/// port, which only `uart` can use.
/// ja: `wchlink://<serial>` は probe(uart / sdi は最初の CDC)。それ以外は serial port の path で、
/// それを持つ WCH probe があればそれ(`probe list` の `ports` で引くので serial 番号の無い Link も
/// 位置で見つかる)、無ければ素の serial port(uart だけが使える)。
fn resolve_address(address: &str) -> Result<Resolved, String> {
    // en: Enumerated only for the addresses that name a WCH-Link (an enumeration waits on any USB
    // device the kernel is still probing). ja: WCH-Link を指すアドレスでだけ列挙する。
    let entries = || {
        crate::cmd_probe::wch_devices().map_err(|e| format!("could not list the USB devices: {e}"))
    };
    if let Some(id) = address.strip_prefix("wchlink://") {
        let entry = entries()?
            .into_iter()
            .find(|e| e.dev.port_id().as_deref() == Some(id))
            .ok_or_else(|| format!("no WCH-Link {id} is connected"))?;
        let port = entry.dev.serial_ports().into_iter().next();
        return Ok(Resolved {
            entry: Some(entry),
            port,
            oep: None,
            hid: None,
        });
    }
    // A CH32RV application: its CDC port, if it has one. The bootloader has no console.
    if let Some(id) = address.strip_prefix(crate::cmd_isp::APP_SCHEME) {
        let dev = crate::cmd_isp::find_app(id).map_err(|(_, m)| m)?;
        let port = dev.serial_ports().into_iter().next().ok_or_else(|| {
            "this CH32RV application has no serial (CDC) port to monitor".to_owned()
        })?;
        return Ok(Resolved {
            entry: None,
            port: Some(port),
            oep: None,
            hid: None,
        });
    }
    if address.starts_with(crate::cmd_isp::ISP_SCHEME) {
        return Err("the ISP bootloader has no console to monitor".to_owned());
    }
    // en: WeAct's board by position: the CDC port of what runs there (its USB-UART + DAP), else
    // nothing to monitor (the IAP bootloader, the logic analyzer).
    // ja: WeAct の板を位置で。そこで走るものの CDC(USB-UART + DAP)、無ければ見るものは無い。
    if let Some(t) = address.strip_prefix(crate::cmd_iap::IAP_SCHEME) {
        let port = ch32rv_usb::enumerate()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.topology() == t)
            .and_then(|d| d.serial_ports().into_iter().next())
            .ok_or_else(|| {
                "what runs at this port has no serial (CDC) port to monitor".to_owned()
            })?;
        return Ok(Resolved {
            entry: None,
            port: Some(port),
            oep: None,
            hid: None,
        });
    }
    // en: The board's own HID port: its HID serial, waited for while the bootloader is there.
    // ja: board 自身の HID の port。HID シリアルを開く(bootloader の間は待つ)。
    if address.starts_with(crate::cmd_boot::HID_SCHEME) {
        let t = crate::cmd_boot::hid_position(address).map_err(|(m, _)| m)?;
        return Ok(Resolved {
            entry: None,
            port: None,
            oep: None,
            hid: Some(t.to_owned()),
        });
    }
    if address.starts_with(crate::cmd_ota::OTA_SCHEME) {
        return Err(
            "this is the board's network upload port; it has no console to monitor (pick the board's serial or debug probe port)"
                .to_owned(),
        );
    }
    if address.starts_with(crate::cmd_isp::BOOTLOADER_SCHEME) {
        return Err(
            "this port waits for a bootloader to upload through; it has no console to monitor (pick the board's own port)"
                .to_owned(),
        );
    }
    // `oep://` with any `via`: the same resolution as `--probe`, so the monitor meets the broker
    // the upload used.
    if address.starts_with("oep://") {
        let a = crate::oep::resolve_oep_url(address)?;
        return Ok(Resolved {
            entry: None,
            port: None,
            oep: Some(a),
            hid: None,
        });
    }
    let sel = ch32rv_usb::Selector::Port(address.to_owned());
    let mut owners: Vec<Entry> = entries()?
        .into_iter()
        .enumerate()
        .filter(|(i, e)| sel.matches(&e.dev, *i))
        .map(|(_, e)| e)
        .collect();
    if owners.len() > 1 {
        return Err(format!(
            "{} WCH-Links could own {address} (without a USB serial number they cannot be told \
             apart on this OS); pick the Link's wchlink://<serial> port, or name it with --probe",
            owners.len()
        ));
    }
    let entry = owners.pop();
    let oep = entry
        .is_none()
        .then(|| crate::oep::OepAddr::Serial(address.to_owned()));
    Ok(Resolved {
        entry,
        port: Some(address.to_owned()),
        oep,
        hid: None,
    })
}

/// One open source. Each holds what keeps it alive (the probe lock, the attach) until dropped.
enum Backend {
    Uart {
        port: Box<dyn SerialPort>,
        applied: Settings,
    },
    Dmi {
        src: Box<DmiSource>,
        session: Box<Session>,
    },
    /// `auto`: every path the target talks on, merged.
    Auto {
        auto: Box<crate::auto_console::Auto>,
        applied: Settings,
    },
    /// The board's own HID serial at a USB position (`ch32rv-hid://`), waited for (again)
    /// while it is not there - the bootloader up during an upload, or unplugged.
    Hid {
        at: String,
        link: Option<Box<crate::hid_serial::Link>>,
        /// The waiting line has been sent since the link was last up.
        said: bool,
    },
    /// A console stream on an OEP probe, through its broker.
    Oep {
        console: Box<crate::oep::ConsoleSession>,
        source: MonitorSource,
        /// The fixture UART's baud as last configured.
        baud: u32,
    },
}

/// en: One turn of the HID port's monitor: poll the HID serial when it is open (dropping it when
/// it stops answering), else look for it at `at` again every 300 ms, telling the IDE once that
/// it waits (input typed meanwhile is dropped: there is no one to take it).
/// ja: HID の port の monitor の 1 回。開いていれば poll(応えなくなれば落とす)、無ければ 300 ms
/// ごとに `at` を探し直し、待っていることを 1 回だけ IDE に伝える(その間の入力は捨てる)。
fn hid_poll(
    at: &str,
    link: &mut Option<Box<crate::hid_serial::Link>>,
    said: &mut bool,
    pending: &mut Vec<u8>,
    input: &Receiver<Vec<u8>>,
    lost: &mut Vec<(&'static str, String)>,
) -> Vec<u8> {
    if let Some(l) = link {
        match l.step(pending) {
            Ok(st) => {
                lost.extend(l.take_losses(false));
                if st.idle
                    && let Ok(chunk) = input.recv_timeout(Duration::from_millis(2))
                {
                    pending.extend_from_slice(&chunk);
                }
                return st.data;
            }
            Err(_) => *link = None,
        }
    }
    match crate::hid_serial::Link::open(&crate::hid_serial::Which::At(at.to_owned())) {
        Ok(Some(l)) => {
            *link = Some(Box::new(l));
            if std::mem::take(said) {
                return format!("[ch32rv monitor] HID serial {at} is back\n").into_bytes();
            }
            Vec::new()
        }
        _ => {
            pending.clear();
            std::thread::sleep(Duration::from_millis(300));
            if *said {
                Vec::new()
            } else {
                *said = true;
                format!("[ch32rv monitor] waiting for the HID serial at {at} (the sketch is not running there)\n")
                    .into_bytes()
            }
        }
    }
}

/// Why a backend returned.
#[derive(Debug)]
enum Leave {
    /// CLOSE / QUIT / stdin EOF.
    Stop,
    /// `source` changed while open: set up the new one on the same socket.
    Switch,
    /// The session is lost; the string is the reason for the user.
    Failed(String),
}

impl Backend {
    fn open(r: &Resolved, s: Settings, env: &Env) -> Result<Self, NotOpen> {
        if s.source == MonitorSource::Auto {
            return Self::open_auto(r, s, env);
        }
        if s.source == MonitorSource::Hid {
            let Some(at) = r.hid.clone() else {
                return Err(HID_NOT_A_PROBE.into());
            };
            let link = crate::hid_serial::Link::open(&crate::hid_serial::Which::At(at.clone()))
                .ok()
                .flatten()
                .map(Box::new);
            return Ok(Backend::Hid {
                at,
                link,
                said: false,
            });
        }
        // en: A debug source on a serial port no WCH-Link owns: an OEP probe, through its broker.
        // (uart stays the port as it is - opening an unknown port to send an OEP confirm would put
        // bytes on someone's device; an OEP UART-bridge probe streams its bound console raw there.)
        // ja: WCH-Link のものでない serial port で debug の source なら OEP の probe(ブローカー経由)。
        // uart は port の素通しのまま(知らない port に OEP の confirm を送ると誰かの device に
        // バイトが入る。OEP の UART bridge の probe は bind した console をそこに生で流す)。
        // en: A WCH-Link's dmdata / dmseq also go through the Link's broker, so a gdb or a flash
        // can use the same Link meanwhile (the broker polls the mailbox as the Link's console).
        // rtt and sdi still open the Link themselves.
        // ja: WCH-Link の dmdata / dmseq もブローカー経由(同じ Link を gdb や flash が同時に使える)。
        let wch_via_broker = r.entry.as_ref().and_then(|e| {
            matches!(
                s.source,
                MonitorSource::Dmdata | MonitorSource::Dmseq | MonitorSource::Sdi
            )
            .then(|| crate::oep::OepAddr::Wch(crate::broker::BrokerTarget::wch(e)))
        });
        if let Some(oep) = wch_via_broker.as_ref().or(r.oep.as_ref())
            && (s.source != MonitorSource::Uart || matches!(oep, crate::oep::OepAddr::Named { .. }))
        {
            use crate::oep::StreamWanted;
            use ch32rv_oep::stream::Mechanism;
            let wanted = match s.source {
                MonitorSource::Sdi => StreamWanted::Console(Mechanism::Sdi),
                MonitorSource::Dmdata => StreamWanted::Console(Mechanism::Dmdata),
                MonitorSource::Dmseq => StreamWanted::Console(Mechanism::Dmseq),
                MonitorSource::FixtureUart => StreamWanted::FixtureUart(s.baud),
                MonitorSource::Rtt => StreamWanted::Rtt,
                MonitorSource::Auto => unreachable!("auto opens in open_auto"),
                MonitorSource::Hid => return Err(HID_NOT_A_PROBE.into()),
                MonitorSource::Uart => {
                    return Err(
                        "uart is not available on an OEP probe (it offers dmseq, dmdata, sdi, fixture-uart and rtt)"
                            .into(),
                    );
                }
            };
            let (speed, _) = crate::parse::speed(&s.speed)?;
            let c = crate::oep::ConsoleSession::open(
                oep,
                wanted,
                s.chip.as_deref(),
                Some(crate::oep::speed_hz(speed)),
            )?;
            return Ok(Backend::Oep {
                console: Box::new(c),
                source: s.source,
                baud: s.baud,
            });
        }
        match s.source {
            MonitorSource::Auto => unreachable!("auto opens in open_auto"),
            MonitorSource::Hid => Err(HID_NOT_A_PROBE.into()),
            MonitorSource::FixtureUart => {
                Err("fixture-uart is an OEP probe's source (this port is not one)".into())
            }
            MonitorSource::Uart => {
                let path = r
                    .port
                    .as_deref()
                    .ok_or("this probe has no serial port for uart")?;
                // en: No probe lock: uart uses only the CDC (a separate interface from the
                // debug one), and the tty itself is exclusive. A gdb or flash on the same probe
                // may run meanwhile.
                // ja: probe の lock は取らない。uart は CDC(debug の口とは別)だけを使い、tty は排他。
                // The serialport crate opens exclusively (TIOCEXCL) on unix; Windows always does.
                let mut port = serialport::new(path, s.baud)
                    .timeout(TICK)
                    .open()
                    .map_err(|e| format!("cannot open the serial port {path}: {e}"))?;
                let _ = port.write_data_terminal_ready(s.dtr);
                let _ = port.write_request_to_send(s.rts);
                Ok(Backend::Uart { port, applied: s })
            }
            MonitorSource::Dmdata
            | MonitorSource::Dmseq
            | MonitorSource::Sdi
            | MonitorSource::Rtt => {
                let entry = r.entry.as_ref().ok_or_else(|| {
                    format!(
                        "{} needs a WCH-Link (this serial port is not one)",
                        s.source.as_str()
                    )
                })?;
                let (speed, _) = crate::parse::speed(&s.speed)?;
                let mut warnings = Vec::new();
                let mut session = Session::attach(
                    entry,
                    speed,
                    Duration::from_millis(1000),
                    env.lock_timeout,
                    s.chip.as_deref(),
                    None,
                    &mut warnings,
                )
                .map_err(|e| match NotOpen::from(e) {
                    NotOpen::Failed(m) => NotOpen::Failed(format!("attach: {m}")),
                    busy => busy,
                })?;
                // CH32V103: the attach overwrote s1; restart the program before watching it.
                session.keep_running();
                let src = DmiSource::open(&mut session, s.source, &mut warnings)
                    .map_err(|e| format!("open {}: {e}", s.source.as_str()))?;
                // The sources only move while the core runs.
                let _ = session.dm().resume();
                Ok(Backend::Dmi {
                    src: Box::new(src),
                    session: Box::new(session),
                })
            }
        }
    }

    /// en: `auto`: a WCH-Link's CDC and its debug paths (reset to run), an OEP probe's fixture
    /// UART and consoles, or only the serial port (a port no WCH-Link owns is never sent an OEP
    /// confirm: it may be anyone's device).
    /// ja: `auto`。WCH-Link は CDC とデバッグの経路(reset して走らせる)、OEP は fixture の UART と
    /// console、それ以外は serial の口だけ(WCH-Link のものでない口に OEP の confirm は送らない)。
    fn open_auto(r: &Resolved, s: Settings, env: &Env) -> Result<Self, NotOpen> {
        use crate::auto_console::Auto;
        let open_port = |path: &str| -> Result<Box<dyn SerialPort>, String> {
            let mut port = serialport::new(path, s.baud)
                .timeout(Duration::from_millis(1))
                .open()
                .map_err(|e| format!("cannot open the serial port {path}: {e}"))?;
            let _ = port.write_data_terminal_ready(s.dtr);
            let _ = port.write_request_to_send(s.rts);
            Ok(port)
        };
        let auto = if let Some(entry) = r.entry.as_ref() {
            let (speed, _) = crate::parse::speed(&s.speed)?;
            // The CDC is the UART group; a Link without one (or with it busy) still has the rest.
            let port = r.port.as_deref().and_then(|p| open_port(p).ok());
            match Auto::open_wch(entry, port, speed, env.lock_timeout, s.chip.as_deref()) {
                Ok(a) => a,
                // The debug paths do not open (no USB access, no target): the UART still does.
                Err(why) => match r.port.as_deref() {
                    Some(p) => Auto::open_uart_only(open_port(p)?, &why),
                    None => return Err(why.into()),
                },
            }
        } else if let Some(oep @ crate::oep::OepAddr::Named { .. }) = r.oep.as_ref() {
            let (speed, _) = crate::parse::speed(&s.speed)?;
            Auto::open_oep(
                oep,
                s.chip.as_deref(),
                Some(crate::oep::speed_hz(speed)),
                s.baud,
            )?
        } else {
            let path = r
                .port
                .as_deref()
                .ok_or("this port has no serial port to monitor")?;
            Auto::open_uart(open_port(path)?)
        };
        Ok(Backend::Auto {
            auto: Box::new(auto),
            applied: s,
        })
    }

    /// Pump until stopped, switched or failed.
    fn run(
        &mut self,
        shared: &Shared,
        id: u64,
        sock: &mut TcpStream,
        input: &Receiver<Vec<u8>>,
    ) -> Leave {
        let mut pending = Vec::new();
        // en: `auto` on a WCH-Link has just reset the target: what was typed before is dropped.
        // ja: WCH-Link の `auto` は target を reset したところなので、それまでの入力は捨てる。
        if matches!(self, Backend::Auto { .. }) {
            source::drain_input(input, &mut Vec::new());
        }
        let mut buf = [0u8; 512];
        loop {
            if shared.stopped(id) {
                return Leave::Stop;
            }
            let now = shared.settings();
            source::drain_input(input, &mut pending);
            // What did not arrive this round.
            let mut lost = Vec::new();
            let got: Result<Vec<u8>, String> = match self {
                Backend::Uart { port, applied, .. } => {
                    if now.source != MonitorSource::Uart {
                        return Leave::Switch;
                    }
                    // Line settings follow the IDE live, like the builtin serial-monitor.
                    if now.baud != applied.baud {
                        let _ = port.set_baud_rate(now.baud);
                    }
                    if now.dtr != applied.dtr {
                        let _ = port.write_data_terminal_ready(now.dtr);
                    }
                    if now.rts != applied.rts {
                        let _ = port.write_request_to_send(now.rts);
                    }
                    *applied = now.clone();
                    if !pending.is_empty() {
                        if let Err(e) = port.write_all(&pending) {
                            return Leave::Failed(format!("serial port write failed: {e}"));
                        }
                        pending.clear();
                    }
                    match port.read(&mut buf) {
                        Ok(n) => Ok(buf[..n].to_vec()),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            Ok(Vec::new())
                        }
                        Err(e) => Err(format!("serial port read failed: {e}")),
                    }
                }
                Backend::Auto { auto, applied } => {
                    if now.source != MonitorSource::Auto {
                        return Leave::Switch;
                    }
                    if (now.baud, now.dtr, now.rts) != (applied.baud, applied.dtr, applied.rts) {
                        if let Err(e) = auto.set_line(now.baud, now.dtr, now.rts) {
                            return Leave::Failed(e);
                        }
                        *applied = now.clone();
                    }
                    auto.input(&pending);
                    pending.clear();
                    match auto.poll() {
                        Ok(b) => {
                            lost.extend(auto.take_losses());
                            if b.is_empty()
                                && let Ok(chunk) = input.recv_timeout(auto.idle())
                            {
                                pending.extend_from_slice(&chunk);
                            }
                            Ok(b)
                        }
                        Err(e) => Err(e),
                    }
                }
                Backend::Hid { at, link, said } => {
                    if now.source != MonitorSource::Hid {
                        return Leave::Switch;
                    }
                    Ok(hid_poll(at, link, said, &mut pending, input, &mut lost))
                }
                Backend::Oep {
                    console,
                    source,
                    baud,
                } => {
                    if now.source != *source {
                        return Leave::Switch;
                    }
                    // The fixture UART follows the IDE's baud live, like a serial monitor.
                    if *source == MonitorSource::FixtureUart && now.baud != *baud {
                        if let Err(e) = console.set_baud(now.baud) {
                            return Leave::Failed(format!("fixture UART baud: {e}"));
                        }
                        *baud = now.baud;
                    }
                    if !pending.is_empty() {
                        match console.write(&pending) {
                            Ok(n) => {
                                pending.drain(..n.min(pending.len()));
                            }
                            Err(e) => return Leave::Failed(format!("console write failed: {e}")),
                        }
                    }
                    match console.poll() {
                        Ok(b) => {
                            lost.extend(console.take_losses(false));
                            // en: Nothing came: wait a little, but for the IDE's input too, so a
                            // line typed (or a test's command) goes to the probe at once rather
                            // than after the wait (it waited up to 20 ms before).
                            // ja: 何も来なければ少し待つ。ただし IDE の入力も待ち、来たらすぐ probe へ送る
                            // (前は最大 20 ms 待たせていた)。
                            if b.is_empty()
                                && let Ok(chunk) = input.recv_timeout(if console.is_rtt() {
                                    // RTT halts the hart per poll: RTT's pace, as on a WCH-Link.
                                    Duration::from_millis(50)
                                } else {
                                    OEP_IDLE
                                })
                            {
                                pending.extend_from_slice(&chunk);
                            }
                            Ok(b)
                        }
                        Err(e) => Err(format!("console read failed: {e}")),
                    }
                }
                Backend::Dmi { src, session } => {
                    if now.source.as_str() != src.name() {
                        return Leave::Switch;
                    }
                    match src.poll(session, &mut pending) {
                        Ok(b) => {
                            lost.extend(
                                src.take_notices()
                                    .into_iter()
                                    .filter(|(code, _)| code.starts_with("output-")),
                            );
                            if b.is_empty() {
                                std::thread::sleep(src.idle());
                            }
                            Ok(b)
                        }
                        Err(e) => Err(format!("{} failed: {e}", src.name())),
                    }
                }
            };
            // en: Every loss goes to the log; the window gets only bytes that were lost on the way
            // (a sketch that prints faster than its console carries discards all the time, and the
            // broken line shows it). ja: log にはすべて、画面には途中で失った分だけを出す。
            for (code, msg) in lost {
                mlog(format_args!("session: {code}: {msg}"));
                if code == crate::source::OUTPUT_LOST {
                    let line = crate::auto_console::note(&format!("warning: {msg}"));
                    if sock.write_all(&line).is_err() {
                        return Leave::Stop;
                    }
                }
            }
            match got {
                Ok(b) if b.is_empty() => {}
                Ok(b) => {
                    if sock.write_all(&b).and_then(|()| sock.flush()).is_err() {
                        // The IDE side went away; nothing left to tell.
                        return Leave::Stop;
                    }
                }
                Err(m) => return Leave::Failed(m),
            }
        }
    }
}

/// en: The session thread: resolve `address`, open the selected source, connect to the IDE and
/// report the socket (or why not) through `ready`, then pump until CLOSE. A `source` change while
/// open swaps the backend on the same socket. A lost session sends its reason to the IDE as a
/// data line and ends the whole process: arduino-cli shows the tool's stderr to nobody, and the
/// monitor has to end rather than sit silent.
/// ja: セッションのスレッド。address を解き、source を開き、IDE へ接続して socket(か理由)を
/// `ready` で返し、CLOSE まで流す。開いたままの source 変更は同じ socket で backend を替える。
/// 失ったときは理由を data の行で IDE に送ってプロセスごと終わる(arduino-cli は tool の stderr を
/// 見せず、黙ったまま残ってはいけない)。
/// en: How long OPEN waits for the source to open before it answers OK anyway: arduino-cli gives
/// OPEN 10 s (1.3.1), and an OEP attach right after an upload, while the target enumerates USB,
/// took longer (2026-11-14). Past it the monitor says so as data and streams once the source is
/// open, or reports why not and ends, as a session lost later does.
/// ja: OPEN が source を開くのを待つ時間。これを過ぎたら OK を返し、開けたら流す(開けなければ理由を
/// data で流して終わる)。arduino-cli は OPEN を 10 秒しか待たない。
const OPEN_ANSWER_WITHIN: Duration = Duration::from_secs(7);

/// en: Between OPEN and its session thread: the socket (connected first, so OPEN can answer
/// before the source is open), the open's result, and whether OPEN has already answered.
/// ja: OPEN と session の間の受け渡し(先につないだ socket、開いた結果、OPEN が返事をしたか)。
#[derive(Default)]
struct OpenSlot {
    state: Mutex<OpenState>,
    changed: Condvar,
}

#[derive(Default)]
struct OpenState {
    sock: Option<TcpStream>,
    result: Option<Result<(), String>>,
    /// The session waits for a probe in use, and has said so.
    held: bool,
    answered: bool,
}

/// What OPEN answers.
enum Opened {
    /// The source is open: OK.
    Ready(TcpStream),
    /// Still opening past [`OPEN_ANSWER_WITHIN`]: OK, and the session goes on.
    Still(TcpStream),
    /// Waiting for a probe in use, as the session has told the user: OK.
    Held(TcpStream),
    /// The open failed in time: the error.
    Failed(String),
    /// arduino-cli went away (stdin closed) before the answer: nobody to answer.
    Gone,
}

impl OpenSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, OpenState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// The session's socket, once connected.
    fn connected(&self, sock: TcpStream) {
        self.lock().sock = Some(sock);
        self.changed.notify_all();
    }

    /// The open's result; true when OPEN has already answered (the session then reports a
    /// failure itself). Only the first result counts.
    fn finish(&self, r: Result<(), String>) -> bool {
        let mut g = self.lock();
        if g.answered {
            return true;
        }
        if g.result.is_none() {
            g.result = Some(r);
        }
        drop(g);
        self.changed.notify_all();
        false
    }

    /// The session waits for a probe in use, and has said so: OPEN need not wait for the result.
    fn held(&self) {
        self.lock().held = true;
        self.changed.notify_all();
    }

    /// OPEN's side: the result within `within`, else (once the socket is there) answer anyway.
    /// `gone` is asked every 100 ms whether arduino-cli has left meanwhile.
    fn wait(&self, within: Duration, mut gone: impl FnMut() -> bool) -> Opened {
        let deadline = std::time::Instant::now() + within;
        let mut g = self.lock();
        loop {
            match g.result.take() {
                Some(Ok(())) => {
                    if let Some(sock) = g.sock.take() {
                        g.answered = true;
                        return Opened::Ready(sock);
                    }
                    return Opened::Failed("the monitor's socket went missing".to_owned());
                }
                Some(Err(m)) => {
                    g.answered = true;
                    return Opened::Failed(m);
                }
                None => {}
            }
            if gone() {
                g.answered = true;
                return Opened::Gone;
            }
            if g.held
                && let Some(sock) = g.sock.take()
            {
                g.answered = true;
                return Opened::Held(sock);
            }
            let now = std::time::Instant::now();
            if now >= deadline
                && let Some(sock) = g.sock.take()
            {
                g.answered = true;
                return Opened::Still(sock);
            }
            let step = deadline
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(10), Duration::from_millis(100));
            g = match self.changed.wait_timeout(g, step) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
        }
    }
}

fn session(client: &str, address: &str, shared: &Shared, id: u64, env: &Env, slot: &OpenSlot) {
    mlog(format_args!("session: opening {address}"));
    // en: true when the failure is the session's to report (OPEN has answered). A session that
    // was closed meanwhile reports nothing: the process may already serve the next OPEN.
    // ja: 失敗を session が自分で伝えるとき true。閉じられた session は何も伝えない。
    let fail = |m: String| {
        mlog(format_args!("session: open failed: {m}"));
        slot.finish(Err(m)) && !shared.stopped(id)
    };
    // en: Connected before anything else, so OPEN can answer in time however long the rest takes
    // (arduino-cli listens before it sends OPEN and accepts after the answer): resolving the
    // address enumerates USB, which waits on any device the kernel is still probing - a CH32H417
    // sketch whose HID interface timed out held it 20 s right after an upload (2026-11-14).
    // ja: 何より先につなぐ(残りがどれだけかかっても OPEN が時間内に返事をできるように)。アドレスの
    // 解決は USB を列挙し、kernel が probe 中の機器を待つ(HID が時間切れの H417 の sketch で 20 秒)。
    let mut sock = match TcpStream::connect(client) {
        Ok(s) => s,
        Err(e) => {
            fail(format!("connect {client}: {e}"));
            return;
        }
    };
    let (Ok(keep), Ok(reader)) = (sock.try_clone(), sock.try_clone()) else {
        fail("socket clone failed".to_owned());
        return;
    };
    slot.connected(keep);
    let resolved = resolve_address(address);
    mlog(format_args!(
        "session: address resolved: {}",
        resolved.is_ok()
    ));
    let resolved = match resolved {
        Ok(r) => r,
        Err(m) => {
            if fail(m.clone()) {
                lost(&mut sock, &m, ErrorKind::DeviceNotFound);
            }
            return;
        }
    };
    // Closed while the address was resolved: do not take the source at all.
    if shared.stopped(id) {
        fail("monitor closed while opening".to_owned());
        return;
    }
    let mut backend = match open_when_free(&resolved, shared, id, env, slot, &mut sock) {
        Ok(b) => b,
        Err(m) => {
            if fail(m.clone()) {
                lost(&mut sock, &m, ErrorKind::DeviceOpenFailed);
            }
            return;
        }
    };
    slot.finish(Ok(()));
    mlog(format_args!("session: open"));
    if shared.stopped(id) {
        mlog(format_args!(
            "session: closed while opening; the source is let go"
        ));
        return;
    }
    let input = source::spawn_reader(reader);
    let wch = resolved.entry.is_some();
    say_reclock(&mut sock, shared.settings().source, wch);
    loop {
        let leave = backend.run(shared, id, &mut sock, &input);
        mlog(format_args!("session: backend left: {leave:?}"));
        match leave {
            Leave::Stop => return,
            Leave::Switch => {
                drop(backend);
                match open_when_free(&resolved, shared, id, env, slot, &mut sock) {
                    Ok(b) => {
                        backend = b;
                        say_reclock(&mut sock, shared.settings().source, wch);
                    }
                    Err(m) if shared.stopped(id) => {
                        mlog(format_args!("session: closed while switching: {m}"));
                        return;
                    }
                    Err(m) => lost(&mut sock, &m, ErrorKind::DeviceOpenFailed),
                }
            }
            Leave::Failed(m) => {
                drop(backend);
                if shared.stopped(id) {
                    mlog(format_args!("session: closed, then failed: {m}"));
                    return;
                }
                lost(&mut sock, &m, ErrorKind::TransferFailed);
            }
        }
    }
}

/// en: Every source but `uart` goes through a WCH-Link attach, which may re-clock the target and
/// leave it that way (docs/cli.ja.md §4.5, `attach-reclocks-target`): say so in the monitor
/// itself, since that is the only place an IDE user reads, and on every target, since which
/// families it happens to is not fully known.
/// ja: `uart` 以外の source は WCH-Link の attach を通り、target のクロックを組み替えたままにする
/// 可能性がある。IDE の利用者が読むのはモニタだけなので、そこに全 target で「可能性」として出す。
fn say_reclock(sock: &mut TcpStream, source: MonitorSource, wch_link: bool) {
    // Only a WCH-Link's attach touches the clock; an OEP probe's does not.
    // `auto` leaves it to ArduinoCore-CH32RV, whose SysTick handler puts its clock back.
    if matches!(source, MonitorSource::Uart | MonitorSource::Auto) || !wch_link {
        return;
    }
    let _ = write!(
        sock,
        "[ch32rv monitor] attaching may have changed the target clock (UART baud rate, millis, \
         timers); reset the board to run at its own clock\r\n"
    );
    let _ = sock.flush();
}

/// en: Open the selected source, for as long as another session (or another ch32rv) has the probe:
/// a monitor stays open for hours, so it says once who has the probe and waits, `--lock-timeout`
/// a try, instead of giving up (a monitor opened while a test wrote another chip through the same
/// probe ended after 10 s, [core] 2026-12-26). Err: why it did not open, or that it was closed.
/// ja: 選ばれた source を開く。ほかの session や ch32rv が probe を使っている間は、だれが使っているかを
/// 一度言って待つ(1 回の試しが `--lock-timeout`)。monitor は長く開いておくものなので、諦めない。
fn open_when_free(
    resolved: &Resolved,
    shared: &Shared,
    id: u64,
    env: &Env,
    slot: &OpenSlot,
    sock: &mut TcpStream,
) -> Result<Backend, String> {
    let mut said = String::new();
    loop {
        let why = match Backend::open(resolved, shared.settings(), env) {
            Ok(b) => return Ok(b),
            Err(NotOpen::Failed(m)) => return Err(m),
            Err(NotOpen::Busy(why)) => why,
        };
        if why != said && !shared.stopped(id) {
            mlog(format_args!("session: waiting: {why}"));
            // One write, so no other output cuts into the line.
            let line =
                format!("[ch32rv monitor] waiting: {why}; the output follows when it is free\r\n");
            let _ = sock.write_all(line.as_bytes());
            let _ = sock.flush();
            slot.held();
            said = why;
        }
        let next = std::time::Instant::now() + HELD_AGAIN;
        while std::time::Instant::now() < next {
            if shared.stopped(id) {
                return Err("closed while waiting for the probe".to_owned());
            }
            std::thread::sleep(TICK);
        }
    }
}

/// The pause between two tries of a source whose probe is in use.
const HELD_AGAIN: Duration = Duration::from_millis(300);

/// en: Tell the IDE why the monitor stops, then end the process, with the exit code of `kind`
/// (arduino-cli itself ends with 0 whatever the tool's code is).
/// ja: 止まる理由を IDE に伝え、`kind` の終了コードで process を終える(arduino-cli 自身は、tool の
/// コードによらず 0 で終わる)。
fn lost(sock: &mut TcpStream, why: &str, kind: ErrorKind) -> ! {
    mlog(format_args!("session: stopped, process exits: {why}"));
    let _ = write!(sock, "\r\n[ch32rv monitor] stopped: {why}\r\n");
    let _ = sock.flush();
    let _ = sock.shutdown(Shutdown::Both);
    std::process::exit(i32::from(kind.exit_code().code()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn open_answers_in_time_however_long_the_source_takes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sock = || TcpStream::connect(addr).unwrap();
        // Opened in time: OK with the socket.
        let slot = OpenSlot::default();
        slot.connected(sock());
        assert!(!slot.finish(Ok(())));
        assert!(matches!(
            slot.wait(Duration::from_millis(50), || false),
            Opened::Ready(_)
        ));
        // Failed in time: the error, whether or not the socket was connected.
        let slot = OpenSlot::default();
        assert!(!slot.finish(Err("no probe".to_owned())));
        assert!(
            matches!(slot.wait(Duration::from_millis(50), || false), Opened::Failed(m) if m == "no probe")
        );
        // Still opening: OK once the socket is there, and a later failure is the session's to
        // report (finish says OPEN has answered).
        let slot = OpenSlot::default();
        slot.connected(sock());
        assert!(matches!(
            slot.wait(Duration::from_millis(50), || false),
            Opened::Still(_)
        ));
        assert!(slot.finish(Err("attach failed".to_owned())));
        // arduino-cli gone while opening: no answer, and a later result is not OPEN's.
        let slot = OpenSlot::default();
        slot.connected(sock());
        let started = std::time::Instant::now();
        assert!(matches!(
            slot.wait(Duration::from_secs(7), || true),
            Opened::Gone
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(slot.finish(Ok(())));
    }

    #[test]
    fn chip_and_speed_come_from_the_command_line_only() {
        let mut s = Settings::new("oep", Some("CH32V20x".to_owned()), "high".to_owned());
        let d = s.describe("oep");
        // Not offered, so IDE 2 does not save them...
        assert!(d["configuration_parameters"].get("speed").is_none());
        assert!(d["configuration_parameters"].get("chip").is_none());
        // ...and a file that saved them still opens: taken, ignored.
        assert!(s.set("speed", "low").is_ok());
        assert!(s.set("chip", "CH32V305RBT6").is_ok());
        assert_eq!(s.speed, "high");
        assert_eq!(s.chip.as_deref(), Some("CH32V20x"));
        let s = Settings::new("wchlink", None, "4000".to_owned());
        // A `wchlink://` port reads everything the target talks on unless told otherwise.
        assert_eq!(s.source, MonitorSource::Auto);
        assert_eq!(
            s.describe("wchlink")["configuration_parameters"]["source"]["value"],
            json!(["auto", "uart", "dmdata", "dmseq", "sdi", "rtt"])
        );
        assert_eq!(s.speed, "4000");
    }

    #[test]
    fn an_application_is_labelled_with_its_id_and_port() {
        assert_eq!(
            app_label(Some("CH32RV Arduino"), "AFC6ABCD17D0BC3D", Some("COM6")),
            "CH32RV Arduino AFC6ABCD17D0BC3D (COM6)"
        );
        assert_eq!(
            app_label(None, "usb-3-1.2", Some("/dev/ttyACM5")),
            "CH32RV application usb-3-1.2 (ttyACM5)"
        );
        assert_eq!(
            short_position("PCIROOT(0)#PCI(1400)#USBROOT(0)-1.3.2"),
            "1.3.2"
        );
        assert_eq!(short_position("3-3.2"), "3.2");
    }

    #[test]
    fn a_network_board_goes_after_three_silent_rounds() {
        let b = |cap: u32| json!({"address": "ch32rv-ota://192.0.2.1", "properties": {"capacity": cap}});
        let mut v = OtaView::default();
        v.heard(vec![b(1)]);
        v.heard(vec![]);
        v.heard(vec![]);
        assert_eq!(v.known.len(), 1);
        v.heard(vec![b(2)]);
        assert_eq!(v.known, vec![(b(2), 0)]);
        for _ in 0..OTA_MISSES {
            v.heard(vec![]);
        }
        assert!(v.known.is_empty());
    }

    #[test]
    fn sync_mode_lists_a_probe_when_it_is_read() {
        let port = |id: &str| json!({"address": format!("oep://{id}/a"), "protocol": "oep"});
        let mut v = SyncView::new();
        v.on_usb = vec!["A".into(), "B".into()];
        v.reading = vec!["A".into(), "B".into(), "GONE".into()];
        assert!(v.ports().is_empty());
        // The second one first; one unplugged while it was read is not listed.
        for id in ["B", "GONE"] {
            let sent = v.say.send(Heard::Oep(id.into(), vec![port(id)]));
            assert!(sent.is_ok());
        }
        assert!(v.listen(std::time::Duration::from_secs(1)));
        assert_eq!(v.ports(), [port("B")]);
        assert_eq!(v.reading, ["A"]);
        v.asking = (true, true);
        v.heard(Heard::Net(vec![port("N")]));
        assert_eq!(v.asking, (false, true));
        v.heard(Heard::Oep("A".into(), vec![]));
        assert_eq!(v.ports(), [port("B"), port("N")]);
        assert!(!v.listen(std::time::Duration::ZERO));
    }

    #[test]
    fn sync_mode_says_what_came_went_and_changed() {
        let a = json!({"address": "wchlink://A", "protocol": "wchlink", "label": "A"});
        let b = json!({"address": "ch32rv-hid://1-4", "protocol": "ch32rv-hid", "label": "HID"});
        let a2 = json!({"address": "wchlink://A", "protocol": "wchlink", "label": "A (changed)"});
        let one = std::slice::from_ref(&a);
        assert!(sync_events(one, one).is_empty());
        // A bootloader brought up after the start is added; gone, it is removed.
        let e = sync_events(one, &[a.clone(), b.clone()]);
        assert_eq!(e, vec![json!({"eventType": "add", "port": b})]);
        let e = sync_events(&[a.clone(), b.clone()], one);
        assert_eq!(e[0]["eventType"], "remove");
        assert_eq!(e[0]["port"]["address"], "ch32rv-hid://1-4");
        // A changed description: removed, then added again.
        let e = sync_events(one, std::slice::from_ref(&a2));
        assert_eq!(e[0]["eventType"], "remove");
        assert_eq!(e[1], json!({"eventType": "add", "port": a2}));
    }

    #[test]
    fn a_recent_listing_stands_in_only_for_its_own_probe() {
        let unit = format!("t{:x}", std::process::id());
        let mine = json!({"address": format!("oep://{unit}/l103")});
        let other = json!({"address": "oep://ffffffffffff/l103"});
        let bad = json!({"address": format!("oep://{unit}/My Port")});
        let read = vec![mine.clone(), other, bad];
        assert_eq!(listing_or_recent(Some(read.clone()), &unit), read);
        assert_eq!(listing_or_recent(None, &unit), vec![mine]);
        let _ = std::fs::remove_file(crate::broker::listing_cache(&format!("oep-{unit}")));
    }
}
